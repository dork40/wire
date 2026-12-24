//! Shares from programs that do not send H.264, such as the Android app on phones without an encoder WebRTC accepts.
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use proptest::prelude::*;
use str0m::Rtc;
use str0m::media::{Direction, MediaKind};
use vp8_encoder::{Encoder, EncoderConfig, Picture};
use wire_media::quality::Wish;
use wire_media::session::{self, Event, Events, OpenSource, OpenViewer};
use wire_media::software::SoftDecoder;
use wire_media::stamp;
use wire_media::synthetic::{Hidden, Seen};
use wire_media::transport;
use wire_media::video::{Coding, Encoded, Result, Settings, Source};
use wire_p2p::network::IceServers;

const SIZE: (usize, usize) = (960, 540);

/// Grey with the time in its corner. A new size half way through, as when a phone is turned.
struct Phone {
    encoder: Encoder,
    size: (usize, usize),
    settings: Settings,
    count: u32,
    began: Instant,
}

fn encoder((width, height): (usize, usize)) -> Encoder {
    Encoder::new(EncoderConfig::new(width as u32, height as u32, 30, 2_000_000)).unwrap()
}

fn picture((width, height): (usize, usize), value: u32) -> Vec<u8> {
    let mut pixels = vec![128; width * height * 4];
    stamp::draw_in(&mut pixels, width * 4, width, value);
    let mut planes: Vec<u8> = pixels.iter().step_by(4).map(|grey| 16 + (u32::from(*grey) * 219 / 255) as u8).collect();
    // Red and blue in halves.
    let half = (width / 2, height / 2);
    let plane =
        |left: u8, right: u8| (0..half.0 * half.1).map(move |i| if i % half.0 < half.0 / 2 { left } else { right });
    planes.extend(plane(110, 160));
    planes.extend(plane(160, 110));
    planes
}

impl Source for Phone {
    fn next(&mut self, _: Duration) -> Result<Option<Encoded>> {
        self.count += 1;
        let due = self.began + Duration::from_millis(33) * self.count;
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        if self.count == 60 {
            self.size = (SIZE.1, SIZE.0);
            self.encoder = encoder(self.size);
        }
        let planes = picture(self.size, self.count);
        let picture = Picture::from_i420(&planes, self.size.0 as u32, self.size.1 as u32).unwrap();
        let coded = self.encoder.encode(&picture, false).unwrap();
        Ok(coded.map(|coded| Encoded {
            data: coded.data,
            keyframe: coded.keyframe,
            taken: i64::from(self.count) * 33_000,
        }))
    }
    fn want_keyframe(&mut self) {
        self.encoder.request_keyframe();
    }
    fn change(&mut self, settings: Settings) -> Result<()> {
        self.settings = settings;
        Ok(())
    }
    fn settings(&self) -> Settings {
        self.settings
    }
    fn software(&self) -> bool {
        true
    }
    fn cost(&self) -> Duration {
        Duration::ZERO
    }
    fn engine(&self) -> &'static str {
        "phone"
    }
}

fn events() -> (Events, mpsc::Receiver<Event>) {
    let (sender, receiver) = mpsc::channel();
    let sender = Mutex::new(sender);
    (Arc::new(move |event| drop(sender.lock().unwrap().send(event))), receiver)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_share_in_vp8_is_shown_also_after_the_phone_was_turned() {
    let servers = IceServers::default();
    let (pending, offer) = transport::offer_in(Coding::Vp8, &servers, 4_000_000, false).await.unwrap();
    let (incoming, answer) = transport::answer(&offer, &servers).await.unwrap();
    assert_eq!(incoming.coding, Coding::Vp8);
    let seen = Arc::new(Mutex::new(Seen::default()));
    let inside = seen.clone();
    let viewer: OpenViewer = Box::new(move |_, coding| Ok(Box::new(Hidden::open(inside.clone(), coding)?)));
    let (tell, watching) = events();
    let _viewer = session::watch(incoming, viewer, tell);
    let phone: OpenSource = Arc::new(|settings, _, _| {
        Ok(Box::new(Phone { encoder: encoder(SIZE), size: SIZE, settings, count: 0, began: Instant::now() }))
    });
    let wish = Wish { size: None, fps: Some(30), bitrate: Some(2_000_000) };
    let sender = session::send(pending.accept(&answer).unwrap(), phone, wish, (960, 540), false, events().0);
    tokio::time::sleep(Duration::from_secs(5)).await;
    drop(sender);
    let ended = std::iter::from_fn(|| watching.recv_timeout(Duration::from_secs(15)).ok())
        .find(|event| matches!(event, Event::Ended(_)));
    assert_eq!(ended, Some(Event::Ended(Some("the other person ended it".into()))));
    let seen = seen.lock().unwrap();
    assert_eq!(seen.size, (540, 960));
    assert!(seen.stamps.len() > 100 && seen.stamps.is_sorted(), "{} readable stamps", seen.stamps.len());
}

/// The encoder is libvpx, as in browsers and phones, and the connection aiortc's.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs WIRE_TEST_PYTHON"]
async fn vp8_from_python_is_shown() {
    let python = std::env::var("WIRE_TEST_PYTHON").expect("WIRE_TEST_PYTHON");
    let folder = tempfile::tempdir().unwrap();
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/share_peer.py");
    let mut peer =
        std::process::Command::new(python).args([script, "send-vp8"]).arg(folder.path()).arg("10").spawn().unwrap();
    let path = folder.path().join("offer");
    let began = Instant::now();
    while !path.exists() {
        assert!(began.elapsed() < Duration::from_secs(40), "no offer");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let offer = std::fs::read_to_string(path).unwrap();
    let (incoming, answer) = transport::answer(&offer, &IceServers::default()).await.unwrap();
    assert_eq!(incoming.coding, Coding::Vp8);
    std::fs::write(folder.path().join("part"), answer).unwrap();
    std::fs::rename(folder.path().join("part"), folder.path().join("answer")).unwrap();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let inside = seen.clone();
    let viewer: OpenViewer = Box::new(move |_, coding| Ok(Box::new(Hidden::open(inside.clone(), coding)?)));
    let (tell, watching) = events();
    let viewer = session::watch(incoming, viewer, tell);
    let ended = std::iter::from_fn(|| watching.recv_timeout(Duration::from_secs(40)).ok())
        .find(|event| matches!(event, Event::Ended(_)));
    println!("{ended:?} {:?}", viewer.report());
    let _ = peer.wait();
    let mut stamps = seen.lock().unwrap().stamps.clone();
    stamps.dedup();
    assert!(stamps.len() > 60 && stamps.is_sorted(), "{} different pictures", stamps.len());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_share_without_any_picture_is_not_said_to_be_ended_by_the_other_person() {
    let servers = IceServers::default();
    let (pending, offer) = transport::offer(&servers, 4_000_000, false).await.unwrap();
    let (mut incoming, answer) = transport::answer(&offer, &servers).await.unwrap();
    let mut outgoing = pending.accept(&answer).unwrap();
    assert_eq!(outgoing.requests.recv().await, Some(transport::Request::Connected));
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(outgoing);
    assert!(incoming.pictures.recv().await.is_none());
    assert_eq!(incoming.why_over(), "it was connected, but no picture ever arrived");
}

/// An offer as other programs make it.
fn offer_of(codecs: impl Fn(str0m::RtcConfig) -> str0m::RtcConfig) -> String {
    let mut rtc = codecs(Rtc::builder().clear_codecs()).build(Instant::now());
    let mut change = rtc.sdp_api();
    change.add_media(MediaKind::Video, Direction::SendOnly, None, None, None);
    change.apply().unwrap().0.to_sdp_string()
}

#[tokio::test]
async fn h264_is_taken_when_there_is_a_choice() {
    // Phones encode it in hardware and VP8 with the processor. WebRTC takes the first one in our answer.
    let offer = offer_of(|config| config.enable_vp8(true).enable_vp9(true).enable_h264(true));
    let (incoming, answer) = transport::answer(&offer, &IceServers::default()).await.unwrap();
    assert_eq!(incoming.coding, Coding::H264);
    assert!(answer.contains("H264/90000") && !answer.contains("VP8/90000"), "{answer}");
}

#[tokio::test]
async fn what_nobody_here_can_show_is_refused_at_once_and_named() {
    let offer = offer_of(|config| config.enable_vp9(true).enable_av1(true));
    let problem = transport::answer(&offer, &IceServers::default()).await.err().expect("refused");
    for word in ["VP9", "AV1", "H.264", "VP8"] {
        assert!(problem.contains(word), "{problem}");
    }
    assert!(!problem.contains("rtx"), "{problem}");
}

#[test]
fn pictures_survive_vp8_with_their_colours() {
    let mut decoder = SoftDecoder::open(Coding::Vp8).unwrap();
    let mut encoder = encoder(SIZE);
    for value in 0..5 {
        let planes = picture(SIZE, value);
        let source = Picture::from_i420(&planes, SIZE.0 as u32, SIZE.1 as u32).unwrap();
        let coded = encoder.encode(&source, false).unwrap().unwrap();
        let decoded = decoder.decode(&coded.data, None).unwrap().unwrap();
        assert_eq!((decoded.width, decoded.height), SIZE);
        assert_eq!(stamp::read_pixels(&decoded.data, SIZE.0 * 4, SIZE.0), Some(value));
        // Grey is Y 125, which is 127; then BT.601.
        for (column, wanted) in [(1, [91, 108, 178]), (3, [191, 129, 98])] {
            let at = (SIZE.1 / 2 * SIZE.0 + SIZE.0 * column / 4) * 4;
            let found = &decoded.data[at..at + 3];
            assert!(
                found.iter().zip(wanted).all(|(a, b): (&u8, i32)| (i32::from(*a) - b).abs() <= 6),
                "{found:?}, not {wanted:?}"
            );
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]
    /// Whoever sends the pictures may be hostile.
    #[test]
    fn damaged_vp8_does_no_harm(changes in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 1..12), cut in any::<prop::sample::Index>(), keep in any::<bool>()) {
        let size = (320, 180);
        let mut encoder = encoder(size);
        let mut decoder = SoftDecoder::open(Coding::Vp8).unwrap();
        for value in 0..4 {
            let planes = picture((320, 180), value);
            let mut data = encoder.encode(&Picture::from_i420(&planes, 320, 180).unwrap(), false).unwrap().unwrap().data;
            for (at, byte) in &changes {
                let at = at.index(data.len());
                data[at] = *byte;
            }
            if !keep {
                data.truncate(cut.index(data.len()));
            }
            let _ = decoder.decode(&data, None);
        }
        for length in 0..20 {
            let _ = decoder.decode(&vec![changes[0].1; length], None);
        }
    }
}
