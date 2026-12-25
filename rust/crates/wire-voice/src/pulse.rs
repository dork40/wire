//! Sound through PulseAudio, which on most systems today is PipeWire. The protocol is spoken directly, so no library has to be
//! installed. Computers with ALSA alone are not supported.
use std::ffi::{CStr, CString};
use std::os::unix::net::UnixStream;

use futures_executor::block_on;
use pulseaudio::protocol::stream::{BufferAttr, StreamFlags};
use pulseaudio::protocol::{
    ChannelMap, ChannelVolume, DEFAULT_SINK, DEFAULT_SOURCE, PlaybackStreamParams, Props, RecordStreamParams,
    SampleFormat, SampleSpec,
};
use pulseaudio::{AsPlaybackSource, Client, PlaybackStream, RecordStream};

use crate::device::{Info, List};
use crate::engine::Result;
use crate::{FRAME, RATE};

const COOKIE: usize = 256;

fn connect() -> Result<Client> {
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

/// What to record.
pub enum What<'a> {
    Microphone(Option<&'a str>),
    /// Everything the default speaker plays.
    Played,
}

/// Recording goes on until this is dropped.
pub struct Recording {
    client: Option<Client>,
    stream: Option<RecordStream>,
}

/// Playing goes on until this is dropped.
pub struct Playback {
    client: Option<Client>,
    stream: Option<PlaybackStream>,
}

fn format(channels: u8) -> (SampleSpec, ChannelMap, Option<ChannelVolume>) {
    let map = if channels == 1 { ChannelMap::mono() } else { ChannelMap::stereo() };
    let spec = SampleSpec { format: SampleFormat::S16Le, channels, sample_rate: RATE as u32 };
    (spec, map, Some(ChannelVolume::norm(channels)))
}

/// 20 ms.
fn frame_bytes(channels: u8) -> u32 {
    FRAME as u32 * 2 * u32::from(channels)
}

/// The device's own name. One that was chosen and is gone: the default one, rather than no sound.
fn known(devices: &[Info], wanted: Option<&str>, default: &CStr) -> CString {
    let there = wanted.filter(|wanted| devices.iter().any(|info| info.name == *wanted));
    there.and_then(|name| CString::new(name).ok()).unwrap_or_else(|| default.to_owned())
}

/// 16 bits, 48 kHz. `heard` gets bytes in pieces of any length and must not wait.
pub fn record(what: What<'_>, channels: u8, heard: impl FnMut(&[u8]) + Send + 'static) -> Result<Recording> {
    let client = connect()?;
    let mut props = Props::new();
    let source = match what {
        What::Microphone(wanted) => {
            let source = known(&list()?.microphones, wanted, DEFAULT_SOURCE);
            // Picked by the user: EasyEffects and others must not put their own in its place. PipeWire knows this word,
            // PulseAudio ignores it. The default one follows the desktop.
            if source.as_c_str() != DEFAULT_SOURCE {
                props.set_bytes(c"node.dont-move", c"true".to_bytes_with_nul());
            }
            source
        }
        What::Played => {
            let server = block_on(client.server_info()).map_err(|error| format!("no sound: {error}"))?;
            let sink = server.default_sink_name.ok_or("there is no speaker")?;
            CString::new([sink.to_bytes(), b".monitor"].concat()).map_err(|error| error.to_string())?
        }
    };
    let (sample_spec, channel_map, cvolume) = format(channels);
    let params = RecordStreamParams {
        sample_spec,
        channel_map,
        source_name: Some(source),
        props,
        buffer_attr: BufferAttr { fragment_size: frame_bytes(channels), ..Default::default() },
        flags: StreamFlags { adjust_latency: true, ..Default::default() },
        cvolume,
        ..Default::default()
    };
    let stream = block_on(client.create_record_stream(params, heard)).map_err(|error| error.to_string())?;
    Ok(Recording { client: Some(client), stream: Some(stream) })
}

/// The same for a loudspeaker. `fill` has to fill all it gets.
pub fn play(wanted: Option<&str>, channels: u8, mut fill: impl FnMut(&mut [u8]) + Send + 'static) -> Result<Playback> {
    let client = connect()?;
    let sink = known(&list()?.speakers, wanted, DEFAULT_SINK);
    let (sample_spec, channel_map, cvolume) = format(channels);
    let params = PlaybackStreamParams {
        sample_spec,
        channel_map,
        sink_name: Some(sink),
        buffer_attr: BufferAttr {
            target_length: 2 * frame_bytes(channels),
            minimum_request_length: frame_bytes(channels),
            ..Default::default()
        },
        flags: StreamFlags { adjust_latency: true, ..Default::default() },
        cvolume,
        ..Default::default()
    };
    let source = move |data: &mut [u8]| {
        fill(data);
        data.len()
    };
    let stream = block_on(client.create_playback_stream(params, source.as_playback_source()))
        .map_err(|error| error.to_string())?;
    Ok(Playback { client: Some(client), stream: Some(stream) })
}

impl Recording {
    /// Never: the sound server moves streams to another device by itself.
    pub fn moved(&self) -> bool {
        false
    }
}

impl Playback {
    pub fn moved(&self) -> bool {
        false
    }
}

// The server may be gone already when these end.
impl Drop for Recording {
    fn drop(&mut self) {
        self.stream.take().into_iter().for_each(|stream| drop(block_on(stream.delete())));
        drop(self.client.take());
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.stream.take().into_iter().for_each(|stream| drop(block_on(stream.delete())));
        drop(self.client.take());
    }
}
