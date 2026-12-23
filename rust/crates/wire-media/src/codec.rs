//! Cisco's own build of OpenH264: fetched from Cisco when the CPU has to do the video work for the first time, checked,
//! kept, and loaded from there. It is not part of wire, because Cisco's licence for the H.264 patents only covers
//! the file people download from Cisco themselves (DECISIONS.md, section 9). The user can switch it off.
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError, RwLock};
use std::time::Duration;

use openh264::OpenH264API;

use crate::video::Result;

/// Cisco asks for this text at the place where the codec can be switched.
pub const NOTICE: &str = "OpenH264 Video Codec provided by Cisco Systems, Inc.";
/// The licence of the file, unchanged. Cisco asks for it to be shown with other licences.
pub const LICENCE: &str = include_str!("openh264_binary_license.txt");

/// Of the VP8 decoder, which is part of the program. It has to come with it.
pub const VP8_LICENCE: &str = include_str!("vp8_licence.txt");

/// The file is checked against the known sums, so nobody on the way can change it. That is why plain HTTP is enough.
const FROM: &str = "http://ciscobinary.openh264.org";
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const FILE: Option<&str> = Some("libopenh264-2.7.0-linux64.8.so");
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const FILE: Option<&str> = Some("libopenh264-2.7.0-linux-arm64.8.so");
#[cfg(all(windows, target_arch = "x86_64"))]
const FILE: Option<&str> = Some("openh264-2.7.0-win64.dll");
#[cfg(not(any(
    all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")),
    all(windows, target_arch = "x86_64")
)))]
const FILE: Option<&str> = None;

const LIMIT: Duration = Duration::from_secs(20);
/// Unpacked. The real one has about 1.5 MB.
const LARGEST: u64 = 16 << 20;

#[derive(Clone, Debug)]
struct Place {
    folder: PathBuf,
    allowed: bool,
}

static PLACE: RwLock<Option<Place>> = RwLock::new(None);
static FETCHING: Mutex<()> = Mutex::new(());

/// Where to keep the file, and whether the user wants it at all. WIRE_OPENH264 names another folder, for tests.
pub fn configure(folder: PathBuf, allowed: bool) {
    *PLACE.write().unwrap_or_else(PoisonError::into_inner) = Some(Place { folder, allowed });
}

fn place() -> Place {
    let set = PLACE.read().unwrap_or_else(PoisonError::into_inner).clone();
    let mut place = set.unwrap_or(Place { folder: std::env::temp_dir().join("wire-openh264"), allowed: true });
    if let Some(folder) = std::env::var_os("WIRE_OPENH264") {
        place.folder = folder.into();
    }
    place
}

/// Whether the file is here already.
pub fn present() -> bool {
    FILE.is_some_and(|file| place().folder.join(file).exists())
}

/// Loads the codec. Fetches it first when it is not here yet, which takes a moment.
pub fn api() -> Result<OpenH264API> {
    let Place { folder, allowed } = place();
    if !allowed {
        return Err(
            "video without a video engine needs Cisco's OpenH264, which is switched off; /codec on allows it".into()
        );
    }
    let file = FILE.ok_or("there is no OpenH264 from Cisco for this kind of computer")?;
    load(&folder, file, FROM)
}

fn load(folder: &Path, file: &str, from: &str) -> Result<OpenH264API> {
    let path = folder.join(file);
    // One at a time, or two shares would both fetch it.
    let _one = FETCHING.lock().unwrap_or_else(PoisonError::into_inner);
    if let Ok(api) = OpenH264API::from_blob_path(&path) {
        return Ok(api);
    }
    fetch(&path, &format!("{from}/{file}.bz2")).map_err(|problem| {
        format!("Cisco's OpenH264, needed for video without a video engine, could not be fetched: {problem}")
    })?;
    OpenH264API::from_blob_path(&path).map_err(|problem| {
        let _ = std::fs::remove_file(&path);
        format!("the OpenH264 file that arrived is not Cisco's or does not load, so it is not used: {problem}")
    })
}

fn fetch(path: &Path, from: &str) -> std::result::Result<(), Box<dyn std::error::Error>> {
    crate::note(&format!("fetching {from}"));
    let agent = ureq::Agent::new_with_config(ureq::Agent::config_builder().timeout_global(Some(LIMIT)).build());
    let answer = agent.get(from).call()?;
    let mut data = Vec::new();
    bzip2::read::BzDecoder::new(answer.into_body().into_reader().take(LARGEST)).take(LARGEST).read_to_end(&mut data)?;
    std::fs::create_dir_all(path.parent().ok_or("no folder")?)?;
    // Under another name first, so that half a file never has the right one.
    let part = path.with_extension(format!("part{}", std::process::id()));
    let done = std::fs::write(&part, data).and_then(|()| std::fs::rename(&part, path));
    if done.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    // Another wire may have been faster. Windows does not let go of a file in use, and it is checked before it is used anyway.
    if path.exists() { Ok(()) } else { Ok(done?) }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::net::TcpListener;

    use super::*;

    /// Answers one request with this body.
    fn serve(body: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut connection, _) = listener.accept().unwrap();
            let _ = connection.read(&mut [0; 2000]);
            let _ =
                write!(connection, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = connection.write_all(&body);
        });
        format!("http://{address}")
    }

    fn packed(data: &[u8]) -> Vec<u8> {
        let mut packer = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
        packer.write_all(data).unwrap();
        packer.finish().unwrap()
    }

    #[test]
    fn a_file_that_is_not_the_known_one_is_never_loaded_or_kept() {
        let folder = tempfile::tempdir().unwrap();
        let problem = load(folder.path(), "codec.so", &serve(packed(b"\x7fELF something else"))).err().unwrap();
        assert!(problem.contains("not Cisco's"), "{problem}");
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 0, "nothing stays behind");
    }

    #[test]
    fn without_a_connection_the_message_says_what_is_missing() {
        let folder = tempfile::tempdir().unwrap();
        let problem = load(folder.path(), "codec.so", "http://127.0.0.1:1").err().unwrap();
        assert!(problem.contains("OpenH264") && problem.contains("could not be fetched"), "{problem}");
    }

    #[test]
    fn a_damaged_file_is_fetched_again() {
        // The real file, so this needs the internet once.
        if api().is_err() {
            eprintln!("skipped: no connection");
            return;
        }
        let folder = tempfile::tempdir().unwrap();
        let file = FILE.unwrap();
        std::fs::write(folder.path().join(file), "half").unwrap();
        let real = std::fs::read(place().folder.join(file)).unwrap();
        assert!(load(folder.path(), file, &serve(packed(&real))).is_ok());
        assert_eq!(std::fs::read(folder.path().join(file)).unwrap(), real);
    }

    /// Two programs that need the codec for the first time at the same moment: Windows lets nobody replace a file that is used.
    #[cfg(windows)]
    #[test]
    fn whoever_comes_second_takes_the_file_of_the_first() {
        if api().is_err() {
            eprintln!("skipped: no connection");
            return;
        }
        let path = place().folder.join(FILE.unwrap());
        let real = std::fs::read(&path).unwrap();
        fetch(&path, &serve(packed(&real))).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), real);
        let left = std::fs::read_dir(place().folder).unwrap().flatten();
        assert!(left.map(|entry| entry.file_name()).all(|name| !name.to_string_lossy().contains(".part")));
    }

    #[test]
    fn the_licence_and_the_notice_are_the_ones_cisco_asks_for() {
        assert!(LICENCE.contains(NOTICE) && LICENCE.contains("AVC/H.264 Patent Portfolio License Conditions"));
    }
}
