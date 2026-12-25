//! Files and images: offers, sending in pieces, receiving with checks (PROTOCOL.md, section 8).
//!
//! `Transfers` belongs to a person, not to a connection. What was interrupted goes on in the next room with them.
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::crypto::{b64, unb64};
use crate::session::{Kind, Session};
use crate::{Error, Result, new_id, valid_id};

pub const MAX_FILE: u64 = 2 << 30;
pub const MAX_IMAGE: u64 = 20 << 20;
const FILE_PIECE: usize = 128 * 1024;
const IMAGE_PIECE: usize = 40 * 1024;
const IMAGES: [&str; 6] = ["png", "jpg", "jpeg", "gif", "bmp", "webp"];
/// Offers of one person that wait for an answer. More are declined.
const MOST_OFFERS: usize = 32;
const MOST_CONTENTS: usize = 50;
/// Characters of a name in a ZIP file. The offer has to fit into one frame.
const LONGEST_SHOWN: usize = 200;
const REPORT_EVERY: Duration = Duration::from_secs(1);
/// Bytes. File systems allow 255, and " (2)" and ".part" have to fit as well.
const LONGEST_NAME: usize = 180;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum What {
    File,
    Image,
}

#[derive(Debug, PartialEq)]
pub enum TransferEvent {
    Offered {
        id: String,
        what: What,
        name: String,
        size: u64,
        contents: Vec<String>,
    },
    Declined {
        what: What,
        name: String,
    },
    /// They have it, complete and checked. Images are not confirmed: they are only sent.
    Sent {
        what: What,
        name: String,
    },
    Received {
        what: What,
        path: PathBuf,
    },
    Progress {
        sending: bool,
        name: String,
        done: u64,
        size: u64,
        bytes_per_second: f64,
    },
    /// `/file resume` goes on with it.
    Paused {
        id: String,
        name: String,
    },
    Failed {
        what: What,
        name: String,
        why: String,
    },
}

/// Something to send, encrypted by `seal`.
#[derive(Debug)]
pub enum TransferFrame {
    Json(Kind, Value),
    Piece { id: String, offset: u64, data: Vec<u8> },
}

impl TransferFrame {
    pub fn seal(&self, session: &mut Session) -> Result<Vec<u8>> {
        match self {
            TransferFrame::Json(kind, value) => session.seal_json(*kind, value),
            TransferFrame::Piece { id, offset, data } => session.seal_file_chunk(id, *offset, data),
        }
    }
}

pub type Outcome = (Option<TransferEvent>, Option<TransferFrame>);

fn control(kind: &str, id: &str) -> TransferFrame {
    TransferFrame::Json(Kind::Control, json!({"kind": kind, "id": id}))
}

/// A file that is ready to be offered. Making one reads the whole file, so not on a network task.
pub struct Prepared {
    path: PathBuf,
    name: String,
    size: u64,
    sha256: String,
    what: What,
    contents: Vec<String>,
    /// Packed for this, and deleted with it.
    temporary: bool,
}

impl Drop for Prepared {
    fn drop(&mut self) {
        if self.temporary {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl Prepared {
    /// Folders are packed into one file in `scratch`.
    pub fn new(path: &Path, scratch: &Path) -> Result<Prepared> {
        let folder = path.is_dir();
        let path = if folder { pack(path, scratch)? } else { path.to_owned() };
        let prepared = Prepared::from_file(path.clone(), folder);
        if folder && prepared.is_err() {
            let _ = fs::remove_file(path);
        }
        prepared
    }

    fn from_file(path: PathBuf, temporary: bool) -> Result<Prepared> {
        // Anything else, like a pipe, might never end.
        if !path.is_file() {
            return Err(Error::Invalid("there is no such file or folder"));
        }
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(Error::Invalid("the name of the file is not text"))?;
        let name = name.to_owned();
        let what = if is_image(&name) { What::Image } else { What::File };
        let mut file = File::open(&path)?;
        let size = file.metadata()?.len();
        match what {
            What::Image if size > MAX_IMAGE => return Err(Error::Invalid("images can have 20 MB at most")),
            What::File if size > MAX_FILE => return Err(Error::Invalid("files can have 2 GB at most")),
            _ => {}
        }
        let sha256 = digest(&mut file)?;
        let contents = if extension(&name) == "zip" { contents(&path) } else { Vec::new() };
        Ok(Prepared { path, name, size, sha256, what, contents, temporary })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn what(&self) -> What {
        self.what
    }
}

fn digest(file: &mut File) -> std::io::Result<String> {
    let mut hash = Sha256::new();
    let mut piece = vec![0; 1 << 20];
    loop {
        let read = file.read(&mut piece)?;
        if read == 0 {
            return Ok(hex::encode(hash.finalize()));
        }
        hash.update(&piece[..read]);
    }
}

fn extension(name: &str) -> String {
    Path::new(name).extension().and_then(|end| end.to_str()).unwrap_or_default().to_lowercase()
}

fn is_image(name: &str) -> bool {
    IMAGES.contains(&extension(name).as_str())
}

/// Only names, for the one who decides about the offer.
fn contents(path: &Path) -> Vec<String> {
    let Some(archive) = File::open(path).ok().and_then(|file| zip::ZipArchive::new(file).ok()) else {
        return vec!["[Could not read ZIP contents]".into()];
    };
    let names = archive.file_names().filter_map(|name| Some(name.ok()?.into_owned()));
    let names = names.filter(|name| !name.ends_with('/')).take(MOST_CONTENTS);
    names.map(|name| name.chars().take(LONGEST_SHOWN).collect()).collect()
}

fn pack(folder: &Path, scratch: &Path) -> Result<PathBuf> {
    let folder = folder.canonicalize()?;
    let name = folder.file_name().and_then(|name| name.to_str()).ok_or(Error::Invalid("this folder has no name"))?;
    fs::create_dir_all(scratch)?;
    let path = scratch.join(format!("{name}-{}.zip", &new_id()?[..8]));
    let write = || -> Result<()> {
        let mut archive = zip::ZipWriter::new(File::create_new(&path)?);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .large_file(true);
        let mut folders = vec![folder.clone()];
        while let Some(next) = folders.pop() {
            let mut entries = fs::read_dir(&next)?.collect::<std::io::Result<Vec<_>>>()?;
            entries.sort_by_key(fs::DirEntry::file_name);
            for entry in entries {
                // Links are left out: they may lead anywhere, also outside of what is meant to be sent.
                let (kind, path) = (entry.file_type()?, entry.path());
                if kind.is_dir() {
                    folders.push(path);
                } else if kind.is_file() {
                    let inside = Path::new(name).join(path.strip_prefix(&folder).unwrap_or(&path));
                    let inside = inside.to_string_lossy().replace('\\', "/");
                    archive.start_file(inside, options).map_err(std::io::Error::other)?;
                    std::io::copy(&mut File::open(&path)?, &mut archive)?;
                }
            }
        }
        archive.finish().map_err(std::io::Error::other)?;
        Ok(())
    };
    let written = write();
    if written.is_err() {
        let _ = fs::remove_file(&path);
    }
    written.map(|()| path)
}

struct Upload {
    prepared: Prepared,
    /// Open while it is being sent.
    file: Option<File>,
    sent: u64,
    pieces: u64,
    pace: Pace,
}

struct Offer {
    what: What,
    /// As they wrote it, for comparison.
    name: String,
    size: u64,
    sha256: String,
}

struct Download {
    offer: Offer,
    target: PathBuf,
    part: PathBuf,
    file: File,
    hash: Sha256,
    written: u64,
    pieces: u64,
    paused: bool,
    pace: Pace,
}

/// How fast it goes, told now and then.
struct Pace {
    start: Instant,
    from: u64,
    told: Instant,
}

impl Pace {
    fn new(from: u64) -> Pace {
        Pace { start: Instant::now(), from, told: Instant::now() }
    }

    fn report(&mut self, sending: bool, name: &str, done: u64, size: u64) -> Option<TransferEvent> {
        if self.told.elapsed() < REPORT_EVERY {
            return None;
        }
        self.told = Instant::now();
        let bytes_per_second = (done - self.from) as f64 / self.start.elapsed().as_secs_f64();
        Some(TransferEvent::Progress { sending, name: name.to_owned(), done, size, bytes_per_second })
    }
}

pub struct Transfers {
    /// Images go here, files into "Files" in it, like in the Python client.
    downloads: PathBuf,
    uploads: HashMap<String, Upload>,
    /// Being sent, one piece of each in turn.
    running: VecDeque<String>,
    offers: HashMap<String, Offer>,
    incoming: HashMap<String, Download>,
}

impl Transfers {
    pub fn new(downloads: PathBuf) -> Transfers {
        Transfers {
            downloads,
            uploads: HashMap::new(),
            running: VecDeque::new(),
            offers: HashMap::new(),
            incoming: HashMap::new(),
        }
    }

    pub fn offer(&mut self, prepared: Prepared) -> Result<TransferFrame> {
        let id = new_id()?;
        let Prepared { name, size, sha256, .. } = &prepared;
        let frame = match prepared.what {
            What::Image => TransferFrame::Json(
                Kind::Image,
                json!({"kind": "offer", "id": id, "name": name, "size": size, "sha256": sha256}),
            ),
            What::File => {
                let offer = json!({"id": id, "token": new_id()?, "name": name, "size": size, "sha256": sha256,
                                   "contents": prepared.contents});
                TransferFrame::Json(Kind::Control, json!({"kind": "file_offer", "offer": offer}))
            }
        };
        self.uploads.insert(id, Upload { prepared, file: None, sent: 0, pieces: 0, pace: Pace::new(0) });
        Ok(frame)
    }

    /// `code` is the beginning of the id.
    pub fn answer(&mut self, code: &str, what: What, accept: bool) -> Result<TransferFrame> {
        let ids = self.offers.iter().filter(|(_, offer)| offer.what == what).map(|(id, _)| id);
        let id = only(ids, code).ok_or(Error::Invalid("nothing with that code is offered"))?;
        let Some(offer) = self.offers.remove(&id) else {
            return Err(Error::Invalid("nothing with that code is offered"));
        };
        if accept {
            let folder = if what == What::Image { self.downloads.clone() } else { self.downloads.join("Files") };
            // Without a place to write it, the offer stays and can still be declined.
            match Download::new(&folder, &id, offer) {
                Ok(download) => drop(self.incoming.insert(id.clone(), download)),
                Err((offer, error)) => {
                    self.offers.insert(id, offer);
                    return Err(error);
                }
            }
        }
        Ok(match (what, accept) {
            (What::File, true) => control("file_relay_accept", &id),
            (What::File, false) => control("file_relay_decline", &id),
            (What::Image, _) => {
                TransferFrame::Json(Kind::Image, json!({"kind": if accept { "accept" } else { "decline" }, "id": id}))
            }
        })
    }

    /// Goes on with what was interrupted.
    pub fn resume(&mut self, code: &str) -> Result<TransferFrame> {
        let ids = self.incoming.iter().filter(|(_, download)| download.paused).map(|(id, _)| id);
        let id = only(ids, code).ok_or(Error::Invalid("no paused transfer with that code"))?;
        let Some(download) = self.incoming.get_mut(&id) else {
            return Err(Error::Invalid("no paused transfer with that code"));
        };
        download.paused = false;
        download.pace = Pace::new(download.written);
        let accept = json!({"kind": "file_relay_accept", "id": id, "offset": download.written});
        Ok(TransferFrame::Json(Kind::Control, accept))
    }

    pub fn sending(&self) -> bool {
        !self.running.is_empty()
    }

    /// The next piece of whatever is being sent.
    pub fn next_piece(&mut self) -> Outcome {
        let Some(id) = self.running.pop_front() else { return (None, None) };
        let Some(upload) = self.uploads.get_mut(&id) else { return (None, None) };
        let what = upload.prepared.what;
        match upload.next(&id) {
            Ok((event, Some(frame))) => {
                self.running.push_back(id);
                (event, Some(frame))
            }
            Ok((_, None)) if what == What::Image => {
                let name = upload.prepared.name.clone();
                self.drop_upload(&id);
                let end = TransferFrame::Json(Kind::Image, json!({"kind": "end", "id": id}));
                (Some(TransferEvent::Sent { what, name }), Some(end))
            }
            Ok((_, None)) => {
                // Kept until they say that it is complete, or ask for the rest.
                upload.file = None;
                let end = json!({"kind": "end", "id": id, "size": upload.sent});
                (None, Some(TransferFrame::Json(Kind::File, end)))
            }
            Err(error) => {
                let event = TransferEvent::Failed { what, name: upload.prepared.name.clone(), why: error.to_string() };
                self.drop_upload(&id);
                let abort = if what == What::Image { "image_abort" } else { "file_relay_abort" };
                (Some(event), Some(control(abort, &id)))
            }
        }
    }

    fn drop_upload(&mut self, id: &str) {
        self.running.retain(|running| running != id);
        self.uploads.remove(id);
    }

    /// About files, from the control channel.
    pub fn control(&mut self, frame: &Value) -> Outcome {
        let kind = frame["kind"].as_str().unwrap_or_default();
        if kind == "file_offer" {
            return self.offered(What::File, &frame["offer"]);
        }
        let Some(id) = frame["id"].as_str().filter(|id| valid_id(id)) else { return (None, None) };
        match kind {
            "file_relay_accept" => {
                let offset = frame.get("offset").map_or(Some(0), Value::as_u64);
                self.accepted(id, What::File, offset)
            }
            "file_relay_decline" => self.declined(id, What::File),
            "file_relay_complete" => {
                let name = self.uploads.get(id).filter(|upload| upload.sent == upload.prepared.size);
                let event =
                    name.map(|upload| TransferEvent::Sent { what: What::File, name: upload.prepared.name.clone() });
                if event.is_some() {
                    self.drop_upload(id);
                }
                (event, None)
            }
            "file_relay_abort" | "image_abort" => (self.aborted(id), None),
            _ => (None, None),
        }
    }

    /// `kind` is `image` or `file_relay`. `data` is there when the piece came in a binary frame.
    pub fn received(&mut self, kind: Kind, frame: &Value, data: Option<&[u8]>) -> Outcome {
        let what = if kind == Kind::Image { What::Image } else { What::File };
        if what == What::Image && frame["kind"] == "offer" {
            return self.offered(What::Image, frame);
        }
        let Some(id) = frame["id"].as_str().filter(|id| valid_id(id)) else { return (None, None) };
        match (frame["kind"].as_str().unwrap_or_default(), what) {
            ("accept", What::Image) => return self.accepted(id, What::Image, Some(0)),
            ("decline", What::Image) => return self.declined(id, What::Image),
            _ => {}
        }
        let Some(download) =
            self.incoming.get_mut(id).filter(|download| download.offer.what == what && !download.paused)
        else {
            return (None, None);
        };
        let image = what == What::Image;
        match download.take(frame, data) {
            Ok(false) => (download.report(), None),
            Ok(true) => {
                let Some(download) = self.incoming.remove(id) else { return (None, None) };
                match download.finish() {
                    Ok(path) => {
                        let done = (what == What::File).then(|| control("file_relay_complete", id));
                        (Some(TransferEvent::Received { what, path }), done)
                    }
                    Err((name, error)) => (Some(TransferEvent::Failed { what, name, why: error.to_string() }), None),
                }
            }
            // Python's client ignores this and sends the rest for nothing.
            Err(error) => (
                self.fail(id, &error.to_string()),
                Some(control(if image { "image_abort" } else { "file_relay_abort" }, id)),
            ),
        }
    }

    fn offered(&mut self, what: What, offer: &Value) -> Outcome {
        let Some(id) = offer["id"].as_str().filter(|id| valid_id(id)) else { return (None, None) };
        let known = self.offers.contains_key(id) || self.incoming.contains_key(id) || self.uploads.contains_key(id);
        if known {
            return (None, None);
        }
        let read = || {
            let name = offer["name"].as_str().filter(|name| !name.is_empty() && name.len() < 1000)?;
            let limit = if what == What::Image { MAX_IMAGE } else { MAX_FILE };
            let size = offer["size"].as_u64().filter(|size| *size <= limit)?;
            let is_hash =
                |text: &&str| text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
            let sha256 = offer["sha256"].as_str().filter(is_hash)?.to_owned();
            (what == What::File || is_image(name)).then(|| Offer { what, name: name.to_owned(), size, sha256 })
        };
        let good = if self.offers.len() < MOST_OFFERS { read() } else { None };
        let Some(good) = good else {
            return (
                None,
                Some(match what {
                    What::File => control("file_relay_decline", id),
                    What::Image => TransferFrame::Json(Kind::Image, json!({"kind": "decline", "id": id})),
                }),
            );
        };
        let contents = offer["contents"].as_array().into_iter().flatten().take(20);
        let contents = contents.filter_map(|name| Some(name.as_str()?.chars().take(LONGEST_SHOWN).collect())).collect();
        let event =
            TransferEvent::Offered { id: id.to_owned(), what, name: safe_name(&good.name), size: good.size, contents };
        self.offers.insert(id.to_owned(), good);
        (Some(event), None)
    }

    fn accepted(&mut self, id: &str, what: What, offset: Option<u64>) -> Outcome {
        let upload = self.uploads.get_mut(id).filter(|upload| upload.prepared.what == what);
        let (Some(upload), Some(offset)) = (upload, offset) else { return (None, None) };
        let begin = |upload: &mut Upload| -> Result<()> {
            if offset > upload.prepared.size {
                return Err(Error::Invalid("they asked for something behind the end"));
            }
            let mut file = File::open(&upload.prepared.path)?;
            file.seek(SeekFrom::Start(offset))?;
            upload.file = Some(file);
            (upload.sent, upload.pieces, upload.pace) = (offset, 0, Pace::new(offset));
            Ok(())
        };
        if let Err(error) = begin(upload) {
            let event = TransferEvent::Failed { what, name: upload.prepared.name.clone(), why: error.to_string() };
            self.drop_upload(id);
            return (Some(event), Some(control("file_relay_abort", id)));
        }
        let Prepared { name, size, sha256, .. } = &upload.prepared;
        let mut start = json!({"kind": "start", "id": id, "name": name, "size": size, "sha256": sha256});
        if what == What::File {
            start["offset"] = offset.into();
        }
        self.running.retain(|running| running != id);
        self.running.push_back(id.to_owned());
        (None, Some(TransferFrame::Json(if what == What::Image { Kind::Image } else { Kind::File }, start)))
    }

    fn declined(&mut self, id: &str, what: What) -> Outcome {
        let upload = self.uploads.get(id).filter(|upload| upload.prepared.what == what);
        let event = upload.map(|upload| TransferEvent::Declined { what, name: upload.prepared.name.clone() });
        if event.is_some() {
            self.drop_upload(id);
        }
        (event, None)
    }

    /// They could not send it, or not receive it.
    fn aborted(&mut self, id: &str) -> Option<TransferEvent> {
        const WHY: &str = "stopped by the other person";
        // Only what they have accepted: until then an offer is declined, not stopped.
        let upload = self.uploads.get(id).filter(|upload| upload.file.is_some() || upload.sent > 0);
        let Some(prepared) = upload.map(|upload| &upload.prepared) else { return self.fail(id, WHY) };
        let event = TransferEvent::Failed { what: prepared.what, name: prepared.name.clone(), why: WHY.into() };
        self.drop_upload(id);
        Some(event)
    }

    fn fail(&mut self, id: &str, why: &str) -> Option<TransferEvent> {
        let download = self.incoming.remove(id)?;
        let name = safe_name(&download.offer.name);
        let _ = fs::remove_file(&download.part);
        Some(TransferEvent::Failed { what: download.offer.what, name, why: why.to_owned() })
    }

    /// The connection is gone. Files can go on later, images are small enough to start again.
    pub fn disconnected(&mut self) -> Vec<TransferEvent> {
        self.running.clear();
        self.offers.clear();
        let images: Vec<String> = {
            let images = self.incoming.iter().filter(|(_, download)| download.offer.what == What::Image);
            images.map(|(id, _)| id.clone()).collect()
        };
        let mut events: Vec<TransferEvent> =
            images.iter().filter_map(|id| self.fail(id, "the connection was lost")).collect();
        for (id, download) in &mut self.incoming {
            if !std::mem::replace(&mut download.paused, true) {
                events.push(TransferEvent::Paused { id: id.clone(), name: safe_name(&download.offer.name) });
            }
        }
        events
    }
}

impl Drop for Transfers {
    /// Leaves no halves behind.
    fn drop(&mut self) {
        self.incoming.values().for_each(|download| drop(fs::remove_file(&download.part)));
    }
}

fn only<'a>(ids: impl Iterator<Item = &'a String>, code: &str) -> Option<String> {
    let code = code.to_lowercase();
    let mut matching = ids.filter(|id| !code.is_empty() && id.starts_with(&code));
    let first = matching.next()?.clone();
    matching.next().is_none().then_some(first)
}

impl Upload {
    fn next(&mut self, id: &str) -> Result<Outcome> {
        let left = self.prepared.size - self.sent;
        if left == 0 {
            return Ok((None, None));
        }
        let largest = if self.prepared.what == What::Image { IMAGE_PIECE } else { FILE_PIECE };
        let mut data = vec![0; largest.min(usize::try_from(left).unwrap_or(largest))];
        let file = self.file.as_mut().ok_or(Error::Closed)?;
        // Shorter than when it was offered: the checks of the receiver could only fail.
        file.read_exact(&mut data).map_err(|_| Error::Invalid("the file has changed since it was offered"))?;
        let offset = self.sent;
        self.sent += data.len() as u64;
        let frame = if self.prepared.what == What::Image {
            let piece = json!({"kind": "chunk", "id": id, "index": self.pieces, "data": b64(&data)});
            TransferFrame::Json(Kind::Image, piece)
        } else {
            TransferFrame::Piece { id: id.to_owned(), offset, data }
        };
        self.pieces += 1;
        Ok((self.pace.report(true, &self.prepared.name, self.sent, self.prepared.size), Some(frame)))
    }
}

impl Download {
    /// Gives the offer back when it cannot be written, so that it can be answered again.
    fn new(folder: &Path, id: &str, offer: Offer) -> std::result::Result<Download, (Offer, Error)> {
        let name = safe_name(&offer.name);
        let part = folder.join(format!(".{id}.part"));
        let file = match fs::create_dir_all(folder).and_then(|()| File::create_new(&part)) {
            Ok(file) => file,
            Err(error) => return Err((offer, error.into())),
        };
        Ok(Download {
            target: folder.join(name),
            part,
            file,
            offer,
            hash: Sha256::new(),
            written: 0,
            pieces: 0,
            paused: false,
            pace: Pace::new(0),
        })
    }

    /// True at the end.
    fn take(&mut self, frame: &Value, data: Option<&[u8]>) -> Result<bool> {
        match frame["kind"].as_str().unwrap_or_default() {
            "start" => {
                let Offer { name, size, sha256, .. } = &self.offer;
                if frame["name"] != name.as_str() || frame["size"] != *size || frame["sha256"] != sha256.as_str() {
                    return Err(Error::Invalid("the sender has changed the offer"));
                }
                if frame.get("offset").is_some_and(|offset| *offset != self.written) {
                    return Err(Error::Invalid("the sender goes on at the wrong place"));
                }
                Ok(false)
            }
            "chunk" => {
                let decoded;
                let data = match data {
                    Some(data) => data,
                    None => {
                        decoded = unb64(frame["data"].as_str().unwrap_or_default())?;
                        &decoded
                    }
                };
                let in_order = match self.offer.what {
                    What::Image => frame["index"] == self.pieces,
                    What::File => {
                        frame["offset"] == self.written && frame["sha256"] == hex::encode(Sha256::digest(data)).as_str()
                    }
                };
                let length = data.len() as u64;
                if !in_order || data.is_empty() || data.len() > FILE_PIECE || self.written + length > self.offer.size {
                    return Err(Error::Invalid("a piece is damaged or out of place"));
                }
                self.file.write_all(data)?;
                self.hash.update(data);
                self.written += length;
                self.pieces += 1;
                Ok(false)
            }
            "end" => Ok(true),
            _ => Ok(false),
        }
    }

    fn report(&mut self) -> Option<TransferEvent> {
        self.pace.report(false, &safe_name(&self.offer.name), self.written, self.offer.size)
    }

    fn finish(self) -> std::result::Result<PathBuf, (String, Error)> {
        let name = safe_name(&self.offer.name);
        let complete = self.written == self.offer.size && hex::encode(self.hash.finalize()) == self.offer.sha256;
        drop(self.file);
        let moved = if complete {
            place(&self.part, &self.target)
        } else {
            Err(Error::Invalid("the file did not arrive correctly"))
        };
        moved.map_err(|error| {
            let _ = fs::remove_file(&self.part);
            (name, error)
        })
    }
}

/// Gives the file its name. Never replaces another one.
fn place(part: &Path, target: &Path) -> Result<PathBuf> {
    let text = |part: Option<&std::ffi::OsStr>| part.map(|part| part.to_string_lossy().into_owned());
    let (stem, end) = (text(target.file_stem()).unwrap_or_default(), text(target.extension()));
    let end = end.map(|end| format!(".{end}")).unwrap_or_default();
    let names = std::iter::once(target.to_owned())
        .chain((2..10_000).map(|n| target.with_file_name(format!("{stem} ({n}){end}"))));
    for path in names {
        // Takes the name first: this fails for everything that exists, links included. Then nobody else can get it.
        match File::create_new(&path) {
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            taken => drop(taken?),
        }
        if let Err(error) = fs::rename(part, &path) {
            let _ = fs::remove_file(&path);
            return Err(error.into());
        }
        return Ok(path);
    }
    Err(Error::Invalid("there are too many files with that name"))
}

/// A plain file name from what somebody else wrote: no folders, nothing invisible, nothing Windows stumbles over.
fn safe_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let allowed = |c: &char| {
        !c.is_control()
            && !matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    let mut name: String = last.chars().filter(allowed).collect();
    let end = extension(&name);
    while name.len() > LONGEST_NAME {
        name.pop();
    }
    if !end.is_empty() && end.len() < 20 && extension(&name) != end {
        name = format!("{name}.{end}");
    }
    // Hidden files and "..", and Windows drops dots and spaces at the end.
    let name = name.trim_start_matches(['.', ' ']).trim_end_matches(['.', ' ']);
    let stem = name.split('.').next().unwrap_or_default().trim().to_uppercase();
    let numbered =
        |word: &str| stem.strip_prefix(word).is_some_and(|rest| rest.len() == 1 && rest.as_bytes()[0].is_ascii_digit());
    let reserved = ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str()) || numbered("COM") || numbered("LPT");
    match name {
        "" => "file".into(),
        _ if reserved => format!("_{name}"),
        _ => name.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Side {
        transfers: Transfers,
        folder: tempfile::TempDir,
    }

    fn side() -> Side {
        let folder = tempfile::tempdir().unwrap();
        Side { transfers: Transfers::new(folder.path().join("got")), folder }
    }

    fn give(to: &mut Transfers, frame: &TransferFrame) -> Outcome {
        match frame {
            TransferFrame::Json(Kind::Control, value) => to.control(value),
            TransferFrame::Json(kind, value) => to.received(*kind, value, None),
            TransferFrame::Piece { id, offset, data } => {
                let hash = hex::encode(Sha256::digest(data));
                to.received(
                    Kind::File,
                    &json!({"kind": "chunk", "id": id, "offset": offset, "sha256": hash}),
                    Some(data),
                )
            }
        }
    }

    fn offer(from: &mut Side, to: &mut Side, name: &str, data: &[u8]) -> String {
        let path = from.folder.path().join(name);
        fs::write(&path, data).unwrap();
        let prepared = Prepared::new(&path, from.folder.path()).unwrap();
        let frame = from.transfers.offer(prepared).unwrap();
        let (Some(TransferEvent::Offered { id, .. }), None) = give(&mut to.transfers, &frame) else { panic!() };
        id
    }

    /// Sends until nothing is left or `pieces` are over. Returns the last event of the receiver.
    fn send(from: &mut Side, to: &mut Side, pieces: usize) -> Option<TransferEvent> {
        for _ in 0..pieces {
            let (_, Some(frame)) = from.transfers.next_piece() else { return None };
            let (event, reply) = give(&mut to.transfers, &frame);
            if let Some(reply) = reply {
                assert!(matches!(give(&mut from.transfers, &reply).0, Some(TransferEvent::Sent { .. })));
            }
            if matches!(event, Some(TransferEvent::Received { .. } | TransferEvent::Failed { .. })) {
                return event;
            }
        }
        None
    }

    fn data(size: usize) -> Vec<u8> {
        (0..size).map(|n| (n * 31 % 251) as u8).collect()
    }

    fn leftovers(side: &Side) -> usize {
        let folder = side.folder.path().join("got/Files");
        let is_part =
            |entry: std::io::Result<fs::DirEntry>| entry.unwrap().file_name().to_string_lossy().ends_with(".part");
        fs::read_dir(folder).map_or(0, |entries| entries.filter_map(|entry| is_part(entry).then_some(())).count())
    }

    #[test]
    fn files_and_images_arrive_and_replace_nothing() {
        let (mut a, mut b) = (side(), side());
        for (name, what, size) in
            [("notes.txt", What::File, 300_000), ("cat.PNG", What::Image, 100_000), ("empty.bin", What::File, 0)]
        {
            for number in [1, 2] {
                let id = offer(&mut a, &mut b, name, &data(size));
                let accept = b.transfers.answer(&id[..6], what, true).unwrap();
                let start = give(&mut a.transfers, &accept).1.unwrap();
                give(&mut b.transfers, &start);
                let Some(TransferEvent::Received { path, .. }) = send(&mut a, &mut b, 100) else { panic!("{name}") };
                assert_eq!(fs::read(&path).unwrap(), data(size));
                assert_eq!(path.to_string_lossy().contains(" (2)"), number == 2, "{path:?}");
            }
        }
        assert!(a.transfers.uploads.is_empty() && b.transfers.incoming.is_empty() && leftovers(&b) == 0);
    }

    #[test]
    fn an_interrupted_file_goes_on_where_it_stopped() {
        let (mut a, mut b) = (side(), side());
        let id = offer(&mut a, &mut b, "film.mkv", &data(1_000_000));
        let accept = b.transfers.answer(&id, What::File, true).unwrap();
        let start = give(&mut a.transfers, &accept).1.unwrap();
        give(&mut b.transfers, &start);
        assert_eq!(send(&mut a, &mut b, 3), None);
        // A fourth piece is on its way when the connection breaks.
        a.transfers.next_piece();
        a.transfers.disconnected();
        assert!(matches!(&b.transfers.disconnected()[..], [TransferEvent::Paused { .. }]));
        assert!(!a.transfers.sending());
        let accept = b.transfers.resume(&id[..6]).unwrap();
        let start = give(&mut a.transfers, &accept).1.unwrap();
        let TransferFrame::Json(_, value) = &start else { panic!() };
        assert_eq!(value["offset"], 3 * FILE_PIECE);
        give(&mut b.transfers, &start);
        let Some(TransferEvent::Received { path, .. }) = send(&mut a, &mut b, 100) else { panic!() };
        assert_eq!(fs::read(path).unwrap(), data(1_000_000));
    }

    #[test]
    fn damaged_changed_or_unwanted_things_are_refused_and_leave_nothing() {
        let hash = "a".repeat(64);
        let id = "b".repeat(32);
        let start = json!({"kind": "start", "id": id, "name": "x.bin", "size": 5, "sha256": hash, "offset": 0});
        let good = hex::encode(Sha256::digest(b"abc"));
        let attacks = [
            vec![json!({"kind": "start", "id": id, "name": "y.bin", "size": 5, "sha256": hash, "offset": 0})],
            vec![start.clone(), json!({"kind": "chunk", "id": id, "offset": 1, "sha256": good, "data": "YWJj"})],
            vec![start.clone(), json!({"kind": "chunk", "id": id, "offset": 0, "sha256": hash, "data": "YWJj"})],
            vec![start.clone(), json!({"kind": "chunk", "id": id, "offset": 0, "sha256": good, "data": "%%"})],
            vec![start.clone(), json!({"kind": "end", "id": id, "size": 0})],
        ];
        for frames in attacks {
            let mut b = side();
            let offer = json!({"kind": "file_offer", "offer": {"id": id, "name": "x.bin", "size": 5, "sha256": hash}});
            assert!(b.transfers.received(Kind::File, &start, None).0.is_none(), "nothing before an offer");
            assert!(b.transfers.control(&offer).0.is_some());
            assert!(b.transfers.received(Kind::File, &start, None).0.is_none(), "nothing before it is accepted");
            b.transfers.answer(&id, What::File, true).unwrap();
            let last = frames.iter().map(|frame| b.transfers.received(Kind::File, frame, None).0).last().unwrap();
            assert!(matches!(last, Some(TransferEvent::Failed { .. })), "{frames:?}: {last:?}");
            assert_eq!(leftovers(&b), 0);
        }
        let mut b = side();
        for (field, value) in
            [("size", json!(MAX_FILE + 1)), ("size", json!(-1)), ("sha256", json!("x")), ("name", json!(""))]
        {
            let mut offer = json!({"id": id, "name": "x.bin", "size": 5, "sha256": hash});
            offer[field] = value;
            assert!(
                matches!(b.transfers.control(&json!({"kind": "file_offer", "offer": offer})), (None, Some(_))),
                "{field}"
            );
        }
    }

    #[test]
    fn names_from_others_stay_in_the_folder() {
        for (from, to) in [
            ("../../.bashrc", "bashrc"),
            ("C:\\Windows\\x.dll", "x.dll"),
            ("..", "file"),
            ("/etc/", "file"),
            ("con.txt", "_con.txt"),
            ("a\u{202e}gnp.exe", "agnp.exe"),
            ("x\n\x1b[2J.txt", "x[2J.txt"),
            ("übung 1.pdf", "übung 1.pdf"),
        ] {
            assert_eq!(safe_name(from), to, "{from:?}");
        }
        let long = safe_name(&format!("{}.tar.gz", "ä".repeat(500)));
        assert!(long.len() < 220 && long.ends_with(".gz"), "{long}");
    }

    #[test]
    fn files_that_arrive_at_the_same_moment_do_not_replace_each_other() {
        let folder = tempfile::tempdir().unwrap();
        let target = folder.path().join("same.txt");
        // Nothing may be written through a link, not even one that leads nowhere yet.
        #[cfg(unix)]
        std::os::unix::fs::symlink(folder.path().join("elsewhere"), &target).unwrap();
        let place = |number: usize| {
            let part = folder.path().join(format!(".{number}.part"));
            fs::write(&part, number.to_string()).unwrap();
            place(&part, &target).unwrap()
        };
        let mut found: Vec<String> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..40).map(|number| scope.spawn(move || place(number))).collect();
            threads.into_iter().map(|thread| fs::read_to_string(thread.join().unwrap()).unwrap()).collect()
        });
        found.sort_by_key(|text| text.parse::<usize>().unwrap());
        assert_eq!(found, (0..40).map(|number| number.to_string()).collect::<Vec<_>>());
        assert!(!folder.path().join("elsewhere").exists());
    }

    #[test]
    fn an_offer_that_cannot_be_written_can_still_be_declined() {
        let (mut a, mut b) = (side(), side());
        let id = offer(&mut a, &mut b, "x.txt", b"x");
        fs::write(b.folder.path().join("got"), "a file where the folder should be").unwrap();
        assert!(b.transfers.answer(&id, What::File, true).is_err());
        assert!(b.transfers.answer(&id, What::File, false).is_ok());
    }

    #[test]
    fn a_folder_is_packed_without_following_links() {
        let mut a = side();
        let folder = a.folder.path().join("photos");
        fs::create_dir_all(folder.join("deep")).unwrap();
        fs::write(folder.join("deep/one.txt"), "1").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc/passwd", folder.join("link")).unwrap();
        let scratch = a.folder.path().join("scratch");
        let prepared = Prepared::new(&folder, &scratch).unwrap();
        assert_eq!(prepared.contents, ["photos/deep/one.txt"]);
        assert!(prepared.name().starts_with("photos-") && prepared.name().ends_with(".zip"));
        a.transfers.offer(prepared).unwrap();
        assert_eq!(fs::read_dir(&scratch).unwrap().count(), 1);
        drop(a.transfers);
        assert_eq!(fs::read_dir(&scratch).unwrap().count(), 0, "the packed copy is deleted");
    }

    #[test]
    fn a_file_that_shrinks_meanwhile_is_given_up() {
        let (mut a, mut b) = (side(), side());
        let id = offer(&mut a, &mut b, "log.txt", &data(200_000));
        fs::write(a.folder.path().join("log.txt"), "short").unwrap();
        let accept = b.transfers.answer(&id, What::File, true).unwrap();
        let start = give(&mut a.transfers, &accept).1.unwrap();
        give(&mut b.transfers, &start);
        let (Some(TransferEvent::Failed { .. }), Some(abort)) = a.transfers.next_piece() else { panic!() };
        assert!(matches!(give(&mut b.transfers, &abort).0, Some(TransferEvent::Failed { .. })));
        assert_eq!(leftovers(&b), 0);
    }

    #[test]
    fn a_sender_stops_when_the_receiver_cannot_go_on() {
        let (mut a, mut b) = (side(), side());
        let id = offer(&mut a, &mut b, "film.mkv", &data(1_000_000));
        assert_eq!(a.transfers.control(&json!({"kind": "file_relay_abort", "id": id})).0, None, "not accepted yet");
        let accept = b.transfers.answer(&id, What::File, true).unwrap();
        give(&mut a.transfers, &accept);
        a.transfers.next_piece(); // Lost: the next one is out of place.
        let (_, Some(second)) = a.transfers.next_piece() else { panic!() };
        let (Some(TransferEvent::Failed { .. }), Some(abort)) = give(&mut b.transfers, &second) else { panic!() };
        assert!(matches!(give(&mut a.transfers, &abort).0, Some(TransferEvent::Failed { .. })));
        assert!(!a.transfers.sending() && a.transfers.uploads.is_empty());
    }

    #[test]
    fn a_packed_folder_that_is_never_offered_is_deleted() {
        let a = side();
        let (folder, scratch) = (a.folder.path().join("photos"), a.folder.path().join("scratch"));
        fs::create_dir_all(&folder).unwrap();
        let prepared = Prepared::new(&folder, &scratch).unwrap();
        assert_eq!(fs::read_dir(&scratch).unwrap().count(), 1);
        drop(prepared);
        assert_eq!(fs::read_dir(&scratch).unwrap().count(), 0);
        assert!(folder.is_dir());
    }
}
