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

fn megabytes(bytes: u64) -> String {
    if bytes < 1_000_000 { format!("{} KB", bytes.div_ceil(1000)) } else { format!("{:.1} MB", bytes as f64 / 1e6) }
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
            println!("packing the folder...");
        }
        let scratch = DataDir::new(DataDir::default_path()?).scratch();
        let prepared = tokio::task::spawn_blocking(move || Prepared::new(&path, &scratch)).await;
        let prepared = prepared.map_err(|_| Error::Invalid("internal error"))??;
        println!("offer sent: {}; waiting for them to accept", printable(prepared.name()));
        client.transfer(peer, TransferOrder::Offer(prepared)).await
    }

    pub async fn command(&mut self, client: &Client, command: &str, words: &[&str]) -> Result<()> {
        let kind = if command == "image" { What::Image } else { What::File };
        match words {
            [answer @ ("accept" | "decline"), code] => {
                let (id, (peer, what)) = find(&self.offers, code)
                    .filter(|(_, (_, what))| *what == kind)
                    .ok_or(Error::Invalid("nothing with that code is offered"))?;
                self.offers.remove(&id);
                client.transfer(&peer, TransferOrder::Answer { code: id, what, accept: *answer == "accept" }).await?;
                println!("{}", if *answer == "accept" { "accepted" } else { "declined; nothing was downloaded" });
                Ok(())
            }
            ["resume", code] if kind == What::File => {
                let (id, peer) = find(&self.paused, code).ok_or(Error::Invalid("no paused transfer with that code"))?;
                client.transfer(&peer, TransferOrder::Resume { code: id }).await
            }
            _ if kind == What::Image => Err(Error::Invalid("use: /image accept|decline <code>")),
            _ => Err(Error::Invalid("use: /file accept|decline|resume <code>")),
        }
    }

    pub fn show(&mut self, peer: &str, event: TransferEvent) {
        match event {
            TransferEvent::Offered { id, what, name, size, contents } => {
                println!("{peer} wants to send {} ({})", printable(&name), megabytes(size));
                contents.iter().for_each(|name| println!("  {}", printable(name)));
                let (word, code) = (if what == What::Image { "image" } else { "file" }, &id[..CODE]);
                println!("Type /{word} accept {code} or /{word} decline {code}");
                self.offers.insert(id, (peer.to_owned(), what));
            }
            TransferEvent::Declined { name } => println!("{peer} declined {}", printable(&name)),
            TransferEvent::Sent { name } => println!("sent: {}", printable(&name)),
            TransferEvent::Received { what, path } => {
                self.paused.retain(|_, from| from != peer);
                println!("received and checked: {}", path.display());
                let end = path.extension().and_then(|end| end.to_str()).unwrap_or_default().to_lowercase();
                if what == What::Image && std::io::stdout().is_terminal() {
                    preview(&path);
                } else if VIDEOS.contains(&end.as_str()) {
                    println!("/preview \"{}\" plays its first 5 seconds", path.display());
                }
            }
            TransferEvent::Progress { sending, name, done, size, bytes_per_second } => {
                let left = size.saturating_sub(done) as f64 / bytes_per_second.max(1.0);
                println!(
                    "{} {}: {:.0}%, {} of {}, {}/s, {}:{:02} left",
                    if sending { "sending" } else { "receiving" },
                    printable(&name),
                    done as f64 * 100.0 / size.max(1) as f64,
                    megabytes(done),
                    megabytes(size),
                    megabytes(bytes_per_second as u64),
                    left as u64 / 60,
                    left as u64 % 60,
                );
            }
            TransferEvent::Paused { id, name } => {
                println!(
                    "{} is not complete: open a room with {peer} again and type /file resume {}",
                    printable(&name),
                    &id[..CODE]
                );
                self.paused.insert(id, peer.to_owned());
            }
            TransferEvent::Failed { name, why } => println!("{}: {why}", printable(&name)),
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
