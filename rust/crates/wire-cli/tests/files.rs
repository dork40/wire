//! Files, images and folders between the real programs.
//! Run with `cargo test -- --include-ignored` and WIRE_TEST_PYTHON set (see scripts/vectors.py).
mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use common::*;
use tempfile::TempDir;

struct Pair {
    a: Client,
    b: Client,
    home_a: TempDir,
    home_b: TempDir,
    _server: Server,
}

/// Both in one room.
fn pair(first: Program, second: Program) -> Pair {
    let server = Server::start();
    let (home_a, home_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = Client::start(first, "atest1", home_a.path(), &server);
    let mut b = Client::start(second, "btest2", home_b.path(), &server);
    a.sign_up();
    b.sign_up();
    open_room(&mut a, &mut b);
    Pair { a, b, home_a, home_b, _server: server }
}

fn sum(path: &Path) -> String {
    let output = Command::new("sha256sum").arg(path).output().unwrap();
    assert!(output.status.success(), "{path:?}");
    String::from_utf8(output.stdout).unwrap().trim_start_matches('\\').split_whitespace().next().unwrap().to_owned()
}

fn downloads(home: &Path) -> PathBuf {
    home.join("Downloads/Wire")
}

/// Everything in the folders, with parts of files.
fn all_files(home: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut folders = vec![downloads(home)];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).into_iter().flatten().map(Result::unwrap) {
            if entry.path().is_dir() {
                folders.push(entry.path());
            } else {
                found.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    found.sort();
    found
}

fn code(client: &mut Client, kind: &str) -> String {
    client.wait(&format!("/{kind} accept "));
    client.next_word()
}

fn small_things(from: &mut Client, to: &mut Client, from_home: &Path, to_home: &Path) {
    let folder = from_home.join("things");
    fs::create_dir_all(folder.join("photos/deep")).unwrap();
    let data: Vec<u8> = (0..700_001u32).map(|n| (n * 7 % 253) as u8).collect();
    let files = downloads(to_home).join("Files");

    // A file: nothing is written before the other person has agreed.
    let file = folder.join("report 1.bin");
    fs::write(&file, &data).unwrap();
    from.send(&format!("/send {}", file.display()));
    let first = code(to, "file");
    assert_eq!(all_files(to_home), [""; 0], "written before it was accepted");
    to.send(&format!("/file accept {first}"));
    to.wait("file received and verified");
    from.wait("file sent and verified: report 1.bin");
    assert!(fs::read(files.join("report 1.bin")).unwrap() == data);

    // The same name again replaces nothing.
    fs::write(&file, "other").unwrap();
    from.send(&format!("/send \"{}\"", file.display()));
    let again = code(to, "file");
    to.send(&format!("/file accept {again}"));
    to.wait("file received and verified");
    assert!(fs::read(files.join("report 1.bin")).unwrap() == data);
    assert_eq!(fs::read_to_string(files.join("report 1 (2).bin")).unwrap(), "other");

    // Declined.
    from.send(&format!("/send {}", file.display()));
    let unwanted = code(to, "file");
    to.send(&format!("/file decline {unwanted}"));
    from.wait("file offer declined");
    assert_eq!(all_files(to_home).len(), 2);

    // Names that mean something to other systems or to a careless receiver.
    for name in ["..\\..\\up.txt", "con.txt", "a:b?.txt", ".hidden"] {
        let file = folder.join(name);
        fs::write(&file, name).unwrap();
        from.send(&format!("/send {}", file.display()));
        let odd = code(to, "file");
        to.send(&format!("/file accept {odd}"));
        to.wait("file received and verified");
    }
    assert_eq!(all_files(to_home).len(), 6, "all in the folder for them");

    // An image. Python would make a WebP of a large one without --original.
    let image = folder.join("cat.png");
    fs::write(&image, PNG).unwrap();
    from.send(&format!("/send --original {}", image.display()));
    let picture = code(to, "image");
    to.send(&format!("/image accept {picture}"));
    to.wait("image received: ");
    from.wait("sent image: cat.png");
    assert_eq!(fs::read(downloads(to_home).join("cat.png")).unwrap(), PNG);
    from.send(&format!("/send --original {}", image.display()));
    let picture = code(to, "image");
    to.send(&format!("/image decline {picture}"));
    from.wait("image offer declined");

    // A folder, with a link that must not be followed.
    fs::write(folder.join("photos/deep/one.txt"), "1").unwrap();
    std::os::unix::fs::symlink("/etc/passwd", folder.join("photos/link")).unwrap();
    from.send(&format!("/send {}", folder.join("photos").display()));
    to.wait("photos/deep/one.txt"); // the list of what is inside
    let packed = code(to, "file");
    to.send(&format!("/file accept {packed}"));
    to.wait("file received and verified: ");
    let archive = PathBuf::from(to.rest_of_line());
    let list = Command::new("python3").args(["-m", "zipfile", "-l"]).arg(&archive).output().unwrap();
    let list = String::from_utf8(list.stdout).unwrap();
    assert!(list.contains("photos/deep/one.txt") && !list.contains("link"), "{list}");
    from.wait("file sent and verified: photos-");
    assert_eq!(fs::read_dir(from_home.join("data/wire/transfer-temp")).unwrap().count(), 0, "the packed copy is gone");
    chat(from, to);
}

/// A valid picture of 1x1.
const PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, 0x49, 0x48, 0x44, 0x52, 0, 0, 0, 1, 0, 0, 0, 1, 8,
    6, 0, 0, 0, 0x1f, 0x15, 0xc4, 0x89, 0, 0, 0, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0, 1, 0, 0, 5, 0, 1,
    0x0d, 0x0a, 0x2d, 0xb4, 0, 0, 0, 0, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

fn both_ways(first: Program, second: Program) {
    let Pair { mut a, mut b, home_a, home_b, _server } = pair(first, second);
    small_things(&mut a, &mut b, home_a.path(), home_b.path());
    small_things(&mut b, &mut a, home_b.path(), home_a.path());
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn rust_and_rust() {
    both_ways(Program::Rust, Program::Rust);
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn rust_and_python() {
    both_ways(Program::Rust, Program::Python);
}

/// `megabytes` of a file with holes and some data, interrupted once, with chat in between.
fn large(first: Program, second: Program, megabytes: u64) {
    let Pair { mut a, mut b, home_a, home_b, _server } = pair(first, second);
    let film = home_a.path().join("film.bin");
    let file = fs::File::create(&film).unwrap();
    file.set_len(megabytes << 20).unwrap();
    for part in 0..megabytes / 10 {
        use std::os::unix::fs::FileExt;
        file.write_all_at(format!("piece {part}").as_bytes(), part * 10_000_019).unwrap();
    }
    a.send(&format!("/send {}", film.display()));
    let first_code = code(&mut b, "file");
    b.send(&format!("/file accept {first_code}"));
    let mut before = 0.0;
    while before < 1.0 {
        b.wait("downloading film.bin: ");
        before = b.next_word().trim_end_matches('%').parse().unwrap();
    }
    a.send("a message in between");
    b.wait("atest1 > a message in between");
    a.send("/exit");
    b.wait("file transfer paused");
    b.wait("/file resume ");
    let paused = b.next_word();
    // Python closes its room only when it hears about it.
    a.skip();
    b.skip();
    open_room(&mut a, &mut b);
    let start = Instant::now();
    b.send(&format!("/file resume {paused}"));
    b.wait("downloading film.bin: ");
    let percent: f64 = b.next_word().trim_end_matches('%').parse().unwrap();
    assert!(percent >= before, "it began again: {percent}");
    b.wait_long("file received and verified", 600);
    a.wait("file sent and verified");
    eprintln!("{megabytes} MB, from {percent}% in {:.1} s", start.elapsed().as_secs_f64());
    assert_eq!(sum(&film), sum(&downloads(home_b.path()).join("Files/film.bin")));
    assert_eq!(all_files(home_b.path()), ["film.bin"]);
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn a_large_file_goes_on_after_an_interruption_rust_to_rust() {
    large(Program::Rust, Program::Rust, 1024);
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn a_large_file_goes_on_after_an_interruption_rust_to_python() {
    large(Program::Rust, Program::Python, 1024);
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn a_large_file_goes_on_after_an_interruption_python_to_rust() {
    large(Program::Python, Program::Rust, 1024);
}
