//! `/settings`: a menu for the arrow keys. Every change is saved at once.
use crossterm::event::KeyCode;
use serde_json::{Map, Value};
use unicode_width::UnicodeWidthStr;
use wire_core::settings::{BITRATES, PROFILES, SIZES, SPEEDS, Settings, microphone, profile};
use wire_core::store::{DataDir, Local};
use wire_core::{Result, printable};
use wire_voice::device::{self, Info};

use crate::screen::{self, Style};
use crate::share;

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
        "Risky: the video engine of some cards hangs. For your next share, with a good connection only.",
    ),
    (Row::SystemAudio, "System audio", "Shares what your speakers play, encrypted like the picture."),
    (Row::Back, "Back", "Return to chat."),
];

/// What the rows from this one on are about.
const GROUPS: [(Row, &str); 4] =
    [(Row::Notifications, "GENERAL"), (Row::VoiceMode, "VOICE"), (Row::ShareSource, "SCREEN SHARE"), (Row::Back, "")];
const TITLE: &str = "WIRE SETTINGS";
const SAVED: &str = "Changes save automatically.";
const KEYS: &str = "Up/Down: select   Left/Right: change   Enter/Esc: back";
const FEWER_KEYS: &str = "Up/Down   Left/Right   Enter/Esc: back";
/// Columns of the names, with some room behind the longest.
const NAMES: usize = 26;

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

    /// As large as the screen, with the selected row on it.
    pub fn text(&self, size: (usize, usize)) -> Result<String> {
        let (settings, local) = (data()?.checked_settings()?, data()?.local()?);
        if screen::is_terminal() {
            return Ok(self.lay_out(&settings, &local, size, Style(true)));
        }
        // Somebody's program may read it.
        let row = |(index, (row, label, _)): (usize, &(Row, &str, &str))| {
            let (marker, value) = (if index == self.selected { ">" } else { " " }, self.value(*row, &settings, &local));
            format!("{marker} {label}{}{value}\n", if value.is_empty() { "" } else { ": " })
        };
        let rows: String = ROWS.iter().enumerate().map(row).collect();
        Ok(format!("{TITLE}  ({KEYS})\n{SAVED}\n\n{rows}\n{}", ROWS[self.selected].2))
    }

    fn lay_out(&self, settings: &Settings, local: &Local, (width, height): (usize, usize), style: Style) -> String {
        // Behind the marker, the name and the arrows around a value.
        let room = width.saturating_sub(2 + NAMES + 4);
        let explained = |row: usize| {
            let value = self.value(ROWS[row].0, settings, local);
            let whole = if value.width() > room { screen::fold(&value, width, 0) } else { Vec::new() };
            [whole, screen::fold(ROWS[row].2, width, 0)].concat()
        };
        // The same number of lines for every row, so that nothing jumps.
        let most_explained = (0..ROWS.len()).map(|row| explained(row).len()).max().unwrap_or(1);
        let small = height < 12;
        let below = if small { 1 } else { most_explained.min(height / 4) };
        let around = if small { 3 } else { 5 };
        let most = height.saturating_sub(below + around).max(1);

        let groups = GROUPS.iter().filter(|(_, name)| !name.is_empty()).count();
        let spaced = most >= ROWS.len() + groups + GROUPS.len() - 1;
        let (mut lines, mut selected) = (Vec::new(), 0);
        for (index, (row, label, _)) in ROWS.iter().enumerate() {
            if let Some((_, group)) = GROUPS.iter().find(|(first, _)| first == row) {
                lines.extend((spaced && index > 0).then(String::new));
                lines.extend((!group.is_empty()).then(|| style.dim(&screen::cut(&format!("  {group}"), width))));
            }
            let value = screen::cut(&self.value(*row, settings, local), room);
            let (name, on_it) = (screen::pad(label, NAMES), index == self.selected);
            let line = match (value.is_empty(), on_it) {
                (true, _) => format!("{} {label}", if on_it { ">" } else { " " }),
                (_, true) => format!("> {name}< {value} >"),
                // What is off steps back a little.
                (_, false) if value == "Off" && room > 3 => format!("  {name}  {}", style.dim(&value)),
                (_, false) => format!("  {name}  {value}"),
            };
            if on_it {
                selected = lines.len();
            }
            lines.push(if on_it {
                style.bold(&screen::cut(&line, width))
            } else if room > 3 {
                line
            } else {
                screen::cut(&line, width)
            });
        }

        let all = lines.len();
        let most = most.min(all);
        let first = selected.saturating_sub(most / 2).min(lines.len() - most);
        let hidden = |count: usize, side: &str| {
            let text = if count > 0 { format!("  {count} more {side}") } else { String::new() };
            style.dim(&screen::cut(&text, width))
        };
        let title = match width.checked_sub(TITLE.len() + 2) {
            Some(left) if left >= SAVED.len() => format!("{}  {}", style.bold(TITLE), style.dim(SAVED)),
            _ => style.bold(&screen::cut(TITLE, width)),
        };
        let mut text = vec![title, hidden(first, "above")];
        let after = hidden(lines.len() - first - most, "below");
        text.extend(lines.drain(first..first + most));
        text.push(after);
        // One empty line is enough when nothing can be below.
        text.extend((!small && most < all).then(String::new));
        let mut explained = explained(self.selected);
        explained.resize(below, String::new());
        text.extend(explained);
        if !small {
            text.push(style.dim(&screen::cut(if width < KEYS.len() { FEWER_KEYS } else { KEYS }, width)));
        }
        text.join("\n")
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
            Row::VoiceMode => if settings.push_to_talk() { "Push-to-talk" } else { "Always on" }.into(),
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
                for (name, value) in microphone(settings.push_to_talk()) {
                    set(name, value);
                }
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

    fn shown(selected: Row, size: (usize, usize)) -> Vec<String> {
        let mut menu = menu();
        menu.selected = ROWS.iter().position(|(row, ..)| *row == selected).unwrap();
        let text = menu.lay_out(&Settings::new(&Map::new()), &Local::default(), size, Style(false));
        text.split('\n').map(str::to_owned).collect()
    }

    #[test]
    fn the_menu_fits_every_screen_and_the_selected_row_is_on_it() {
        for size in [(200, 60), (80, 24), (60, 20), (40, 15), (30, 10), (12, 5)] {
            for (row, label, _) in ROWS {
                let lines = shown(row, size);
                assert!(lines.len() <= size.1, "{row:?} {size:?}: {lines:#?}");
                assert!(lines.iter().all(|line| line.width() <= size.0), "{row:?} {size:?}: {lines:#?}");
                let marked: Vec<&String> = lines.iter().filter(|line| line.starts_with('>')).collect();
                assert!(matches!(marked[..], [line] if line.contains(&label[..4])), "{row:?} {size:?}: {lines:#?}");
            }
        }
    }

    #[test]
    fn what_a_row_means_can_be_read_in_full() {
        let lines = shown(Row::ShareOnCard, (60, 24)).join(" ");
        assert!(lines.contains("with a good connection only."), "{lines}");
        let lines = shown(Row::Microphone, (40, 24)).join(" ");
        assert!(lines.contains("< What th… >") && lines.contains("What the system uses"), "{lines}");
        // It stays where it is from row to row.
        let place = |row| shown(row, (60, 24)).iter().position(|line| line == KEYS);
        assert_eq!(place(Row::Back), place(Row::ShareOnCard));
    }

    #[test]
    fn rows_that_do_not_fit_are_counted() {
        let lines = shown(Row::Notifications, (80, 24));
        assert_eq!((lines[1].as_str(), lines[2].as_str()), ("", "  GENERAL"));
        assert!(lines.iter().any(|line| line.ends_with("more below")), "{lines:#?}");
        let lines = shown(Row::Back, (80, 24));
        assert!(lines[1].ends_with("more above") && !lines.iter().any(|line| line.ends_with("below")), "{lines:#?}");
        assert!(!shown(Row::Echo, (80, 50)).join("").contains("more"));
    }
}
