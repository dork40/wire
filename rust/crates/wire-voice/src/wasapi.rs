//! Sound on Windows, through WASAPI in shared mode. Windows converts to and from the format of the device.
//!
//! Rules that keep it sound:
//! - COM objects are owned by the values of the `windows` crate and stay on the thread that made them;
//! - every result is checked before what it returned is used;
//! - a buffer from Windows is only touched between GetBuffer and ReleaseBuffer, within the length Windows gave.
#![allow(unsafe_code)]
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::sync_channel;
use std::thread::JoinHandle;

use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, E_ACCESSDENIED, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    DEVICE_STATE_ACTIVE, EDataFlow, IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDevice,
    IMMDeviceEnumerator, MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX, eCapture, eConsole, eRender,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, STGM_READ,
};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, WaitForSingleObject,
};
use windows::core::{Error, HRESULT, HSTRING, PCWSTR, PWSTR, Result as Win, w};

use crate::RATE;
use crate::device::{Info, List};
use crate::engine::Result;

/// How much sound waits in Windows, in units of 100 ns. For the loudspeaker this is delay.
const PLAYING: i64 = 300_000;
const RECORDING: i64 = 1_000_000;
/// How long a stream takes to notice that it shall end, when the device is silent.
const LOOK_MS: u32 = 50;
/// Windows' answer when there is no default device.
const E_NOTFOUND: HRESULT = HRESULT(0x8007_0490_u32 as i32);

/// What to record.
pub enum What<'a> {
    Microphone(Option<&'a str>),
    /// Everything the default speaker plays.
    Played,
}

fn text(error: Error) -> String {
    match error.code() {
        E_ACCESSDENIED => "Windows' privacy settings do not allow it (Settings, Privacy, Microphone)".into(),
        E_NOTFOUND => "there is none".into(),
        AUDCLNT_E_DEVICE_IN_USE => "another program uses it alone".into(),
        _ => error.to_string(),
    }
}

fn enumerator() -> Win<IMMDeviceEnumerator> {
    // SAFETY: plain calls. An answer that COM is already there in another mode is fine too; it is never switched off again.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
    }
}

/// Takes over a string that Windows made.
fn owned(string: PWSTR) -> String {
    // SAFETY: only called with strings Windows has just handed over: they end with a zero and are freed once, here.
    unsafe {
        let copy = String::from_utf16_lossy(string.as_wide());
        CoTaskMemFree(Some(string.0.cast()));
        copy
    }
}

fn id(device: &IMMDevice) -> Win<String> {
    // SAFETY: plain call.
    unsafe { device.GetId() }.map(owned)
}

fn label(device: &IMMDevice) -> Win<String> {
    // SAFETY: plain calls with pointers to locals and constants.
    unsafe {
        let value = device.OpenPropertyStore(STGM_READ)?.GetValue(&PKEY_Device_FriendlyName)?;
        PropVariantToStringAlloc(&value).map(owned)
    }
}

fn default(devices: &IMMDeviceEnumerator, flow: EDataFlow) -> Win<IMMDevice> {
    // SAFETY: plain call.
    unsafe { devices.GetDefaultAudioEndpoint(flow, eConsole) }
}

fn infos(devices: &IMMDeviceEnumerator, flow: EDataFlow) -> Win<Vec<Info>> {
    let usual = default(devices, flow).and_then(|device| id(&device)).unwrap_or_default();
    // SAFETY: plain calls; the index is below the count.
    let list = unsafe {
        let list = devices.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)?;
        (0..list.GetCount()?).map(|index| list.Item(index)).collect::<Vec<_>>()
    };
    // One that is pulled out right now is left out.
    let info = |device: IMMDevice| {
        let name = id(&device).ok()?;
        Some(Info { label: label(&device).unwrap_or_else(|_| name.clone()), default: name == usual, name })
    };
    Ok(list.into_iter().flatten().filter_map(info).collect())
}

pub fn list() -> Result<List> {
    let both = || {
        let devices = enumerator()?;
        Ok(List { microphones: infos(&devices, eCapture)?, speakers: infos(&devices, eRender)? })
    };
    both().map_err(|error: Error| format!("the sound devices cannot be listed: {}", text(error)))
}

/// One direction of sound, on a thread of its own.
struct Stream {
    stop: Arc<AtomicBool>,
    ended: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    /// Set when this goes to the default device: which one that was.
    followed: Option<(EDataFlow, String)>,
}

/// Recording goes on until this is dropped.
pub struct Recording(Stream);

/// Playing goes on until this is dropped.
pub struct Playback(Stream);

impl Recording {
    /// The device is gone, or Windows' default one is another now. Time to open it again.
    pub fn moved(&self) -> bool {
        self.0.moved()
    }
}

impl Playback {
    pub fn moved(&self) -> bool {
        self.0.moved()
    }
}

/// An event of Windows. Closed when dropped.
struct Event(HANDLE);

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: we own the handle.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// An open device that has not started yet.
struct Opened {
    client: IAudioClient,
    ready: Event,
    followed: Option<(EDataFlow, String)>,
}

fn open(flow: EDataFlow, wanted: Option<&str>, flags: u32, channels: u8, length: i64) -> Win<Opened> {
    let devices = enumerator()?;
    // One that was chosen and is gone: the default one, rather than no sound.
    let there = |name: &str| infos(&devices, flow).is_ok_and(|list| list.iter().any(|info| info.name == name));
    let (device, followed) = match wanted.filter(|name| there(name)) {
        // SAFETY: plain call with a string that lives until it returns.
        Some(name) => (unsafe { devices.GetDevice(&HSTRING::from(name)) }?, None),
        None => {
            let device = default(&devices, flow)?;
            let name = id(&device)?;
            (device, Some((flow, name)))
        }
    };
    let size = u16::from(channels) * 2;
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: channels.into(),
        nSamplesPerSec: RATE as u32,
        nAvgBytesPerSec: RATE as u32 * u32::from(size),
        nBlockAlign: size,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    let flags = flags
        | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    // SAFETY: the format is a local that Windows copies. The event outlives the client: `Opened` drops it afterwards.
    unsafe {
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, length, 0, &format, None)?;
        let ready = Event(CreateEventW(None, false, false, PCWSTR::null())?);
        client.SetEventHandle(ready.0)?;
        Ok(Opened { client, ready, followed })
    }
}

/// Moves what is there. Called whenever the device is ready.
type Step = Box<dyn FnMut() -> Win<()>>;

impl Stream {
    /// `prepare` runs on the new thread, because COM objects stay where they were made.
    fn start(prepare: impl FnOnce() -> Win<(Opened, Step)> + Send + 'static) -> Result<Stream> {
        let (stop, ended) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let (tell, answer) = sync_channel(1);
        let (inside, over) = (stop.clone(), ended.clone());
        let thread = std::thread::spawn(move || {
            let started = prepare().and_then(|(opened, mut step)| {
                step()?;
                // SAFETY: plain call.
                unsafe { opened.client.Start()? };
                Ok((opened, step))
            });
            match started {
                Ok((opened, step)) => {
                    let _ = tell.send(Ok(opened.followed.clone()));
                    if let Err(error) = go_on(&opened, step, &inside) {
                        crate::note(&format!("a sound device has stopped: {error}"));
                    }
                }
                Err(error) => drop(tell.send(Err(text(error)))),
            }
            over.store(true, Ordering::Relaxed);
        });
        let answer = answer.recv().unwrap_or_else(|_| Err("internal error".into()));
        // A failed thread has ended by itself.
        Ok(Stream { stop, ended, thread: Some(thread), followed: answer? })
    }

    fn moved(&self) -> bool {
        let other = |(flow, name): &(EDataFlow, String)| {
            // None at all is no reason to give up the one that still works.
            let now = enumerator().and_then(|devices| id(&default(&devices, *flow)?));
            now.is_ok_and(|now| now != *name)
        };
        self.ended.load(Ordering::Relaxed) || self.followed.as_ref().is_some_and(other)
    }
}

fn go_on(opened: &Opened, mut step: Step, stop: &AtomicBool) -> Win<()> {
    let mut task = 0;
    // SAFETY: plain calls; the event is open as long as `opened`. Without the higher priority sound works too, only less safely
    // next to a game.
    unsafe {
        let priority = AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task);
        let mut result = Ok(());
        while result.is_ok() && !stop.load(Ordering::Relaxed) {
            if WaitForSingleObject(opened.ready.0, LOOK_MS) == WAIT_OBJECT_0 {
                result = step();
            } else {
                // Says so when the device is gone; a silent one is fine.
                result = opened.client.GetCurrentPadding().map(drop);
            }
        }
        let _ = opened.client.Stop();
        if let Ok(priority) = priority {
            let _ = AvRevertMmThreadCharacteristics(priority);
        }
        result
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // The device must be released when this returns.
        self.thread.take().into_iter().for_each(|thread| drop(thread.join()));
    }
}

/// 16 bits, 48 kHz. `heard` gets bytes and must not wait.
pub fn record(what: What<'_>, channels: u8, mut heard: impl FnMut(&[u8]) + Send + 'static) -> Result<Recording> {
    let (flow, wanted, flags) = match what {
        What::Microphone(wanted) => (eCapture, wanted.map(str::to_owned), 0),
        What::Played => (eRender, None, AUDCLNT_STREAMFLAGS_LOOPBACK),
    };
    let prepare = move || {
        let opened = open(flow, wanted.as_deref(), flags, channels, RECORDING)?;
        // SAFETY: plain call.
        let recorded: IAudioCaptureClient = unsafe { opened.client.GetService()? };
        let size = usize::from(channels) * 2;
        let mut silence = Vec::new();
        let step = move || {
            // SAFETY: Windows lends `count` blocks of `size` bytes until ReleaseBuffer.
            unsafe {
                while recorded.GetNextPacketSize()? > 0 {
                    let (mut data, mut count, mut flags) = (std::ptr::null_mut(), 0, 0);
                    recorded.GetBuffer(&mut data, &mut count, &mut flags, None, None)?;
                    let length = count as usize * size;
                    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                        silence.resize(length, 0);
                        heard(&silence);
                    } else {
                        heard(std::slice::from_raw_parts(data, length));
                    }
                    recorded.ReleaseBuffer(count)?;
                }
            }
            Ok(())
        };
        Ok((opened, Box::new(step) as Step))
    };
    Stream::start(prepare).map(Recording)
}

/// The same for a loudspeaker. `fill` has to fill all it gets.
pub fn play(wanted: Option<&str>, channels: u8, mut fill: impl FnMut(&mut [u8]) + Send + 'static) -> Result<Playback> {
    let wanted = wanted.map(str::to_owned);
    let prepare = move || {
        let opened = open(eRender, wanted.as_deref(), 0, channels, PLAYING)?;
        // SAFETY: plain calls.
        let (room, player) =
            unsafe { (opened.client.GetBufferSize()?, opened.client.GetService::<IAudioRenderClient>()?) };
        // Windows may give more room than asked for. Using all of it would only be more delay.
        let room = room.min((PLAYING / 10_000) as u32 * RATE as u32 / 1000);
        let client = opened.client.clone();
        let size = usize::from(channels) * 2;
        let step = move || {
            // SAFETY: Windows lends `free` blocks of `size` bytes until ReleaseBuffer. They are cleared first, so that `fill`
            // gets bytes with a value.
            unsafe {
                let free = room.saturating_sub(client.GetCurrentPadding()?);
                if free > 0 {
                    let data = player.GetBuffer(free)?;
                    let length = free as usize * size;
                    data.write_bytes(0, length);
                    fill(std::slice::from_raw_parts_mut(data, length));
                    player.ReleaseBuffer(free, 0)?;
                }
            }
            Ok(())
        };
        Ok((opened, Box::new(step) as Step))
    };
    Stream::start(prepare).map(Playback)
}
