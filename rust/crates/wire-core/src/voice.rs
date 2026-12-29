//! What two clients tell each other about a voice call (PROTOCOL.md, section 8). The sound itself is separate.
use serde_json::{Value, json};

use crate::valid_user_name;

/// Python reads as many.
const MOST_NAMES: usize = 16;

#[derive(Clone, Debug, PartialEq)]
pub enum VoiceSignal {
    Offer {
        /// Without it they only know raw sound.
        opus: bool,
        /// Someone already in the call has told them about us.
        mesh: bool,
    },
    Accept {
        opus: bool,
    },
    End,
    /// Everyone in the call, for those who are not connected with each other yet.
    Roster(Vec<String>),
    /// Seconds on the sender's clock. They come back unchanged.
    Ping(f64),
    Pong(f64),
    /// How our voice arrives there, in percent and milliseconds.
    Report {
        loss: f64,
        jitter: f64,
    },
}

impl VoiceSignal {
    /// `None` for anything unknown or senseless.
    pub fn read(frame: &Value) -> Option<VoiceSignal> {
        let opus = || frame["codecs"].as_array().is_some_and(|codecs| codecs.iter().any(|codec| codec == "opus"));
        let number = |name: &str| frame[name].as_f64().filter(|number| number.is_finite());
        Some(match frame["kind"].as_str()? {
            "offer" => VoiceSignal::Offer { opus: opus(), mesh: frame["mesh"] == true },
            "accept" => VoiceSignal::Accept { opus: opus() },
            "end" => VoiceSignal::End,
            "roster" => {
                let names = frame["names"].as_array()?.iter().take(MOST_NAMES).filter_map(Value::as_str);
                VoiceSignal::Roster(names.filter(|name| valid_user_name(name)).map(str::to_lowercase).collect())
            }
            "ping" => VoiceSignal::Ping(number("t")?),
            "pong" => VoiceSignal::Pong(number("t")?),
            "report" => VoiceSignal::Report {
                loss: number("loss")?.clamp(0.0, 100.0),
                jitter: number("jitter")?.clamp(0.0, 1000.0),
            },
            _ => return None,
        })
    }

    pub fn to_frame(&self) -> Value {
        match self {
            VoiceSignal::Offer { opus, mesh } => {
                let mut frame = json!({"kind": "offer", "codecs": codecs(*opus)});
                if *mesh {
                    frame["mesh"] = true.into();
                }
                frame
            }
            VoiceSignal::Accept { opus } => json!({"kind": "accept", "codecs": codecs(*opus)}),
            VoiceSignal::End => json!({"kind": "end"}),
            VoiceSignal::Roster(names) => json!({"kind": "roster", "names": names}),
            VoiceSignal::Ping(t) => json!({"kind": "ping", "t": t}),
            VoiceSignal::Pong(t) => json!({"kind": "pong", "t": t}),
            VoiceSignal::Report { loss, jitter } => json!({"kind": "report", "loss": loss, "jitter": jitter}),
        }
    }
}

fn codecs(opus: bool) -> &'static [&'static str] {
    if opus { &["opus"] } else { &[] }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signals_survive_the_trip() {
        for signal in [
            VoiceSignal::Offer { opus: true, mesh: false },
            VoiceSignal::Offer { opus: false, mesh: true },
            VoiceSignal::Accept { opus: true },
            VoiceSignal::End,
            VoiceSignal::Roster(vec!["anna".into(), "bob".into()]),
            VoiceSignal::Ping(12.5),
            VoiceSignal::Pong(-3.0),
            VoiceSignal::Report { loss: 1.5, jitter: 20.0 },
        ] {
            assert_eq!(VoiceSignal::read(&signal.to_frame()), Some(signal));
        }
    }

    #[test]
    fn nonsense_is_refused_or_limited() {
        for bad in [json!({}), json!({"kind": "ping"}), json!({"kind": "ping", "t": "x"}), json!({"kind": "roster"})] {
            assert_eq!(VoiceSignal::read(&bad), None, "{bad}");
        }
        let report = VoiceSignal::read(&json!({"kind": "report", "loss": 1e9, "jitter": -5}));
        assert_eq!(report, Some(VoiceSignal::Report { loss: 100.0, jitter: 0.0 }));
        let mut names = vec![json!("Bob"), json!("../x"), json!(5)];
        names.resize(500, json!("carol"));
        let Some(VoiceSignal::Roster(names)) = VoiceSignal::read(&json!({"kind": "roster", "names": names})) else {
            panic!()
        };
        assert_eq!((names.len(), names[0].as_str()), (14, "bob"));
    }
}
