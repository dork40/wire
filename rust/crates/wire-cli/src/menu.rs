//! `/settings`: a menu for the arrow keys. Every change is saved at once.
use crossterm::event::KeyCode;
use serde_json::{Map, Value};
use wire_core::settings::{BITRATES, PROFILES, SIZES, SPEEDS, Settings, profile};
use wire_core::store::{DataDir, Local};
use wire_core::{Result, printable};
use wire_voice::device::{self, Info};

use crate::{screen, share};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Row {
    Notifications,
    RingSound,
    MessageSound,
    DoNotDisturb,
    GroupInvites,
    VoiceMode,
    Echo,
    Noise,
    Gain,
    Microphone,
    Speakers,
    ShareSource,
    ShareWindow,
    ShareMonitor,
    ShareSize,
    ShareSpeed,
    ShareBitrate,
    ShareProfile,
    Hardware,
    ShareOnCard,
    SystemAudio,
    Back,
}

const ROWS: [(Row, &str, &str); 22] = [
    (Row::Notifications, "Notifications", "They appear only while you look at another window."),
    (Row::RingSound, "Ringtone", "Rings when somebody calls you. Do Not Disturb keeps it quiet."),
    (Row::MessageSound, "Message sound", "Not for the room you are looking at. Do Not Disturb keeps it quiet."),
    (Row::DoNotDisturb, "Do Not Disturb", "Suppresses Wire notifications and tells the directory you are unavailable."),
    (Row::GroupInvites, "Allow group invites", "When off, the directory rejects new group invitations for you."),
    (
        Row::VoiceMode,
        "Voice activation",
        "Always on sends while you speak; push-to-talk needs /voice talk on or a bound key.",
    ),
    (Row::Echo, "Echo cancellation", "Applies to your next and current voice calls."),
    (Row::Noise, "Noise removal", "Higher noise removal can use more CPU."),
    (Row::Gain, "Auto volume", "Keeps voice volume steady."),
    (Row::Microphone, "Microphone", "Also changes a call that is going on."),
    (Row::Speakers, "Speakers", "Also changes a call that is going on."),
    (Row::ShareSource, "Share source", "Choose a whole monitor or one application window."),
    (Row::ShareWindow, "Share window", "Which window /share shows without being told."),
    (Row::ShareMonitor, "Share monitor", "Selects which display /share captures."),
    (
        Row::ShareSize,
        "Share resolution",
        "For every profile but auto. Higher ones need more encoder and network capacity.",
    ),
    (Row::ShareSpeed, "Share FPS target", "For every profile but auto. /share stats shows what is really sent."),
    (
        Row::ShareBitrate,
        "Share bitrate",
        "For every profile but auto. The most that is sent; it adapts to the network.",
    ),
    (Row::ShareProfile, "Share profile", "Auto adapts everything. The others are sensible starting points."),
    (Row::Hardware, "Watch with graphics card", "Off leaves showing other people's shares to the processor."),
    (
        Row::ShareOnCard,
        "Share with graphics card",
        "Risky: with some cards the whole screen hung. For your next share, with a good connection only.",
    ),
    (Row::SystemAudio, "System audio", "Shares what your speakers play, encrypted like the picture."),
    (Row::Back, "Back", "Return to chat."),
];

/// What can be chosen on this computer.
#[derive(Default)]
struct Choices {
    microphones: Vec<Info>,
    speakers: Vec<Info>,
    windows: Vec<String>,
    monitors: usize,
}

pub struct Menu {
    selected: usize,
    choices: Choices,
}

#[derive(Debug, PartialEq)]
pub enum Step {
    Stay,
    Changed,
    Close,
}

fn data() -> Result<DataDir> {
    Ok(DataDir::new(DataDir::default_path()?))
}

fn on(value: bool) -> String {
    if value { "On" } else { "Off" }.into()
}

/// The position after or before `at`, round and round.
fn step(at: usize, count: usize, forward: bool) -> usize {
    let count = count.max(1);
    (at.min(count - 1) + if forward { 1 } else { count - 1 }) % count
}

impl Menu {
    /// Asks the sound server and the desktop, so not on a network task.
    pub fn new() -> Menu {
        let sound = device::list().unwrap_or_default();
        let (windows, monitors) = share::sources();
        let choices = Choices { microphones: sound.microphones, speakers: sound.speakers, windows, monitors };
        Menu { selected: 0, choices }
    }

    /// Cut to the size of the screen, with the selected row on it.
    pub fn text(&self, (width, height): (usize, usize)) -> Result<String> {
        let (settings, local) = (data()?.checked_settings()?, data()?.local()?);
        let mut lines = vec![
            "WIRE SETTINGS  (Up/Down: select   Left/Right: change   Enter/Esc: back)".to_owned(),
            "Changes save automatically.".into(),
            String::new(),
        ];
        let most = height.saturating_sub(lines.len() + 3).clamp(1, ROWS.len());
        let first = self.selected.saturating_sub(most / 2).min(ROWS.len() - most);
        for (index, (row, label, _)) in ROWS.iter().enumerate().skip(first).take(most) {
            let (marker, value) = (if index == self.selected { ">" } else { " " }, self.value(*row, &settings, &local));
            lines.push(format!("{marker} {label}{}{value}", if value.is_empty() { "" } else { ": " }));
        }
        lines.extend([String::new(), ROWS[self.selected].2.to_owned()]);
        Ok(lines.iter().map(|line| screen::cut(line, width)).collect::<Vec<_>>().join("\n"))
    }

    fn value(&self, row: Row, settings: &Settings, local: &Local) -> String {
        let device = |devices: &[Info], chosen: &str| match devices.iter().find(|device| device.name == chosen) {
            Some(device) => printable(&device.label),
            None if chosen.is_empty() => "What the system uses".into(),
            None => "Not connected; using what the system uses".into(),
        };
        match row {
            Row::Notifications => on(settings.on("notifications")),
            Row::DoNotDisturb => on(settings.on("do_not_disturb")),
            Row::GroupInvites => on(settings.on("allow_group_invites")),
            Row::VoiceMode => if settings.text("voice_mode") == "open" { "Always on" } else { "Push-to-talk" }.into(),
            Row::Echo => on(settings.on("voice_echo")),
            Row::Noise => ["Off", "Light", "Normal", "Strong"][settings.number("voice_noise")].into(),
            Row::Gain => on(settings.on("voice_gain")),
            Row::Microphone => device(&self.choices.microphones, &local.microphone),
            Row::Speakers => device(&self.choices.speakers, &local.speaker),
            Row::ShareSource if settings.text("stream_source") == "window" => "Application window".into(),
            Row::ShareSource => "Monitor".into(),
            Row::ShareWindow if settings.text("stream_window").is_empty() => "Choose with arrows".into(),
            Row::ShareWindow => printable(settings.text("stream_window")),
            Row::ShareMonitor => settings.number("stream_monitor").min(self.choices.monitors.max(1)).to_string(),
            Row::ShareSize => format!("{}x{}", settings.size().0, settings.size().1),
            Row::ShareSpeed => settings.fps().to_string(),
            Row::ShareBitrate => format!("{} Mbps", settings.bitrate()),
            Row::ShareProfile => settings.text("stream_profile").into(),
            Row::Hardware => on(settings.on("stream_hardware")),
            Row::ShareOnCard => on(local.share_with_gpu),
            Row::RingSound => on(local.ring_sound),
            Row::MessageSound => on(local.message_sound),
            Row::SystemAudio => on(settings.on("stream_system_audio")),
            Row::Back => String::new(),
        }
    }

    pub fn key(&mut self, key: KeyCode) -> Result<Step> {
        match key {
            KeyCode::Up => self.selected = step(self.selected, ROWS.len(), false),
            KeyCode::Down => self.selected = step(self.selected, ROWS.len(), true),
            KeyCode::Esc | KeyCode::Char('q') => return Ok(Step::Close),
            KeyCode::Enter if ROWS[self.selected].0 == Row::Back => return Ok(Step::Close),
            KeyCode::Left | KeyCode::Right => {
                let (row, forward) = (ROWS[self.selected].0, key == KeyCode::Right);
                let settings = data()?.checked_settings()?;
                if matches!(
                    row,
                    Row::Microphone | Row::Speakers | Row::RingSound | Row::MessageSound | Row::ShareOnCard
                ) {
                    let local = self.of_this_computer(row, data()?.local()?, forward);
                    data()?.save_local(&local)?;
                } else {
                    let changes = self.change(row, &settings, forward);
                    if changes.is_empty() {
                        return Ok(Step::Stay);
                    }
                    data()?.change_settings(|all| all.extend(changes))?;
                }
                return Ok(Step::Changed);
            }
            _ => {}
        }
        Ok(Step::Stay)
    }

    fn of_this_computer(&self, row: Row, local: Local, forward: bool) -> Local {
        let next = |devices: &[Info], chosen: &str| {
            // The first choice is to have none.
            let at = devices.iter().position(|device| device.name == chosen).map_or(0, |at| at + 1);
            let at = step(at, devices.len() + 1, forward);
            at.checked_sub(1).map(|at| devices[at].name.clone()).unwrap_or_default()
        };
        match row {
            Row::Microphone => Local { microphone: next(&self.choices.microphones, &local.microphone), ..local },
            Row::Speakers => Local { speaker: next(&self.choices.speakers, &local.speaker), ..local },
            Row::RingSound => Local { ring_sound: !local.ring_sound, ..local },
            Row::MessageSound => Local { message_sound: !local.message_sound, ..local },
            Row::ShareOnCard => Local { share_with_gpu: !local.share_with_gpu, ..local },
            _ => local,
        }
    }

    fn change(&self, row: Row, settings: &Settings, forward: bool) -> Map<String, Value> {
        let mut changes = Map::new();
        let mut set = |name: &str, value: Value| drop(changes.insert(name.to_owned(), value));
        let switch = |name: &str| Value::from(!settings.on(name));
        let next = |name: &str, count: usize| Value::from(step(settings.number(name), count, forward));
        match row {
            Row::Notifications => set("notifications", switch("notifications")),
            Row::DoNotDisturb => set("do_not_disturb", switch("do_not_disturb")),
            Row::GroupInvites => set("allow_group_invites", switch("allow_group_invites")),
            Row::VoiceMode => {
                set("voice_mode", if settings.text("voice_mode") == "open" { "ptt" } else { "open" }.into());
            }
            Row::Echo => set("voice_echo", switch("voice_echo")),
            Row::Noise => set("voice_noise", next("voice_noise", 4)),
            Row::Gain => set("voice_gain", switch("voice_gain")),
            Row::ShareSource => {
                set(
                    "stream_source",
                    if settings.text("stream_source") == "window" { "monitor" } else { "window" }.into(),
                );
            }
            Row::ShareWindow if !self.choices.windows.is_empty() => {
                let at = self.choices.windows.iter().position(|title| title == settings.text("stream_window"));
                let at = at.map_or(0, |at| step(at, self.choices.windows.len(), forward));
                set("stream_window", self.choices.windows[at].as_str().into());
                set("stream_source", "window".into());
            }
            Row::ShareMonitor => {
                let at = step(settings.number("stream_monitor") - 1, self.choices.monitors, forward);
                set("stream_monitor", (at + 1).into());
            }
            Row::ShareSize => set("stream_resolution", next("stream_resolution", SIZES.len())),
            Row::ShareSpeed => set("stream_fps", next("stream_fps", SPEEDS.len())),
            Row::ShareBitrate => set("stream_bitrate", next("stream_bitrate", BITRATES.len())),
            Row::ShareProfile => {
                let at = PROFILES.iter().position(|name| *name == settings.text("stream_profile")).unwrap_or(0);
                let name = PROFILES[step(at, PROFILES.len(), forward)];
                set("stream_profile", name.into());
                if let Some([size, speed, bitrate]) = profile(name) {
                    set("stream_resolution", size.into());
                    set("stream_fps", speed.into());
                    set("stream_bitrate", bitrate.into());
                }
            }
            Row::Hardware => set("stream_hardware", switch("stream_hardware")),
            Row::SystemAudio => set("stream_system_audio", switch("stream_system_audio")),
            Row::ShareWindow
            | Row::Microphone
            | Row::Speakers
            | Row::RingSound
            | Row::MessageSound
            | Row::ShareOnCard
            | Row::Back => {}
        }
        changes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn menu() -> Menu {
        let info = |name: &str| Info { name: name.into(), label: name.to_uppercase(), default: false };
        let choices = Choices {
            microphones: vec![info("one"), info("two")],
            speakers: Vec::new(),
            windows: vec!["Notes".into(), "Game".into()],
            monitors: 2,
        };
        Menu { selected: 0, choices }
    }

    /// The settings after pressing right this many times.
    fn pressed(row: Row, times: usize) -> Settings {
        let (menu, mut all) = (menu(), Map::new());
        for _ in 0..times {
            let changes = menu.change(row, &Settings::new(&all), true);
            all.extend(changes);
        }
        Settings::new(&all)
    }

    #[test]
    fn every_row_changes_and_comes_round_again() {
        let start = Settings::new(&Map::new());
        for (row, times) in [
            (Row::Notifications, 2),
            (Row::DoNotDisturb, 2),
            (Row::GroupInvites, 2),
            (Row::VoiceMode, 2),
            (Row::Echo, 2),
            (Row::Noise, 4),
            (Row::Gain, 2),
            (Row::ShareSource, 2),
            (Row::ShareMonitor, 2),
            (Row::ShareSize, SIZES.len()),
            (Row::ShareSpeed, SPEEDS.len()),
            (Row::ShareBitrate, BITRATES.len()),
            (Row::Hardware, 2),
            (Row::SystemAudio, 2),
        ] {
            let value = |settings: &Settings| menu().value(row, settings, &Local::default());
            assert_ne!(value(&pressed(row, 1)), value(&start), "{row:?}");
            assert_eq!(value(&pressed(row, times)), value(&start), "{row:?}");
        }
        assert!(menu().change(Row::Back, &start, true).is_empty());
    }

    #[test]
    fn a_profile_brings_its_numbers_and_a_window_becomes_the_source() {
        let gaming = pressed(Row::ShareProfile, 4);
        assert_eq!(
            (gaming.text("stream_profile"), gaming.size(), gaming.fps(), gaming.bitrate()),
            ("gaming", (1920, 1080), 60, 20)
        );
        let window = pressed(Row::ShareWindow, 2);
        assert_eq!((window.text("stream_window"), window.text("stream_source")), ("Game", "window"));
    }

    #[test]
    fn devices_include_the_choice_of_the_system() {
        let mut local = Local::default();
        let mut seen = Vec::new();
        for _ in 0..3 {
            local = menu().of_this_computer(Row::Microphone, local, true);
            seen.push(local.microphone.clone());
        }
        assert_eq!(seen, ["one", "two", ""]);
        assert_eq!(menu().of_this_computer(Row::Speakers, local, true).speaker, "", "there are none");
    }

    #[test]
    fn the_card_encodes_only_when_asked_to() {
        let start = Local::default();
        assert!(!start.share_with_gpu && start.ring_sound && start.message_sound);
        for row in [Row::ShareOnCard, Row::RingSound, Row::MessageSound] {
            let once = menu().of_this_computer(row, start.clone(), true);
            assert_ne!(once, start);
            assert_eq!(menu().of_this_computer(row, once, false), start);
        }
    }
}
