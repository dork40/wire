//! The settings both clients share: defaults, limits and synchronisation, all as in the Python client.
use serde_json::{Map, Value, json};

pub const SIZES: [(u32, u32); 7] =
    [(640, 360), (854, 480), (1280, 720), (1600, 900), (1920, 1080), (2560, 1440), (3840, 2160)];
pub const SPEEDS: [u32; 4] = [15, 24, 30, 60];
/// Mbit/s.
pub const BITRATES: [u32; 8] = [1, 2, 4, 8, 12, 20, 35, 50];
pub const PROFILES: [&str; 6] = ["auto", "low-resource", "balanced", "smooth", "gaming", "ultra"];
/// They belong to one computer and stay there.
const DEVICE_LOCAL: [&str; 7] = [
    "voice_input",
    "voice_output",
    "voice_input_name",
    "voice_output_name",
    "stream_monitor",
    "stream_window",
    "stream_source",
];
const UPDATED: &str = "_sync_updated";

/// What is in the file, with defaults for what is missing and limits for what makes no sense.
#[derive(Clone, Debug, PartialEq)]
pub struct Settings(Map<String, Value>);

impl Settings {
    pub fn new(saved: &Map<String, Value>) -> Settings {
        let mut all = saved.clone();
        let mut set = |name: &str, value: Value| drop(all.insert(name.to_owned(), value));
        let switch = |name: &str, default: bool| saved.get(name).and_then(Value::as_bool).unwrap_or(default);
        let number = |name: &str, default: u64, range: std::ops::RangeInclusive<u64>| {
            saved.get(name).and_then(Value::as_u64).unwrap_or(default).clamp(*range.start(), *range.end())
        };
        let text = |name: &str| saved.get(name).and_then(Value::as_str).unwrap_or_default();
        let one_of = |name: &str, choices: &[&str]| {
            choices.iter().find(|choice| **choice == text(name)).copied().unwrap_or(choices[0]).to_owned()
        };
        let effects = switch("voice_effects", true);
        for (name, default) in [
            ("notifications", true),
            ("do_not_disturb", false),
            ("allow_group_invites", true),
            ("voice_effects", true),
            ("voice_echo", effects),
            ("voice_gain", true),
            ("stream_hardware", true),
            ("stream_system_audio", false),
        ] {
            set(name, switch(name, default).into());
        }
        set("voice_noise", number("voice_noise", if effects { 2 } else { 0 }, 0..=3).into());
        set("stream_monitor", number("stream_monitor", 1, 1..=64).into());
        set("stream_resolution", number("stream_resolution", 2, 0..=SIZES.len() as u64 - 1).into());
        set("stream_fps", number("stream_fps", 2, 0..=SPEEDS.len() as u64 - 1).into());
        set("stream_bitrate", number("stream_bitrate", 3, 0..=BITRATES.len() as u64 - 1).into());
        set("stream_window", text("stream_window").chars().take(256).collect::<String>().into());
        set("voice_mode", one_of("voice_mode", &["ptt", "open"]).into());
        set("stream_source", one_of("stream_source", &["monitor", "window"]).into());
        set("stream_profile", one_of("stream_profile", &PROFILES).into());
        set("stream_latency", one_of("stream_latency", &["low", "balanced"]).into());
        for (name, default) in [
            ("voice_input", Value::Null),
            ("voice_output", Value::Null),
            ("voice_input_name", json!("")),
            ("voice_output_name", json!("")),
            ("stream_codec", json!("auto")),
            ("voice_ptt_key", json!("f12")),
            ("voice_volumes", json!({})),
            (UPDATED, json!(0)),
        ] {
            set(name, saved.get(name).cloned().unwrap_or(default));
        }
        Settings(all)
    }

    pub fn on(&self, name: &str) -> bool {
        self.0[name].as_bool().unwrap_or_default()
    }

    pub fn number(&self, name: &str) -> usize {
        self.0[name].as_u64().unwrap_or_default() as usize
    }

    pub fn text(&self, name: &str) -> &str {
        self.0[name].as_str().unwrap_or_default()
    }

    /// When they were changed last, in nanoseconds. 0: never.
    pub fn updated(&self) -> u64 {
        self.0[UPDATED].as_u64().unwrap_or_default()
    }

    pub fn size(&self) -> (u32, u32) {
        SIZES[self.number("stream_resolution")]
    }

    pub fn fps(&self) -> u32 {
        SPEEDS[self.number("stream_fps")]
    }

    /// Mbit/s.
    pub fn bitrate(&self) -> u32 {
        BITRATES[self.number("stream_bitrate")]
    }

    /// What `sync_put_settings` carries, before encryption.
    pub fn snapshot(&self) -> Value {
        json!({"updated": self.updated(), "settings": self.0})
    }

    /// The settings from another computer, when they are newer than these.
    pub fn newer(&self, snapshot: &Value) -> Option<Map<String, Value>> {
        let updated = snapshot["updated"].as_u64().filter(|updated| *updated > self.updated())?;
        let mut settings = snapshot["settings"].as_object()?.clone();
        settings.insert(UPDATED.into(), updated.into());
        for name in DEVICE_LOCAL {
            settings.insert(name.into(), self.0[name].clone());
        }
        Some(Settings::new(&settings).0)
    }
}

/// Size, speed and bitrate that belong to a profile, as positions in the lists above.
pub fn profile(name: &str) -> Option<[u64; 3]> {
    Some(match name {
        "low-resource" => [1, 2, 1],
        "balanced" => [2, 2, 2],
        "smooth" => [4, 3, 4],
        "gaming" => [4, 3, 5],
        "ultra" => [5, 3, 5],
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(value: Value) -> Settings {
        Settings::new(value.as_object().unwrap())
    }

    #[test]
    fn nonsense_becomes_a_default_or_the_nearest_limit() {
        let odd = settings(json!({"voice_noise": 9, "stream_fps": -1, "stream_resolution": 99, "notifications": "x",
                                  "stream_profile": "best", "voice_effects": false, "later": 5}));
        assert_eq!((odd.number("voice_noise"), odd.fps(), odd.size()), (3, 30, (3840, 2160)));
        assert_eq!((odd.on("notifications"), odd.text("stream_profile"), odd.on("voice_echo")), (true, "auto", false));
        assert_eq!(odd.0["later"], 5, "entries of a newer version stay");
        let none = settings(json!({}));
        assert_eq!((none.size(), none.fps(), none.bitrate(), none.updated()), ((1280, 720), 30, 8, 0));
        assert_eq!((none.text("voice_mode"), none.number("voice_noise")), ("ptt", 2));
    }

    #[test]
    fn only_newer_settings_are_taken_and_devices_stay() {
        let here =
            settings(json!({"_sync_updated": 1_900_000_000_000_000_001_u64, "stream_monitor": 2, "voice_gain": false}));
        let there = settings(
            json!({"_sync_updated": 1_900_000_000_000_000_002_u64, "stream_monitor": 1, "voice_mode": "open"}),
        );
        assert_eq!(there.newer(&here.snapshot()), None);
        assert_eq!(here.newer(&here.snapshot()), None);
        let taken = Settings(here.newer(&there.snapshot()).unwrap());
        assert_eq!(
            (taken.number("stream_monitor"), taken.text("voice_mode"), taken.on("voice_gain")),
            (2, "open", true)
        );
        assert_eq!(taken.updated(), there.updated());
        for nonsense in
            [json!(null), json!({"updated": 1e30, "settings": {}}), json!({"updated": u64::MAX, "settings": 3})]
        {
            assert_eq!(here.newer(&nonsense), None);
        }
    }
}
