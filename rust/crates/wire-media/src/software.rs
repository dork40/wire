//! H.264 on the CPU, for computers without a usable video engine (DECISIONS.md, section 9). OpenH264 does the
//! coding and looks at the CPU's abilities itself. The colour conversion here is plain Rust for any x86-64.
use openh264::Timestamp;
use openh264::decoder::{Decoder, DecoderConfig};
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, Profile, QpRange, RateControlMode, UsageType,
    VuiConfig,
};
use openh264::formats::{YUVSlices, YUVSource};

use crate::codec;
use crate::live_rate;
use crate::video::{Coding, Encoded, Result, Settings};

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

/// A picture in ordinary memory, 4 bytes per pixel: blue, green, red, unused.
#[derive(Clone, Copy)]
pub struct Pixels<'a> {
    pub data: &'a [u8],
    pub stride: usize,
    pub width: usize,
    pub height: usize,
}

/// Brightness and two colour planes of half the size, BT.709 in the limited range.
struct Planes {
    width: usize,
    height: usize,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
    /// One row of the picture after scaling, and the row above it.
    rows: [Vec<u8>; 2],
    /// For every column: where to read, and how much of the pixel to the right to mix in (of 256).
    columns: Vec<(u32, u32)>,
}

impl Planes {
    fn new(width: usize, height: usize) -> Planes {
        let colour = vec![0; width / 2 * (height / 2)];
        Planes {
            width,
            height,
            y: vec![0; width * height],
            u: colour.clone(),
            v: colour,
            rows: [vec![0; width * 4], vec![0; width * 4]],
            columns: Vec::new(),
        }
    }

    fn fill(&mut self, from: Pixels<'_>) {
        let scaled = (from.width, from.height) != (self.width, self.height);
        if scaled && self.columns.is_empty() {
            self.columns = (0..self.width).map(|x| position(x, self.width, from.width)).collect();
        }
        for (pair, lines) in self.y.chunks_exact_mut(self.width * 2).enumerate() {
            let (first, second) = lines.split_at_mut(self.width);
            for (row, line) in [first, second].into_iter().enumerate() {
                let y = pair * 2 + row;
                if scaled {
                    scale_row(from, position(y, self.height, from.height), &self.columns, &mut self.rows[row]);
                } else {
                    self.rows[row].copy_from_slice(&from.data[y * from.stride..][..self.width * 4]);
                }
                brightness(&self.rows[row], line);
            }
            let half = self.width / 2;
            let (u, v) = (&mut self.u[pair * half..][..half], &mut self.v[pair * half..][..half]);
            colour(&self.rows[0], &self.rows[1], u, v);
        }
    }
}

/// The centre of pixel `to` of `size`, in a picture of size `from`.
fn position(to: usize, size: usize, from: usize) -> (u32, u32) {
    let centre = ((2 * to + 1) * from * 128 / size).saturating_sub(128);
    let (pixel, part) = (centre / 256, centre % 256);
    if pixel + 1 < from { (pixel as u32, part as u32) } else { (from as u32 - 2, 256) }
}

fn scale_row(from: Pixels<'_>, (y, down): (u32, u32), columns: &[(u32, u32)], to: &mut [u8]) {
    let top = &from.data[y as usize * from.stride..][..from.width * 4];
    let bottom = &from.data[(y as usize + 1) * from.stride..][..from.width * 4];
    for (pixel, (x, right)) in to.as_chunks_mut::<4>().0.iter_mut().zip(columns) {
        let at = *x as usize * 4;
        let (above, below) = (&top[at..at + 8], &bottom[at..at + 8]);
        for channel in 0..3 {
            let mix = |row: &[u8]| u32::from(row[channel]) * (256 - right) + u32::from(row[channel + 4]) * right;
            pixel[channel] = ((mix(above) * (256 - down) + mix(below) * down + 32768) >> 16) as u8;
        }
    }
}

fn brightness(row: &[u8], line: &mut [u8]) {
    for (pixel, y) in row.as_chunks::<4>().0.iter().zip(line) {
        let [b, g, r] = [u32::from(pixel[0]), u32::from(pixel[1]), u32::from(pixel[2])];
        *y = ((16 * b + 157 * g + 47 * r + (16 << 8) + 128) >> 8) as u8;
    }
}

fn colour(top: &[u8], bottom: &[u8], u: &mut [u8], v: &mut [u8]) {
    let blocks = top.as_chunks::<8>().0.iter().zip(bottom.as_chunks::<8>().0);
    for (((top, bottom), u), v) in blocks.zip(u).zip(v) {
        let sum = |channel: usize| {
            i32::from(top[channel])
                + i32::from(top[channel + 4])
                + i32::from(bottom[channel])
                + i32::from(bottom[channel + 4])
        };
        let (b, g, r) = (sum(0), sum(1), sum(2));
        *u = ((112 * b - 86 * g - 26 * r + (128 << 10) + 512) >> 10) as u8;
        *v = ((-10 * b - 102 * g + 112 * r + (128 << 10) + 512) >> 10) as u8;
    }
}

/// One picture may keep the line busy for this many milliseconds, and for the second number while hardly anything moves:
/// then nobody misses the pictures that have to wait, and text gets sharp again.
const BUSY: (u64, u64) = (250, 1000);
/// What is given up for that, one step after the other: first sharpness (the least quantiser OpenH264 may use), then half the size.
type Step = (u32, u8);
const STEPS: [Step; 6] = [(1, 0), (1, 38), (1, 44), (2, 38), (2, 44), (2, 51)];
/// The same for pictures of at most this height, which are not made smaller.
const LOWEST: u32 = 360;
const STEPS_WHEN_LOW: [Step; 4] = [(1, 0), (1, 38), (1, 44), (1, 51)];
/// After so long the full size is tried again, in microseconds.
const RETRY: i64 = 2_000_000;

/// OpenH264 cannot keep a picture small in which everything changes, however low the bitrate is. On a slow line such a
/// picture stops all others for a second and more. So it is not sent, but made again coarser, and at half the size if need be.
pub struct SoftEncoder {
    settings: Settings,
    now: OneSize,
    /// While pictures are smaller than wanted.
    reduced: Option<Reduced>,
}

struct Reduced {
    /// Which of STEPS.
    step: usize,
    since: i64,
    /// Made since then.
    bytes: usize,
    /// How often the full size was too large even though hardly anything moved.
    patience: u64,
}

impl SoftEncoder {
    pub fn new(settings: &Settings) -> Result<SoftEncoder> {
        Ok(SoftEncoder { settings: *settings, now: OneSize::new(settings, STEPS[0])?, reduced: None })
    }

    /// Another bitrate alone goes on without a keyframe.
    pub fn change(&mut self, settings: &Settings) -> Result<()> {
        let only_bitrate = *settings == Settings { bitrate: settings.bitrate, ..self.settings };
        if only_bitrate && live_rate::set(&mut self.now.encoder, self.settings.bitrate, settings.bitrate) {
            self.settings = *settings;
        } else {
            *self = SoftEncoder::new(settings)?;
        }
        Ok(())
    }

    /// Pictures are smaller than wanted for now. Keep them coming, even the same one, or it stays that way.
    pub fn reduced(&self) -> bool {
        self.reduced.is_some()
    }

    fn steps(&self) -> &'static [Step] {
        if self.settings.width.min(self.settings.height) > LOWEST { &STEPS } else { &STEPS_WHEN_LOW }
    }

    fn bytes_in(&self, milliseconds: u64) -> u64 {
        u64::from(self.settings.bitrate) * milliseconds / 8000
    }

    /// Scales, converts and encodes. The first picture is always a keyframe. `None` when the picture was left out
    /// to keep the bitrate. The size may be smaller than in the settings.
    pub fn encode(&mut self, picture: Pixels<'_>, keyframe: bool, taken: i64) -> Result<Option<Encoded>> {
        if let Some(Reduced { step, since, bytes, patience }) = self.reduced
            && taken - since >= RETRY
        {
            let calm = (bytes as u64) < self.bytes_in((taken - since) as u64 / 1000) / 5;
            let most = self.bytes_in(if calm { BUSY.1 * (patience + 1) } else { BUSY.0 });
            let better = if calm { 0 } else { step - 1 };
            let mut full = OneSize::new(&self.settings, self.steps()[better])?;
            let coded = full.encode(picture, true, taken)?;
            if coded.as_ref().is_some_and(|coded| coded.data.len() as u64 <= most) {
                self.now = full;
                self.reduced = (better > 0).then_some(Reduced { step: better, since: taken, bytes: 0, patience: 0 });
                return Ok(coded);
            }
            self.reduced =
                Some(Reduced { step, since: taken, bytes: 0, patience: if calm { patience + 1 } else { 0 } });
        }
        loop {
            let coded = self.now.encode(picture, keyframe, taken)?;
            let Some(length) = coded.as_ref().map(|coded| coded.data.len()) else { return Ok(None) };
            let step = self.reduced.as_ref().map_or(0, |reduced| reduced.step) + 1;
            let next = self.steps().get(step);
            let Some(next) = next.filter(|_| length as u64 > self.bytes_in(BUSY.0)) else {
                if let Some(reduced) = &mut self.reduced {
                    reduced.bytes += length;
                }
                return Ok(coded);
            };
            // The next one begins with a keyframe, so nobody misses this picture.
            self.now = OneSize::new(&self.settings, *next)?;
            self.reduced = Some(Reduced { step, since: taken, bytes: 0, patience: 0 });
        }
    }
}

/// An encoder for one size.
struct OneSize {
    encoder: Encoder,
    planes: Planes,
}

impl OneSize {
    fn new(settings: &Settings, (part, coarse): Step) -> Result<OneSize> {
        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(settings.bitrate))
            .max_frame_rate(FrameRate::from_hz(settings.fps as f32))
            // The mode for screens takes up to twice as long and keeps the bitrate less well.
            .usage_type(UsageType::CameraVideoRealTime)
            // Knows how much time has really passed since the last picture, and leaves out fewer.
            .rate_control_mode(RateControlMode::Timestamp)
            .complexity(Complexity::Low)
            .profile(Profile::Baseline)
            // Without this it exceeds the bitrate several times over when everything changes.
            .skip_frames(true)
            .qp(QpRange::new(coarse, 51))
            .adaptive_quantization(false)
            .background_detection(false)
            .num_threads(1)
            .vui(VuiConfig::bt709());
        let encoder = Encoder::with_api_config(codec::api()?, config).map_err(text)?;
        let side = |side: u32| (side / part) as usize & !1;
        Ok(OneSize { encoder, planes: Planes::new(side(settings.width), side(settings.height)) })
    }

    fn encode(&mut self, picture: Pixels<'_>, keyframe: bool, taken: i64) -> Result<Option<Encoded>> {
        let enough = picture.width >= 2
            && picture.height >= 2
            && picture.stride >= picture.width * 4
            && picture.data.len() >= picture.stride * picture.height;
        if !enough {
            return Err("the picture is incomplete".into());
        }
        self.planes.fill(picture);
        if keyframe {
            self.encoder.force_intra_frame();
        }
        let Planes { width, height, y, u, v, .. } = &self.planes;
        let planes = YUVSlices::new((y, u, v), (*width, *height), (*width, width / 2, width / 2));
        let coded =
            self.encoder.encode_at(&planes, Timestamp::from_millis((taken / 1000).max(0) as u64)).map_err(text)?;
        let keyframe = matches!(coded.frame_type(), FrameType::IDR);
        let data = coded.to_vec();
        Ok((!data.is_empty()).then_some(Encoded { data, keyframe, taken }))
    }
}

pub struct SoftDecoder(Kind);

enum Kind {
    H264(Box<Decoder>),
    Vp8(Box<vp8_decoder::Decoder>),
}

pub const VP8_ENGINE: &str = "CPU (VP8)";

/// A decoded picture, 4 bytes per pixel without gaps.
pub struct Decoded {
    pub data: Vec<u8>,
    pub width: usize,
    pub height: usize,
}

impl SoftDecoder {
    /// For H.264.
    pub fn new() -> Result<SoftDecoder> {
        SoftDecoder::open(Coding::H264)
    }

    /// VP8 needs nothing from Cisco.
    pub fn open(coding: Coding) -> Result<SoftDecoder> {
        Ok(SoftDecoder(match coding {
            Coding::H264 => {
                Kind::H264(Box::new(Decoder::with_api_config(codec::api()?, DecoderConfig::new()).map_err(text)?))
            }
            Coding::Vp8 => Kind::Vp8(Box::default()),
        }))
    }

    /// For people.
    pub fn name(&self) -> &'static str {
        match self.0 {
            Kind::H264(_) => "CPU (OpenH264)",
            Kind::Vp8(_) => VP8_ENGINE,
        }
    }

    /// `None` when the decoder needs more data first. `reuse` is an old picture whose memory may be taken.
    pub fn decode(&mut self, data: &[u8], reuse: Option<Decoded>) -> Result<Option<Decoded>> {
        let decoder = match &mut self.0 {
            Kind::H264(decoder) => decoder,
            Kind::Vp8(decoder) => {
                let Some(picture) = decoder.decode(data).map_err(text)? else { return Ok(None) };
                let (width, height) = (picture.width as usize, picture.height as usize);
                let mut pixels = reuse.map(|old| old.data).unwrap_or_default();
                let planes =
                    [(picture.y, picture.y_stride), (picture.u, picture.uv_stride), (picture.v, picture.uv_stride)];
                // BT.601 is what the format prescribes.
                Yuv { width, height, planes, packed: false, right: 2, down: 2, full: false }.to_pixels(&mut pixels);
                return Ok(Some(Decoded { data: pixels, width, height }));
            }
        };
        let Some(planes) = decoder.decode(data).map_err(text)? else { return Ok(None) };
        let (width, height) = planes.dimensions();
        let mut pixels = reuse.map(|old| old.data).unwrap_or_default();
        pixels.resize(width * height * 4, 0);
        let (stride, stride_u, stride_v) = planes.strides();
        for (number, line) in pixels.chunks_exact_mut(width * 4).enumerate() {
            let y = &planes.y()[number * stride..][..width];
            let half = width.div_ceil(2);
            let u = &planes.u()[number / 2 * stride_u..][..half];
            let v = &planes.v()[number / 2 * stride_v..][..half];
            to_pixels(y, u, v, line);
        }
        Ok(Some(Decoded { data: pixels, width, height }))
    }
}

fn to_pixels(y: &[u8], u: &[u8], v: &[u8], line: &mut [u8]) {
    let clamp = |value: i32| (value >> 8).clamp(0, 255) as u8;
    for (((pair, y), u), v) in line.chunks_mut(8).zip(y.chunks(2)).zip(u).zip(v) {
        let (u, v) = (i32::from(*u) - 128, i32::from(*v) - 128);
        for (pixel, y) in pair.as_chunks_mut::<4>().0.iter_mut().zip(y) {
            let y = (i32::from(*y) - 16) * 298 + 128;
            pixel[0] = clamp(y + 541 * u);
            pixel[1] = clamp(y - 55 * u - 136 * v);
            pixel[2] = clamp(y + 459 * v);
        }
    }
}

/// A picture from a camera or in VP8: brightness and colour as BT.601.
pub struct Yuv<'a> {
    pub width: usize,
    pub height: usize,
    /// Brightness, blue, red, each with its bytes per row.
    pub planes: [(&'a [u8], usize); 3],
    /// All three in the first plane: brightness, blue, brightness, red.
    pub packed: bool,
    /// One colour value is for this many pixels to the right and down.
    pub right: usize,
    pub down: usize,
    /// 0 to 255 instead of 16 to 235.
    pub full: bool,
}

impl Yuv<'_> {
    /// Four bytes per pixel without gaps, as `Pixels` wants them.
    pub fn to_pixels(&self, pixels: &mut Vec<u8>) {
        pixels.resize(self.width * self.height * 4, 0);
        let (black, bright, [ub, ug, vg, vr]) =
            if self.full { (0, 256, [454, 88, 183, 359]) } else { (16, 298, [516, 100, 208, 409]) };
        let [(ys, y_stride), (us, u_stride), (vs, v_stride)] = self.planes;
        for (row, line) in pixels.chunks_exact_mut(self.width * 4).enumerate() {
            let y = &ys[row * y_stride..][..y_stride];
            let u = &us[row / self.down * u_stride..][..u_stride];
            let v = &vs[row / self.down * v_stride..][..v_stride];
            for (x, pixel) in line.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let [y, u, v] = if self.packed {
                    [y[x * 2], u[x / 2 * 4 + 1], v[x / 2 * 4 + 3]]
                } else {
                    [y[x], u[x / self.right], v[x / self.right]]
                };
                let (y, u, v) = ((i32::from(y) - black) * bright + 128, i32::from(u) - 128, i32::from(v) - 128);
                let clamp = |value: i32| (value >> 8).clamp(0, 255) as u8;
                *pixel = [clamp(y + ub * u), clamp(y - ug * u - vg * v), clamp(y + vr * v), 0];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stamp;

    const SIZE: (usize, usize) = (1920, 1080);

    fn picture(value: u32) -> Vec<u8> {
        let colours = [[200, 40, 30, 0], [30, 200, 60, 0], [40, 60, 220, 0], [235, 235, 235, 0]];
        let mut pixels: Vec<u8> = (0..SIZE.0 * SIZE.1).flat_map(|i| colours[i % SIZE.0 * 4 / SIZE.0]).collect();
        stamp::draw(&mut pixels, SIZE.0 * 4, value);
        pixels
    }

    fn pixels(data: &[u8]) -> Pixels<'_> {
        Pixels { data, stride: SIZE.0 * 4, width: SIZE.0, height: SIZE.1 }
    }

    fn settings(width: u32, height: u32) -> Settings {
        Settings { width, height, fps: 30, bitrate: 4_000_000, high_profile: false }
    }

    /// What takes the most space: every pixel different.
    fn noise(seed: u32) -> Vec<u8> {
        let mut state = seed;
        let byte = |_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        };
        (0..SIZE.0 * SIZE.1 * 4).map(byte).collect()
    }

    #[test]
    fn a_full_change_does_not_block_a_slow_line_and_sharpness_comes_back() {
        let settings = Settings { bitrate: 1_000_000, ..settings(1280, 720) };
        let mut encoder = SoftEncoder::new(&settings).unwrap();
        let mut decoder = SoftDecoder::new().unwrap();
        let mut time = 0;
        let mut send = |picture: &[u8]| {
            time += 33_333;
            let coded = encoder.encode(pixels(picture), false, time).unwrap()?;
            let decoded = decoder.decode(&coded.data, None).unwrap().expect("can be decoded without what was left out");
            Some((coded.data.len(), decoded.width))
        };
        let calm = picture(1);
        assert_eq!(send(&calm).unwrap().1, 1280);
        let (_, width) = send(&noise(1)).unwrap();
        assert_eq!(width, 640, "half the size");
        // While everything goes on changing it stays small, and no picture keeps the line busy for longer than allowed.
        assert!((2..90).filter_map(|n| send(&noise(n))).all(|(length, width)| width == 640 && length <= 31_250));
        // When it is calm the full size comes back.
        let widths: Vec<usize> = (0..200).filter_map(|_| send(&calm)).map(|(_, width)| width).collect();
        assert_eq!(widths.last(), Some(&1280));
        assert!(widths.iter().take_while(|width| **width == 640).count() < 130, "within some seconds");
    }

    #[test]
    fn another_bitrate_needs_no_keyframe_and_is_kept() {
        // Enough for the first picture as it is; one that was made coarser is tried again after a while, with a keyframe.
        let wide = Settings { bitrate: 6_000_000, ..settings(1280, 720) };
        let scenery = crate::synthetic::Scenery::new(SIZE.0, SIZE.1);
        let mut encoder = SoftEncoder::new(&wide).unwrap();
        let mut time = 0;
        let mut second = |encoder: &mut SoftEncoder| {
            let mut bytes = 0;
            for _ in 0..30 {
                time += 33_333;
                let coded = encoder.encode(pixels(scenery.at(time as usize / 33_333 * 2)), false, time).unwrap();
                bytes += coded.as_ref().map_or(0, |coded| coded.data.len());
                assert!(time == 33_333 || !coded.is_some_and(|coded| coded.keyframe), "at {time}");
            }
            bytes * 8
        };
        second(&mut encoder);
        assert!(!encoder.reduced());
        let before = second(&mut encoder);
        encoder.change(&Settings { bitrate: 2_000_000, ..wide }).unwrap();
        second(&mut encoder);
        let after = second(&mut encoder);
        println!("{before} and then {after} bit/s");
        assert!(before > 4_000_000 && after < 2_400_000, "{before} and then {after} bit/s");
        // Up again, and beyond what it began with.
        encoder.change(&Settings { bitrate: 9_000_000, ..wide }).unwrap();
        second(&mut encoder);
        let most = second(&mut encoder);
        println!("and then {most} bit/s");
        assert!(most > before * 5 / 4, "{most} bit/s after {before}");
        encoder.change(&settings(640, 360)).unwrap();
        assert!(encoder.encode(pixels(&picture(1)), false, 10_000_000).unwrap().unwrap().keyframe, "another size does");
    }

    #[test]
    fn another_bitrate_before_the_first_picture() {
        let mut encoder = SoftEncoder::new(&settings(1280, 720)).unwrap();
        assert!(!live_rate::set(&mut encoder.now.encoder, 4_000_000, 1_000_000), "nothing is set up yet");
        encoder.change(&settings(1280, 720)).unwrap();
        encoder.change(&Settings { bitrate: 1_000_000, ..settings(1280, 720) }).unwrap();
        let coded = encoder.encode(pixels(&picture(1)), false, 0).unwrap().unwrap();
        assert!(coded.keyframe);
    }

    #[test]
    fn a_still_picture_gets_sharp_in_the_end_even_if_it_is_large() {
        let mut encoder = SoftEncoder::new(&Settings { bitrate: 1_000_000, ..settings(1280, 720) }).unwrap();
        let still = noise(7);
        let sharp = (0..900).find(|n| {
            encoder.encode(pixels(&still), false, n * 33_333).unwrap();
            !encoder.reduced()
        });
        assert!(sharp.is_some_and(|n| n > 0), "{sharp:?}");
    }

    #[test]
    fn pictures_survive_scaling_coding_and_colour_conversion() {
        for (width, height) in [(1920, 1080), (1280, 720), (960, 540)] {
            let mut encoder = SoftEncoder::new(&settings(width, height)).unwrap();
            let mut decoder = SoftDecoder::new().unwrap();
            for number in 0..5 {
                let coded = encoder
                    .encode(pixels(&picture(number)), number == 3, i64::from(number) * 33_333)
                    .unwrap()
                    .expect("nothing left out");
                assert_eq!(coded.keyframe, number % 3 == 0, "keyframes only when asked for");
                let decoded = decoder.decode(&coded.data, None).unwrap().expect("one picture in, one out");
                assert_eq!((decoded.width, decoded.height), (width as usize, height as usize));
                let green: Vec<u8> = decoded.data.iter().skip(1).step_by(4).copied().collect();
                assert_eq!(stamp::read(&green, decoded.width, decoded.width), Some(number));
                for (column, wanted) in
                    [[200, 40, 30], [30, 200, 60], [40, 60, 220], [235, 235, 235]].iter().enumerate()
                {
                    let at = (decoded.height / 2 * decoded.width + decoded.width * (2 * column + 1) / 8) * 4;
                    let found = &decoded.data[at..at + 3];
                    let near = found.iter().zip(wanted).all(|(a, b): (&u8, &i32)| (i32::from(*a) - b).abs() <= 6);
                    assert!(near, "{found:?} instead of {wanted:?} at {width}x{height}");
                }
            }
        }
    }

    #[test]
    fn an_incomplete_picture_is_an_error() {
        let mut encoder = SoftEncoder::new(&settings(1280, 720)).unwrap();
        assert!(encoder.encode(pixels(&[0; 1000]), true, 0).is_err());
        assert!(SoftDecoder::new().unwrap().decode(&[0, 0, 0, 1, 0x65, 1, 2, 3], None).is_err());
    }

    #[test]
    fn camera_pictures_have_the_right_colours_in_every_layout() {
        // Red and grey, two pixels each: full range as in JPEG, and limited range in one plane.
        let y = [76, 76, 128, 128].repeat(2);
        let (u, v) = ([85, 128].repeat(2), [255, 128].repeat(2));
        let planes = [(&y[..], 4), (&u[..], 2), (&v[..], 2)];
        let yuv = |down| Yuv { width: 4, height: 2, planes, packed: false, right: 2, down, full: true };
        let packed = [81, 90, 81, 240, 126, 128, 126, 128].repeat(2);
        let one = (&packed[..], 8);
        let packed = Yuv { width: 4, height: 2, planes: [one; 3], packed: true, right: 2, down: 1, full: false };
        for picture in [yuv(1), yuv(2), packed] {
            let mut pixels = Vec::new();
            picture.to_pixels(&mut pixels);
            assert_eq!(pixels.len(), 32);
            for (index, pixel) in pixels.chunks(4).enumerate() {
                let wanted = if index % 4 < 2 { [0, 0, 254] } else { [128, 128, 128] };
                let near = pixel.iter().zip(wanted).all(|(a, b): (&u8, i32)| (i32::from(*a) - b).abs() <= 3);
                assert!(near, "{pixel:?} instead of {wanted:?}");
            }
        }
    }
}
