//! sound list
//! sound who   which programs have a microphone open now (Windows)
//! sound check <part of the microphone's name> <part of the speaker's name> <seconds>   10 at most
//!
//! Opens both like a call does, with a partner who says nothing, so nothing can be heard. Prints how much sound came from the
//! microphone and how loud it was (no sound is kept), and whether mute, push-to-talk and hanging up work.
#[cfg(any(target_os = "linux", windows))]
fn main() -> Result<(), String> {
    use std::sync::mpsc::channel;
    use std::time::{Duration, Instant};

    use wire_voice::device::{self, Choice, Info};
    use wire_voice::engine::{self, Effects};
    use wire_voice::packet::{self, Received};
    use wire_voice::{FRAME, RATE};

    let words: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(windows)]
    if words == ["who"] {
        return who::print().map_err(|error| error.to_string());
    }
    let list = device::list()?;
    let [_, microphone, speaker, seconds] = &words[..] else {
        for (what, devices) in [("microphone", &list.microphones), ("speaker", &list.speakers)] {
            for Info { label, default, .. } in devices {
                println!("{what}: {label}{}", if *default { "  (default)" } else { "" });
            }
        }
        return Ok(());
    };
    let find = |devices: &[Info], part: &str| {
        let found = devices.iter().find(|info| info.label.contains(part)).ok_or(format!("no device like {part}"))?;
        println!("using {}", found.label);
        Ok::<_, String>(Some(found.name.clone()))
    };
    let choice = Choice { microphone: find(&list.microphones, microphone)?, speaker: find(&list.speakers, speaker)? };
    let limit = Duration::from_secs(seconds.parse::<u64>().map_err(|_| "seconds?")?.min(10));

    let (sent, packets) = channel();
    let send = move |_: &str, data: &[u8]| drop(sent.send(data.to_vec()));
    let (engine, hears, plays) = engine::start(Effects { echo: false, noise: 0, gain: false }, send)?;
    engine.add("nobody", true, 1.0)?;
    let opening = Instant::now();
    let running = device::open(choice, hears, plays, |text| println!("notice: {text}"))?;
    println!("open after {} ms", opening.elapsed().as_millis());
    let mut decoder = opus::Decoder::new(RATE as u32, opus::Channels::Mono).map_err(|error| error.to_string())?;
    let mut watch = |name: &str, time: Duration| {
        std::thread::sleep(Duration::from_millis(150)); // what was under way before the change
        packets.try_iter().count();
        std::thread::sleep(time);
        let (mut count, mut loudest, mut sum) = (0_u32, 0_i32, 0.0);
        for data in packets.try_iter() {
            count += 1;
            let Some(Received::Opus(packet)) = packet::read(&data) else { continue };
            let mut sound = [0_i16; FRAME * 6];
            let Ok(length) = decoder.decode(&packet.opus, &mut sound, false) else { continue };
            loudest = sound[..length].iter().map(|v| i32::from(*v).abs()).max().unwrap_or(0).max(loudest);
            sum += sound[..length].iter().map(|v| f64::from(*v).powi(2)).sum::<f64>() / length.max(1) as f64;
        }
        let level = 10.0 * (sum / f64::from(count.max(1)) / 32768.0 / 32768.0).max(1e-12).log10();
        println!(
            "{name}: {count} packets in {:.1} s, average {level:.0} dBFS, loudest {loudest} of 32767",
            time.as_secs_f64()
        );
    };
    let second = Duration::from_secs(1);
    engine.push_to_talk(true);
    watch("push-to-talk, not pressed", second);
    engine.talk(true);
    watch("push-to-talk, pressed", limit);
    engine.mute(true);
    watch("muted", second);
    engine.mute(false);
    watch("not muted", second);
    engine.push_to_talk(false);
    watch("always on, only speech goes out", second);
    let closing = Instant::now();
    drop(running);
    println!("closed after {} ms", closing.elapsed().as_millis());
    watch("after hanging up", second);
    Ok(())
}

#[cfg(not(any(target_os = "linux", windows)))]
fn main() {}

#[cfg(windows)]
#[allow(unsafe_code)]
mod who {
    use windows::Win32::Media::Audio::{
        AudioSessionStateActive, DEVICE_STATE_ACTIVE, IAudioSessionControl2, IAudioSessionManager2,
        IMMDeviceEnumerator, MMDeviceEnumerator, eCapture,
    };
    use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
    use windows::core::{Interface, Result};

    /// Only looks at the list of sessions; opens no device.
    pub fn print() -> Result<()> {
        // SAFETY: plain calls; every index is below its count.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let list = devices.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)?;
            let mut open = 0;
            for device in 0..list.GetCount()? {
                let manager: IAudioSessionManager2 = list.Item(device)?.Activate(CLSCTX_ALL, None)?;
                let sessions = manager.GetSessionEnumerator()?;
                for session in 0..sessions.GetCount()? {
                    let control: IAudioSessionControl2 = sessions.GetSession(session)?.cast()?;
                    if control.GetState()? == AudioSessionStateActive {
                        println!("microphone {device} is open in process {}", control.GetProcessId()?);
                        open += 1;
                    }
                }
            }
            println!("{open} open microphones");
        }
        Ok(())
    }
}
