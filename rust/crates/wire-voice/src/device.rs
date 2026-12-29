//! Microphones and loudspeakers. `backend` opens them in the way of each system; what happens when they change or fail is here.
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender, channel, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub use crate::backend::list;
use crate::backend::{self, Playback, Recording, What};
use crate::engine::{Microphone, Result, Speaker};
use crate::{FRAME, SILENCE, Sound};

/// Frames that wait for the microphone thread at most. Older ones are dropped, late sound is of no use.
const WAITING: usize = 8;
/// A sound card that says nothing for this long is gone.
const STALLED: Duration = Duration::from_secs(2);
const CHECK: Duration = Duration::from_millis(500);

/// A microphone or loudspeaker the user can choose.
#[derive(Clone, Debug, PartialEq)]
pub struct Info {
    /// Stays the same, for the settings.
    pub name: String,
    /// For people.
    pub label: String,
    pub default: bool,
}

#[derive(Clone, Debug, Default)]
pub struct List {
    pub microphones: Vec<Info>,
    pub speakers: Vec<Info>,
}

/// `None` is what the system uses by default, also when that changes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Choice {
    pub microphone: Option<String>,
    pub speaker: Option<String>,
}

/// Counts sound that went through, to notice when a device has stopped.
#[derive(Default)]
struct Alive(AtomicU64);

struct Streams {
    record: Recording,
    playback: Playback,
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
                return;
            }
            Err(RecvTimeoutError::Timeout) => false,
        };
        for (n, count) in read().into_iter().enumerate() {
            if count != counts[n] {
                (counts[n], moved[n]) = (count, Instant::now());
            }
        }
        let stalled = moved.iter().any(|at| at.elapsed() > STALLED)
            || streams.as_ref().is_some_and(|streams| streams.record.moved() || streams.playback.moved());
        if !(changed || stalled || streams.is_none()) {
            continue;
        }
        let had_sound = streams.is_some();
        drop(streams.take());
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
        let (frames, counter) = (frames.clone(), alive.clone());
        let mut samples = Samples::default();
        let mut sound = Vec::with_capacity(FRAME);
        let recorded = move |data: &[u8]| {
            counter.0.0.fetch_add(1, Ordering::Relaxed);
            samples.read(data, |sample| {
                sound.push(sample);
                if let Ok(full) = <&Sound>::try_from(sound.as_slice()) {
                    let _ = frames.try_send(Box::new(*full));
                    sound.clear();
                }
            });
        };
        let (player, counter) = (speaker.clone(), alive.clone());
        let play = move |data: &mut [u8]| {
            counter.1.0.fetch_add(1, Ordering::Relaxed);
            player.lock().unwrap_or_else(PoisonError::into_inner).fill(data);
        };
        Ok(Streams {
            record: backend::record(What::Microphone(choice.microphone.as_deref()), 1, recorded)
                .map_err(|error| format!("the microphone cannot be opened: {error}"))?,
            playback: backend::play(choice.speaker.as_deref(), 1, play)
                .map_err(|error| format!("the speaker cannot be opened: {error}"))?,
        })
    }
}

/// Puts samples together from bytes that arrive in pieces of any length.
#[derive(Default)]
pub(crate) struct Samples(Option<u8>);

impl Samples {
    pub fn read(&mut self, data: &[u8], mut each: impl FnMut(i16)) {
        for byte in data {
            match self.0.take() {
                Some(low) => each(i16::from_le_bytes([low, *byte])),
                None => self.0 = Some(*byte),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_survive_pieces_of_any_length() {
        let sound: Vec<i16> = (-500..500).map(|n| n * 60).collect();
        let bytes: Vec<u8> = sound.iter().flat_map(|sample| sample.to_le_bytes()).collect();
        for length in [1, 2, 3, 7, 1000] {
            let (mut samples, mut read) = (Samples::default(), Vec::new());
            bytes.chunks(length).for_each(|piece| samples.read(piece, |sample| read.push(sample)));
            assert_eq!(read, sound, "{length}");
        }
    }
}
