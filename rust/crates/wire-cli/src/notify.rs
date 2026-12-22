//! Desktop notifications, shown only while the user looks at something else.
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use wire_core::store::DataDir;
use wire_core::{Error, Result, printable};

use crate::screen;

/// Someone who writes a hundred lines a second gets one notification, not a hundred programs.
const PAUSE: Duration = Duration::from_secs(1);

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
    if !cfg!(unix) {
        return Err(Error::Invalid("notifications are not available on this system yet"));
    }
    // The text may contain markup for the desktop, and part of it came from someone else.
    let text = printable(text).replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let mut command = Command::new("notify-send");
    command.args(["--app-name=Wire", "--", "Wire", &text]);
    let child = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    let mut child = child.map_err(|_| Error::Invalid("notifications need the program notify-send (libnotify)"))?;
    std::thread::spawn(move || child.wait());
    Ok(())
}
