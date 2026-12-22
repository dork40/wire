//! `/send`, `/file`, `/image`.
use std::collections::HashMap;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use wire_core::room::TransferOrder;
use wire_core::store::DataDir;
use wire_core::transfer::{Prepared, TransferEvent, What};
use wire_core::{Error, Result, printable};
use wire_p2p::client::Client;

/// The first characters of an id that people type.
const CODE: usize = 6;
/// Characters. Two pixels fit into one, on top of each other.
const PREVIEW: u32 = 48;
const VIDEOS: [&str; 6] = ["mp4", "mkv", "webm", "avi", "mov", "m4v"];

/// Who offered what, so that people only have to type the code.
#[derive(Default)]
pub struct Files {
    offers: HashMap<String, (String, What)>,
    paused: HashMap<String, String>,
}

fn megabytes(bytes: f64) -> f64 {
    bytes / 1024.0 / 1024.0
}

/// Python says "0 MB" for everything small.
fn size_text(bytes: u64) -> String {
    match bytes {
        0..1024 => format!("{bytes} bytes"),
        1024..1_048_576 => format!("{} KB", bytes / 1024),
        _ => format!("{:.0} MB", megabytes(bytes as f64)),
    }
}

fn word(what: What) -> &'static str {
    if what == What::Image { "image" } else { "file" }
}

fn is_video(path: &Path) -> bool {
    let end = path.extension().and_then(|end| end.to_str()).unwrap_or_default().to_lowercase();
    VIDEOS.contains(&end.as_str())
}

/// The first five seconds of a video, in a window of FFmpeg's player.
pub fn preview_video(text: &str) -> Result<()> {
    if text.trim().is_empty() {
        return Err(Error::Invalid("use: /preview <video path>"));
    }
    let path = path_from(text)?;
    if !path.is_file() || !is_video(&path) {
        return Err(Error::Invalid("choose an MP4, MKV, WEBM, AVI, MOV, or M4V video"));
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let mut command = std::process::Command::new("ffplay");
    command.args(["-t", "5", "-autoexit", "-window_title", &format!("Wire preview - {name}")]);
    // Not a relative path: one that begins with "-" or "http:" would mean something else to ffplay.
    command.arg("-i").arg(path.canonicalize()?);
    let quiet = std::process::Stdio::null;
    match command.stdin(quiet()).stdout(quiet()).stderr(quiet()).spawn() {
        Ok(mut player) => {
            std::thread::spawn(move || player.wait());
            println!("playing the first 5 seconds of {}", printable(&name));
            Ok(())
        }
        Err(_) => Err(Error::Invalid("video preview needs FFmpeg; install FFmpeg and restart Wire")),
    }
}

/// What someone typed or dragged into the terminal.
fn path_from(text: &str) -> Result<PathBuf> {
    let text = text.trim();
    let quoted = |quote: char| text.strip_prefix(quote).and_then(|text| text.strip_suffix(quote));
    let text = quoted('"').or(quoted('\'')).unwrap_or(text);
    let home = text.strip_prefix("~/").and_then(|rest| Some(std::env::home_dir()?.join(rest)));
    let path = home.unwrap_or_else(|| PathBuf::from(text));
    if path.exists() { Ok(path) } else { Err(Error::Invalid("there is no such file or folder")) }
}

fn find<T: Clone>(all: &HashMap<String, T>, code: &str) -> Option<(String, T)> {
    let code = code.to_lowercase();
    let mut matching = all.iter().filter(|(id, _)| !code.is_empty() && id.starts_with(&code));
    let (id, value) = matching.next()?;
    matching.next().is_none().then(|| (id.clone(), value.clone()))
}

impl Files {
    pub async fn send(&self, client: &Client, peer: &str, text: &str) -> Result<()> {
        // Python changes large images to WebP unless this is said. Here everything goes as it is.
        let text = text.trim();
        let path = path_from(text.strip_prefix("--original").unwrap_or(text))?;
        if path.is_dir() {
            println!("packing folder: {}", path.display());
        }
        let scratch = DataDir::new(DataDir::default_path()?).scratch();
        let prepared = tokio::task::spawn_blocking(move || Prepared::new(&path, &scratch)).await;
        let prepared = prepared.map_err(|_| Error::Invalid("internal error"))??;
        println!("{} offer sent: {} (waiting for them to accept)", word(prepared.what()), printable(prepared.name()));
        client.transfer(peer, TransferOrder::Offer(prepared)).await
    }

    pub async fn command(&mut self, client: &Client, command: &str, words: &[&str]) -> Result<()> {
        let kind = if command == "image" { What::Image } else { What::File };
        match words {
            [answer @ ("accept" | "decline"), code] => {
                let (id, (peer, what)) = find(&self.offers, code)
                    .filter(|(_, (_, what))| *what == kind)
                    .ok_or(Error::Invalid("no pending file or image with that code"))?;
                self.offers.remove(&id);
                client.transfer(&peer, TransferOrder::Answer { code: id, what, accept: *answer == "accept" }).await?;
                println!(
                    "{}",
                    match (what, *answer) {
                        (What::File, "accept") => "accepting encrypted file transfer...",
                        (What::File, _) => "file declined; nothing was downloaded",
                        (What::Image, "accept") => "image accepted",
                        (What::Image, _) => "image declined",
                    }
                );
                Ok(())
            }
            ["resume", code] if kind == What::File => {
                let (id, peer) = find(&self.paused, code).ok_or(Error::Invalid("no paused transfer with that code"))?;
                println!("resuming encrypted file transfer...");
                client.transfer(&peer, TransferOrder::Resume { code: id }).await
            }
            _ if kind == What::Image => Err(Error::Invalid("use: /image accept|decline <code>")),
            _ => Err(Error::Invalid("use: /file accept|decline|resume <code>")),
        }
    }

    /// The same words as in the Python client.
    pub fn show(&mut self, peer: &str, event: TransferEvent) {
        match event {
            TransferEvent::Offered { id, what, name, size, contents } => {
                let (name, code) = (printable(&name), &id[..CODE]);
                if what == What::Image {
                    let size = size / 1024;
                    println!(
                        "{peer} wants to send {name} ({size} KB). Type /image accept {code} or /image decline {code}"
                    );
                } else {
                    println!("{peer} wants to send {name} ({})", size_text(size));
                    contents.iter().for_each(|name| println!("  {}", printable(name)));
                    println!("Type /file accept {code} or /file decline {code}");
                }
                self.offers.insert(id, (peer.to_owned(), what));
            }
            TransferEvent::Declined { what, name } => println!("{} offer declined: {}", word(what), printable(&name)),
            TransferEvent::Sent { what: What::Image, name } => println!("sent image: {}", printable(&name)),
            TransferEvent::Sent { what: What::File, name } => println!("file sent and verified: {}", printable(&name)),
            TransferEvent::Received { what: What::Image, path } => {
                println!("image received: {}", path.display());
                if std::io::stdout().is_terminal() {
                    preview(&path);
                }
            }
            TransferEvent::Received { what: What::File, path } => {
                println!("file received and verified: {}", path.display());
                if is_video(&path) {
                    println!("video received. Type /preview \"{}\" to watch its first 5 seconds.", path.display());
                }
            }
            TransferEvent::Progress { sending, name, done, size, bytes_per_second } => {
                let left = (size.saturating_sub(done) as f64 / bytes_per_second.max(1.0)) as u64;
                println!(
                    "{} {}: {:5.1}%  {:.1}/{:.1} MB  {:.1} MB/s  ETA {}:{:02}",
                    if sending { "uploading" } else { "downloading" },
                    printable(&name),
                    done as f64 * 100.0 / size.max(1) as f64,
                    megabytes(done as f64),
                    megabytes(size as f64),
                    megabytes(bytes_per_second),
                    left / 60,
                    left % 60,
                );
            }
            TransferEvent::Paused { id, name } => {
                let code = &id[..CODE];
                println!(
                    "file transfer paused: {}; open a room with {peer} again and type /file resume {code}",
                    printable(&name)
                );
                self.paused.insert(id, peer.to_owned());
            }
            TransferEvent::Failed { what, name, why } => {
                println!("{} transfer failed: {}: {why}", word(what), printable(&name));
            }
        }
    }

    /// Offers end with the connection.
    pub fn peer_left(&mut self, peer: &str) {
        self.offers.retain(|_, (from, _)| from != peer);
    }
}

/// A small picture in the terminal. The file came from someone else, so size and memory are limited.
fn preview(path: &Path) {
    let read = || -> Option<image::RgbImage> {
        let mut reader = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?;
        let mut limits = image::Limits::default();
        (limits.max_image_width, limits.max_image_height) = (Some(20_000), Some(20_000));
        limits.max_alloc = Some(400 << 20);
        reader.limits(limits);
        Some(reader.decode().ok()?.thumbnail(PREVIEW, PREVIEW).to_rgb8())
    };
    let Some(picture) = read() else { return println!("[no preview]") };
    for y in (0..picture.height()).step_by(2) {
        let mut line = String::new();
        for x in 0..picture.width() {
            let [r, g, b] = picture.get_pixel(x, y).0;
            line += &format!("\x1b[38;2;{r};{g};{b}m");
            if let Some(below) = picture.get_pixel_checked(x, y + 1) {
                let [r, g, b] = below.0;
                line += &format!("\x1b[48;2;{r};{g};{b}m");
            }
            line.push('▀');
        }
        println!("{line}\x1b[0m");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_can_be_quoted_and_begin_at_home() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("a b.txt");
        std::fs::write(&file, "").unwrap();
        for text in
            [format!("{}", file.display()), format!(" \"{}\" ", file.display()), format!("'{}'", file.display())]
        {
            assert_eq!(path_from(&text).unwrap(), file);
        }
        assert!(path_from("~/").is_ok() && path_from("/no/such/file").is_err());
    }
}
