//! Desktop notifications, shown only while the user looks at something else.
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use wire_core::store::{DataDir, Local};
use wire_core::{Error, Result, printable};

use wire_voice::sounds::{self, Playing};

use crate::screen;

/// Someone who writes a hundred lines a second gets one notification, not a hundred programs.
const PAUSE: Duration = Duration::from_secs(1);

/// Messages closer together than this are one burst with one sound.
const BURST: Duration = Duration::from_secs(3);
/// Nobody answers after that.
const RINGING: Duration = Duration::from_secs(60);

/// Whether this sound is wanted now. WIRE_TEST_SOUNDS is a file for the names of sounds, which are not played then.
fn wanted(name: &str, on: impl Fn(&Local) -> bool) -> bool {
    let Ok(data) = DataDir::default_path().map(DataDir::new) else { return false };
    let disturb = data.checked_settings().is_ok_and(|settings| !settings.on("do_not_disturb"));
    if !disturb || !data.local().is_ok_and(|local| on(&local)) {
        return false;
    }
    let Some(file) = std::env::var_os("WIRE_TEST_SOUNDS") else { return true };
    if let Ok(mut file) = std::fs::OpenOptions::new().append(true).create(true).open(file) {
        let _ = writeln!(file, "{name}");
    }
    false
}

/// Rings until it is dropped.
pub fn ring() -> Option<Playing> {
    wanted("ring", |local| local.ring_sound).then(|| sounds::repeat(sounds::RING, RINGING))
}

/// A message has come. `seen` when it is in the chat the user looks at.
pub fn ping(seen: bool) {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let last = LAST.lock().unwrap_or_else(std::sync::PoisonError::into_inner).replace(Instant::now());
    let burst = last.is_some_and(|last| last.elapsed() < BURST);
    if !burst && !seen && wanted("ping", |local| local.message_sound) {
        sounds::once(sounds::PING);
    }
}

pub fn toast(text: &str) {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let settings = DataDir::default_path().and_then(|path| DataDir::new(path).checked_settings());
    let wanted = settings.is_ok_and(|settings| settings.on("notifications") && !settings.on("do_not_disturb"));
    if !wanted || screen::looking() {
        return;
    }
    let mut last = LAST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if last.is_none_or(|last| last.elapsed() >= PAUSE) {
        *last = Some(Instant::now());
        let _ = show(text);
    }
}

/// Always, whatever the settings say.
pub fn show(text: &str) -> Result<()> {
    let mut command = command(&printable(text));
    let child = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    let missing = if cfg!(windows) { "PowerShell" } else { "the program notify-send (libnotify)" };
    let mut child = child.map_err(|_| Error::Media(format!("notifications need {missing}")))?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

#[cfg(not(windows))]
fn command(text: &str) -> Command {
    // The text may contain markup for the desktop, and part of it came from someone else.
    let text = text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let mut command = Command::new("notify-send");
    command.args(["--app-name=Wire", "--", "Wire", &text]);
    command
}

/// Windows drops the newer kind of notification from programs without an entry in the start menu. An icon next to the clock that
/// goes away again always works. The text goes through the environment, so nothing in it can become a command.
#[cfg(windows)]
fn command(text: &str) -> Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const SCRIPT: &str = "Add-Type -AssemblyName System.Windows.Forms, System.Drawing; \
        $n = New-Object System.Windows.Forms.NotifyIcon; $n.Icon = [System.Drawing.SystemIcons]::Information; \
        $n.Visible = $true; $n.ShowBalloonTip(5000, 'Wire', $env:WIRE_NOTE, 'None'); \
        [System.Windows.Forms.Application]::DoEvents(); Start-Sleep -Milliseconds 5200; $n.Dispose()";
    let mut command = Command::new("powershell.exe");
    command.args(["-NoProfile", "-NonInteractive", "-STA", "-WindowStyle", "Hidden", "-Command", SCRIPT]);
    command.env("WIRE_NOTE", text).creation_flags(CREATE_NO_WINDOW);
    command
}
