//! What the computer plays, for a screen share with sound, and the same from somebody else.
//! Stereo, 20 ms per packet, Opus: the format of the Python client's shares.
use std::collections::VecDeque;
use std::ffi::CString;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use futures_executor::block_on;
use opus::{Application, Bitrate, Channels, Decoder, Encoder};
use pulseaudio::protocol::stream::{BufferAttr, StreamFlags};
use pulseaudio::protocol::{
    ChannelMap, ChannelVolume, DEFAULT_SINK, PlaybackStreamParams, RecordStreamParams, SampleFormat, SampleSpec,
};
use pulseaudio::{AsPlaybackSource, Client, PlaybackStream, RecordStream};

use crate::engine::Result;
use crate::pulse::connect;
use crate::{FRAME, RATE};

/// Left and right in turn.
const SAMPLES: usize = FRAME * 2;
const FRAME_BYTES: u32 = SAMPLES as u32 * 2;
const BITRATE: i32 = 128_000;
/// Sound begins once this much is there, and what is more than the limit is left out to keep up with the picture.
const START: usize = SAMPLES * 3;
const LIMIT: usize = SAMPLES * 12;
/// The longest packet Opus knows, 120 ms.
const LONGEST: usize = SAMPLES * 6;

fn spec() -> SampleSpec {
    SampleSpec { format: SampleFormat::S16Le, channels: 2, sample_rate: RATE as u32 }
}

/// Recording what the speakers play. Dropping it ends that.
pub struct Listening {
    client: Option<Client>,
    record: Option<RecordStream>,
}

/// Gives a packet every 20 ms to `send`, which must not wait.
pub fn listen(mut send: impl FnMut(Vec<u8>) + Send + 'static) -> Result<Listening> {
    let client = connect()?;
    let server = block_on(client.server_info()).map_err(|error| format!("no sound: {error}"))?;
    let sink = server.default_sink_name.ok_or("there is no speaker whose sound could be shared")?;
    let mut source = sink.into_bytes();
    source.extend(b".monitor");
    let source = CString::new(source).map_err(|error| error.to_string())?;
    let text = |error: opus::Error| format!("the sound cannot be encoded: {error}");
    let mut encoder = Encoder::new(RATE as u32, Channels::Stereo, Application::Audio).map_err(text)?;
    encoder.set_bitrate(Bitrate::Bits(BITRATE)).map_err(text)?;
    let (mut samples, mut odd) = (Vec::with_capacity(SAMPLES), None);
    let recorded = move |data: &[u8]| {
        for byte in data {
            let Some(low) = odd.take() else {
                odd = Some(*byte);
                continue;
            };
            samples.push(i16::from_le_bytes([low, *byte]));
            if samples.len() == SAMPLES {
                if let Ok(packet) = encoder.encode_vec(&samples, 1500) {
                    send(packet);
                }
                samples.clear();
            }
        }
    };
    let params = RecordStreamParams {
        sample_spec: spec(),
        channel_map: ChannelMap::stereo(),
        source_name: Some(source),
        buffer_attr: BufferAttr { fragment_size: FRAME_BYTES, ..Default::default() },
        flags: StreamFlags { adjust_latency: true, ..Default::default() },
        cvolume: Some(ChannelVolume::norm(2)),
        ..Default::default()
    };
    let record = block_on(client.create_record_stream(params, recorded))
        .map_err(|error| format!("the sound of this computer cannot be recorded: {error}"))?;
    Ok(Listening { client: Some(client), record: Some(record) })
}

impl Drop for Listening {
    fn drop(&mut self) {
        // The server may be gone already.
        self.record.take().into_iter().for_each(|record| drop(block_on(record.delete())));
        drop(self.client.take());
    }
}

/// Holds sound back a little, so that late packets leave no holes.
#[derive(Default)]
struct Buffer {
    samples: VecDeque<i16>,
    running: bool,
}

impl Buffer {
    fn add(&mut self, sound: &[i16]) {
        self.samples.extend(sound);
        if self.samples.len() > LIMIT {
            // Whole pairs, or left and right change places.
            let extra = self.samples.len() - START;
            self.samples.drain(..extra - extra % 2);
        }
        self.running |= self.samples.len() >= START;
    }

    fn fill(&mut self, data: &mut [u8]) {
        if self.samples.len() * 2 < data.len() {
            self.running = false;
        }
        for sample in data.as_chunks_mut::<2>().0 {
            *sample = if self.running { self.samples.pop_front().unwrap_or(0) } else { 0 }.to_le_bytes();
        }
    }
}

/// The sound of somebody else's share. Dropping it ends that.
pub struct Playing {
    client: Option<Client>,
    playback: Option<PlaybackStream>,
    buffer: Arc<Mutex<Buffer>>,
    decoder: Decoder,
}

fn locked(buffer: &Mutex<Buffer>) -> MutexGuard<'_, Buffer> {
    buffer.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Playing {
    /// `sink` is the speaker from the settings; none is the default one.
    pub fn open(sink: Option<&str>) -> Result<Playing> {
        let decoder = Decoder::new(RATE as u32, Channels::Stereo).map_err(|error| error.to_string())?;
        let client = connect()?;
        let buffer = Arc::new(Mutex::new(Buffer::default()));
        let source = buffer.clone();
        let play = move |data: &mut [u8]| {
            locked(&source).fill(data);
            data.len()
        };
        let sinks = block_on(client.list_sinks()).unwrap_or_default();
        let sink = sink
            .and_then(|name| sinks.into_iter().map(|sink| sink.name).find(|known| known.to_bytes() == name.as_bytes()));
        let params = PlaybackStreamParams {
            sample_spec: spec(),
            channel_map: ChannelMap::stereo(),
            sink_name: Some(sink.unwrap_or_else(|| DEFAULT_SINK.to_owned())),
            buffer_attr: BufferAttr {
                target_length: 2 * FRAME_BYTES,
                minimum_request_length: FRAME_BYTES,
                ..Default::default()
            },
            flags: StreamFlags { adjust_latency: true, ..Default::default() },
            cvolume: Some(ChannelVolume::norm(2)),
            ..Default::default()
        };
        let playback = block_on(client.create_playback_stream(params, play.as_playback_source()))
            .map_err(|error| format!("the speaker cannot be opened: {error}"))?;
        Ok(Playing { client: Some(client), playback: Some(playback), buffer, decoder })
    }

    /// What cannot be decoded is left out.
    pub fn add(&mut self, packet: &[u8]) {
        let mut sound = [0; LONGEST];
        if let Ok(pairs) = self.decoder.decode(packet, &mut sound, false) {
            locked(&self.buffer).add(&sound[..pairs * 2]);
        }
    }
}

impl Drop for Playing {
    fn drop(&mut self) {
        self.playback.take().into_iter().for_each(|playback| drop(block_on(playback.delete())));
        drop(self.client.take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sound_waits_for_a_reserve_and_never_falls_far_behind() {
        let mut buffer = Buffer::default();
        let mut out = [1; SAMPLES * 2];
        buffer.add(&[7; SAMPLES]);
        buffer.fill(&mut out);
        assert_eq!(out, [0; SAMPLES * 2], "not yet");
        buffer.add(&[7; SAMPLES * 2]);
        buffer.fill(&mut out);
        assert_eq!(out[..2], 7_i16.to_le_bytes());
        for _ in 0..100 {
            buffer.add(&[7; SAMPLES]);
        }
        assert!(buffer.samples.len() <= LIMIT);
        for _ in 0..20 {
            buffer.fill(&mut out);
        }
        assert!(!buffer.running && out == [0; SAMPLES * 2], "empty: silence until there is a reserve again");
    }
}
