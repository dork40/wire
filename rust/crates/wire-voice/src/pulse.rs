//! Sound through PulseAudio, which on most systems today is PipeWire. The protocol is spoken directly, so no library has to be
//! installed. Computers with ALSA alone are not supported.
use std::ffi::{CStr, CString};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender, channel, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use futures_executor::block_on;
use pulseaudio::protocol::stream::{BufferAttr, StreamFlags};
use pulseaudio::protocol::{
    ChannelMap, ChannelVolume, PlaybackStreamParams, RecordStreamParams, SampleFormat, SampleSpec,
};
use pulseaudio::{AsPlaybackSource, Client, PlaybackStream, RecordStream};

use crate::device::{Choice, Info, List};
use crate::engine::{Microphone, Result, Speaker};
use crate::{FRAME, RATE, SILENCE, Sound};

const COOKIE: usize = 256;
const FRAME_BYTES: u32 = FRAME as u32 * 2;
/// Frames that wait for the microphone thread at most. Older ones are dropped, late sound is of no use.
const WAITING: usize = 8;
/// A sound card that says nothing for this long is gone.
const STALLED: Duration = Duration::from_secs(2);
const CHECK: Duration = Duration::from_millis(500);

pub(crate) fn connect() -> Result<Client> {
    let missing = "no sound: PipeWire or PulseAudio is not running";
    let path = pulseaudio::socket_path_from_env().ok_or(missing)?;
    let socket = UnixStream::connect(path).map_err(|error| format!("{missing} ({error})"))?;
    // Only for old setups; the socket belongs to the user anyway. Without the file the server still wants this many bytes.
    let cookie = pulseaudio::cookie_path_from_env().and_then(|path| std::fs::read(path).ok());
    let cookie = cookie.filter(|cookie| cookie.len() == COOKIE).unwrap_or(vec![0; COOKIE]);
    Client::new_unix(c"Wire", socket, Some(cookie)).map_err(|error| format!("no sound: {error}"))
}

fn string(text: &CStr) -> String {
    text.to_string_lossy().into_owned()
}

pub fn list() -> Result<List> {
    let client = connect()?;
    let text = |error| format!("the sound devices cannot be listed: {error}");
    let server = block_on(client.server_info()).map_err(text)?;
    let info = |name: &CString, label: &Option<CString>, default: &Option<CString>| Info {
        name: string(name),
        label: label.as_deref().map_or_else(|| string(name), string),
        default: default.as_ref() == Some(name),
    };
    let sinks = block_on(client.list_sinks()).map_err(text)?;
    let sources = block_on(client.list_sources()).map_err(text)?;
    Ok(List {
        speakers: sinks.iter().map(|sink| info(&sink.name, &sink.description, &server.default_sink_name)).collect(),
        // A monitor is what a loudspeaker plays, not a microphone. Offered all the same when it is all there is to choose from.
        microphones: sources
            .iter()
            .filter(|source| source.monitor_of_sink_index.is_none() || std::env::var_os("WIRE_AUDIO_LAB").is_some())
            .map(|source| info(&source.name, &source.description, &server.default_source_name))
            .collect(),
    })
}

/// Counts sound that went through, to notice when a device has stopped.
#[derive(Default)]
struct Alive(AtomicU64);

struct Streams {
    client: Client,
    record: RecordStream,
    playback: PlaybackStream,
}

enum Order {
    Choose(Choice),
    Stop,
}

/// The open devices. Dropping it closes them.
pub struct Running {
    orders: Sender<Order>,
    threads: Vec<JoinHandle<()>>,
}

impl Running {
    /// Goes on with other devices.
    pub fn choose(&self, choice: Choice) {
        let _ = self.orders.send(Order::Choose(choice));
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.orders.send(Order::Stop);
        // The microphone must be off when this returns.
        self.threads.drain(..).for_each(|thread| drop(thread.join()));
    }
}

/// Opens both and keeps them open: when a device disappears, the next one takes over. `notify` gets plain words for the user.
pub fn open<F: FnMut(&str, &[u8]) + Send + 'static>(
    choice: Choice,
    mut microphone: Microphone<F>,
    speaker: Speaker,
    notify: impl Fn(&str) + Send + 'static,
) -> Result<Running> {
    let speaker = Arc::new(Mutex::new(Player { speaker, sound: SILENCE, used: FRAME }));
    let (frames, recorded) = sync_channel::<Box<Sound>>(WAITING);
    let alive = Arc::new((Alive::default(), Alive::default()));
    let first = Streams::open(&choice, &frames, &speaker, &alive)?;
    let (orders, receiver) = channel();
    let processing = std::thread::spawn(move || {
        let mut said = false;
        // Ends when the other thread has closed the streams.
        while let Ok(sound) = recorded.recv() {
            if microphone.hear(&sound).is_err() && !std::mem::replace(&mut said, true) {
                crate::note("a sound could not be processed");
            }
        }
    });
    let watching = std::thread::spawn(move || {
        watch(first, choice, &receiver, &notify, |choice| Streams::open(choice, &frames, &speaker, &alive), &alive);
    });
    Ok(Running { orders, threads: vec![watching, processing] })
}

fn watch(
    first: Streams,
    mut choice: Choice,
    orders: &Receiver<Order>,
    notify: &impl Fn(&str),
    open: impl Fn(&Choice) -> Result<Streams>,
    alive: &(Alive, Alive),
) {
    let mut streams = Some(first);
    let read = || [&alive.0, &alive.1].map(|alive| alive.0.load(Ordering::Relaxed));
    let (mut counts, mut moved) = (read(), [Instant::now(); 2]);
    loop {
        let changed = match orders.recv_timeout(CHECK) {
            Ok(Order::Choose(new)) => {
                choice = new;
                true
            }
            Ok(Order::Stop) | Err(RecvTimeoutError::Disconnected) => {
                streams.into_iter().for_each(Streams::close);
                return;
            }
            Err(RecvTimeoutError::Timeout) => false,
        };
        for (n, count) in read().into_iter().enumerate() {
            if count != counts[n] {
                (counts[n], moved[n]) = (count, Instant::now());
            }
        }
        let stalled = moved.iter().any(|at| at.elapsed() > STALLED);
        if !(changed || stalled || streams.is_none()) {
            continue;
        }
        let had_sound = streams.is_some();
        streams.take().into_iter().for_each(Streams::close);
        match open(&choice) {
            Ok(new) => {
                streams = Some(new);
                moved = [Instant::now(); 2];
                if !changed {
                    notify("voice: the sound device has changed; microphone and speaker are connected again");
                }
            }
            Err(problem) if had_sound => notify(&format!("voice: waiting for a sound device ({problem})")),
            Err(_) => {}
        }
    }
}

struct Player {
    speaker: Speaker,
    sound: Sound,
    used: usize,
}

impl Player {
    fn fill(&mut self, data: &mut [u8]) {
        for sample in data.as_chunks_mut::<2>().0 {
            if self.used == FRAME {
                (self.sound, self.used) = (self.speaker.play(), 0);
            }
            *sample = self.sound[self.used].to_le_bytes();
            self.used += 1;
        }
    }
}

impl Streams {
    fn open(
        choice: &Choice,
        frames: &SyncSender<Box<Sound>>,
        speaker: &Arc<Mutex<Player>>,
        alive: &Arc<(Alive, Alive)>,
    ) -> Result<Streams> {
        let client = connect()?;
        let sample_spec = SampleSpec { format: SampleFormat::S16Le, channels: 1, sample_rate: RATE as u32 };
        let flags = StreamFlags { adjust_latency: true, ..Default::default() };
        let name = |name: &str| CString::new(name).ok();
        // One that was chosen and is gone: the default one, rather than no call.
        let known = list()?;
        let there = |list: &[Info], wanted: &Option<String>| {
            wanted.as_deref().filter(|wanted| list.iter().any(|info| info.name == *wanted)).and_then(name)
        };
        let source = there(&known.microphones, &choice.microphone);
        let sink = there(&known.speakers, &choice.speaker);

        let (frames, counter) = (frames.clone(), alive.clone());
        let (mut sound, mut filled, mut odd) = (SILENCE, 0, None);
        let recorded = move |data: &[u8]| {
            counter.0.0.fetch_add(1, Ordering::Relaxed);
            for byte in data {
                let Some(low) = odd.take() else {
                    odd = Some(*byte);
                    continue;
                };
                sound[filled] = i16::from_le_bytes([low, *byte]);
                filled += 1;
                if filled == FRAME {
                    filled = 0;
                    let _ = frames.try_send(Box::new(sound));
                }
            }
        };
        let params = RecordStreamParams {
            sample_spec,
            channel_map: ChannelMap::mono(),
            source_name: Some(source.unwrap_or_else(|| pulseaudio::protocol::DEFAULT_SOURCE.to_owned())),
            buffer_attr: BufferAttr { fragment_size: FRAME_BYTES, ..Default::default() },
            flags,
            cvolume: Some(ChannelVolume::norm(1)),
            ..Default::default()
        };
        let record = block_on(client.create_record_stream(params, recorded))
            .map_err(|error| format!("the microphone cannot be opened: {error}"))?;

        let (player, counter) = (speaker.clone(), alive.clone());
        let play = move |data: &mut [u8]| {
            counter.1.0.fetch_add(1, Ordering::Relaxed);
            player.lock().unwrap_or_else(PoisonError::into_inner).fill(data);
            data.len()
        };
        let params = PlaybackStreamParams {
            sample_spec,
            channel_map: ChannelMap::mono(),
            sink_name: Some(sink.unwrap_or_else(|| pulseaudio::protocol::DEFAULT_SINK.to_owned())),
            buffer_attr: BufferAttr {
                target_length: 2 * FRAME_BYTES,
                minimum_request_length: FRAME_BYTES,
                ..Default::default()
            },
            flags,
            cvolume: Some(ChannelVolume::norm(1)),
            ..Default::default()
        };
        let playback = block_on(client.create_playback_stream(params, play.as_playback_source()))
            .map_err(|error| format!("the speaker cannot be opened: {error}"))?;
        Ok(Streams { client, record, playback })
    }

    fn close(self) {
        // The server may be gone already.
        let _ = block_on(self.record.delete());
        let _ = block_on(self.playback.delete());
        drop(self.client);
    }
}
