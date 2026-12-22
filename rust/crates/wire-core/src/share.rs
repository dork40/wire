//! What two clients tell each other about a screen or camera share (PROTOCOL.md, section 9).
use serde_json::{Value, json};

use crate::valid_id;

const MAX_SDP: usize = 2_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ShareKind {
    Screen,
    Window,
    Camera,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShareOffer {
    pub id: String,
    pub sdp: String,
    pub kind: ShareKind,
    pub size: (u32, u32),
    pub fps: u32,
    pub bitrate: u32,
    /// What the computer plays comes with it.
    pub sound: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShareSignal {
    Offer(ShareOffer),
    Answer { id: String, sdp: String },
    Declined { id: String },
    Stopped { id: String },
}

impl ShareOffer {
    fn read(id: &str, offer: &Value) -> Option<ShareOffer> {
        let number = |value: &Value, range: std::ops::RangeInclusive<u64>| {
            value.as_u64().filter(|number| range.contains(number)).map(|number| number as u32)
        };
        let sdp = offer["sdp"].as_str().filter(|sdp| (1..=MAX_SDP).contains(&sdp.len()))?;
        let [width, height] = offer["resolution"].as_array()?.as_slice() else { return None };
        (offer["id"] == *id).then_some(ShareOffer {
            id: id.to_owned(),
            sdp: sdp.to_owned(),
            kind: match offer["source"].as_str() {
                Some("camera") => ShareKind::Camera,
                Some("window") => ShareKind::Window,
                _ => ShareKind::Screen,
            },
            size: (number(width, 240..=8192)?, number(height, 240..=8192)?),
            fps: number(&offer["fps"], 1..=240)?,
            bitrate: number(&offer["bitrate"], 0..=1_000_000_000).unwrap_or(0),
            sound: offer["system_audio"] == true,
        })
    }
}

impl ShareSignal {
    /// `None` for anything else and for what no honest client sends.
    pub fn read(control: &Value) -> Option<ShareSignal> {
        let id = control["id"].as_str().filter(|id| valid_id(id))?.to_owned();
        match control["kind"].as_str()? {
            "webrtc_offer" => ShareOffer::read(&id, &control["offer"]).map(ShareSignal::Offer),
            "webrtc_answer" => {
                let sdp = control["answer"]["sdp"].as_str().filter(|sdp| (1..=MAX_SDP).contains(&sdp.len()))?;
                Some(ShareSignal::Answer { id, sdp: sdp.to_owned() })
            }
            "webrtc_decline" => Some(ShareSignal::Declined { id }),
            "webrtc_stop" => Some(ShareSignal::Stopped { id }),
            _ => None,
        }
    }

    pub fn to_control(&self) -> Value {
        match self {
            ShareSignal::Offer(offer) => {
                let source = match offer.kind {
                    ShareKind::Screen => "monitor",
                    ShareKind::Window => "window",
                    ShareKind::Camera => "camera",
                };
                // Python refuses offers with a side below 240. The size is only for display.
                let size = [offer.size.0.clamp(240, 8192), offer.size.1.clamp(240, 8192)];
                json!({"kind": "webrtc_offer", "id": offer.id, "offer": {
                    "sdp": offer.sdp, "type": "offer", "resolution": size, "fps": offer.fps, "codec": "H264",
                    "bitrate": offer.bitrate, "system_audio": offer.sound, "source": source, "id": offer.id,
                }})
            }
            ShareSignal::Answer { id, sdp } => {
                json!({"kind": "webrtc_answer", "id": id, "answer": {"sdp": sdp, "type": "answer"}})
            }
            ShareSignal::Declined { id } => json!({"kind": "webrtc_decline", "id": id}),
            ShareSignal::Stopped { id } => json!({"kind": "webrtc_stop", "id": id}),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(kind: ShareKind) -> ShareOffer {
        let id = "a".repeat(32);
        ShareOffer { id, sdp: "v=0".into(), kind, size: (1920, 1200), fps: 60, bitrate: 20_000_000, sound: true }
    }

    #[test]
    fn signals_survive_the_trip() {
        let id = "b".repeat(32);
        for signal in [
            ShareSignal::Offer(offer(ShareKind::Screen)),
            ShareSignal::Offer(offer(ShareKind::Window)),
            ShareSignal::Offer(offer(ShareKind::Camera)),
            ShareSignal::Answer { id: id.clone(), sdp: "v=0".into() },
            ShareSignal::Declined { id: id.clone() },
            ShareSignal::Stopped { id },
        ] {
            assert_eq!(ShareSignal::read(&signal.to_control()), Some(signal));
        }
    }

    #[test]
    fn a_tiny_window_is_announced_with_the_smallest_size_python_takes() {
        let small = ShareOffer { size: (100, 900), ..offer(ShareKind::Window) };
        assert_eq!(ShareSignal::Offer(small).to_control()["offer"]["resolution"], json!([240, 900]));
    }

    #[test]
    fn bad_offers_are_refused() {
        let good = ShareSignal::Offer(offer(ShareKind::Screen)).to_control();
        assert!(ShareSignal::read(&good).is_some());
        for (field, value) in [
            ("id", json!("c".repeat(32))),
            ("sdp", json!("")),
            ("sdp", json!(5)),
            ("resolution", json!([1920])),
            ("resolution", json!([1920, 100])),
            ("resolution", json!([true, 1080])),
            ("fps", json!(0)),
            ("fps", json!(60.5)),
        ] {
            let mut bad = good.clone();
            bad["offer"][field] = value;
            assert_eq!(ShareSignal::read(&bad), None, "{field}");
        }
        assert_eq!(ShareSignal::read(&json!({"kind": "webrtc_stop", "id": "short"})), None);
    }
}
