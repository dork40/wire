//! `/share` between the real programs, with made-up pictures and without windows.
//! Run with `cargo test -- --include-ignored` and WIRE_TEST_PYTHON set (see scripts/vectors.py).
#![cfg_attr(windows, allow(dead_code, unused_imports))] // the tests with Python need Unix
mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::*;

fn code(client: &mut Client) -> String {
    client.wait("Type /share accept ");
    client.next_word()
}

/// Waits until the report says that a share has shown pictures at a good pace.
fn moving(client: &mut Client, line: &str) {
    for _ in 0..40 {
        std::thread::sleep(Duration::from_millis(500));
        client.skip();
        client.send("/share stats");
        client.wait(line);
        let words = client.rest_of_line();
        let fps = words.split(" pictures").next().and_then(|start| start.rsplit(' ').next()?.parse::<f64>().ok());
        if fps.is_some_and(|fps| fps > 10.0) {
            return;
        }
    }
    panic!("{}: no pictures\n{}", client.name, client.output());
}

fn share(from: &mut Client, to: &mut Client, options: &str) {
    from.send(&format!("/share {options}"));
    to.wait(&format!("{} wants to share their screen", from.name));
    let code = code(to);
    to.send(&format!("/share accept {code}"));
}

fn rooms(programs: [Program; 2], work: impl FnOnce(&mut Client, &mut Client, &Path)) {
    let server = Server::start();
    let (home_a, home_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = Client::start(programs[0], "ashare1", home_a.path(), &server);
    let mut b = Client::start(programs[1], "bshare2", home_b.path(), &server);
    a.sign_up();
    b.sign_up();
    open_room(&mut a, &mut b);
    work(&mut a, &mut b, home_a.path());
}

#[cfg(unix)]
#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn both_share_at_once_and_stopping_one_leaves_the_other() {
    rooms([Program::Rust, Program::Rust], |a, b, _| {
        share(a, b, "--window two --res 720p --fps 30");
        share(b, a, "--res 720p --fps 30");
        for person in [&mut *a, &mut *b] {
            moving(person, "watching ");
        }
        a.skip();
        b.skip();
        a.send("/share stop");
        a.wait("screen share stopped");
        b.wait("screen share ended by the other person");
        moving(a, "watching bshare2");
        moving(b, "sharing with ashare1");
        // The one who watches leaves: that ends the share of the other.
        a.send("/share leave");
        a.wait("no longer watching bshare2");
        b.wait("screen share ended by the other person");
        b.send("/share stats");
        b.wait("no active screen share");
        // And it can start again.
        share(a, b, "--fps 30 --res 720p");
        moving(b, "watching ashare1");
        a.send("/exit");
        a.wait("screen share stopped");
        b.wait("ashare1 disconnected");
        b.skip();
        b.send("/share stats");
        b.wait("no active screen share");
    });
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn a_share_can_be_declined_and_cancelled() {
    rooms([Program::Rust, Program::Rust], |a, b, _| {
        a.send("/share");
        let first = code(b);
        b.send(&format!("/share decline {first}"));
        a.wait("screen share declined by the other person");
        a.send("/share");
        let second = code(b);
        a.send("/share");
        a.wait("you are already sharing");
        a.send("/share stop");
        b.wait("screen share ended by the other person");
        b.send(&format!("/share accept {second}"));
        b.wait("no pending screen share with that code");
    });
}

/// Like a phone without an H.264 encoder and VP8. Nobody waits for pictures that cannot come.
#[cfg(unix)]
#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn a_share_nobody_here_can_show_is_refused_and_both_sides_know() {
    rooms([Program::Rust, Program::Rust], |a, b, home| {
        std::fs::write(home.join("camera-only-vp9"), "").unwrap();
        share(a, b, "");
        b.wait("this screen cannot be shown here: the other program sends VP9, and wire can show H.264 and VP8");
        a.wait("screen share declined by the other person");
        b.send("/share stats");
        b.wait("no active screen share");
    });
}

/// The line Windows draws. Elsewhere there is none, and wire says so instead of pretending.
#[cfg(unix)]
#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn the_outline_can_be_asked_for_and_the_status_never_hides_a_share() {
    rooms([Program::Rust, Program::Rust], |a, b, home| {
        a.send("/share status");
        a.wait("no active screen share");
        a.wait("outline around what you share");
        share(a, b, "--fps 30 --res 720p");
        moving(b, "watching ashare1");
        a.send("/share outline off");
        if cfg!(target_os = "linux") {
            a.wait("there is no outline to switch");
            assert!(!home.join("data/wire/wire-rs.json").exists());
        }
        a.skip();
        a.send("/share status");
        a.wait("sharing with bshare2");
        a.wait("outline around what you share");
        moving(b, "watching ashare1");
    });
}

/// Python asks for a share, sees ours, and its own /share stop is understood.
#[cfg(unix)]
#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn python_understands_our_signals() {
    rooms([Program::Rust, Program::Python], |a, b, _| {
        a.send("/share --res 720p --fps 30");
        let first = code(b);
        b.send(&format!("/share decline {first}"));
        a.wait("screen share declined by the other person");
        a.send("/share --res 720p --fps 30");
        code(b);
        a.send("/share stop");
        b.wait("screen share ended by the other person");
    });
}

/// True while any program has the made-up camera open, as `fuser` would say of a real one.
#[cfg(unix)]
fn camera_on(home: &Path, number: u32) -> bool {
    let device = home.join(format!("camera{number}"));
    let programs = std::fs::read_dir("/proc").unwrap().flatten();
    let mut files =
        programs.filter_map(|program| std::fs::read_dir(program.path().join("fd")).ok()).flatten().flatten();
    files.any(|file| std::fs::read_link(file.path()).is_ok_and(|target| target == device))
}

#[cfg(unix)]
fn camera_goes_off(home: &Path, limit: Duration) {
    let start = Instant::now();
    while camera_on(home, 1) {
        assert!(start.elapsed() < limit, "the camera is still on");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(unix)]
fn offer_camera(from: &mut Client, to: &mut Client) -> String {
    from.send("/camera on");
    to.wait(&format!("{} wants to show you their camera", from.name));
    to.wait("Type /camera accept ");
    to.next_word()
}

#[cfg(unix)]
fn start_camera(from: &mut Client, to: &mut Client) {
    let code = offer_camera(from, to);
    to.send(&format!("/camera accept {code}"));
    from.wait("sees your camera");
}

#[cfg(unix)]
#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn the_camera_is_on_only_between_accepting_and_switching_it_off() {
    rooms([Program::Rust, Program::Rust], |a, b, home| {
        assert!(!camera_on(home, 1), "off by default");
        let code = offer_camera(a, b);
        std::thread::sleep(Duration::from_millis(500));
        assert!(!camera_on(home, 1), "on before the other person has accepted");
        b.send(&format!("/camera decline {code}"));
        a.wait("camera declined by the other person");
        start_camera(a, b);
        assert!(camera_on(home, 1));
        moving(b, "watching ashare1's camera");
        a.send("/camera off");
        a.wait("camera off");
        assert!(!camera_on(home, 1), "still on after /camera off");
        b.wait("camera ended by the other person");
        // The other camera, and the viewer ends it.
        a.send("/camera pick 2");
        a.wait("Test camera 2");
        start_camera(a, b);
        assert!(camera_on(home, 2) && !camera_on(home, 1));
        b.send("/camera leave");
        a.wait("camera ended by the other person");
        assert!(!camera_on(home, 2));
        a.send("/camera on 3");
        a.wait("no camera with that number");
    });
}

#[cfg(unix)]
#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn camera_and_screen_run_next_to_each_other() {
    rooms([Program::Rust, Program::Rust], |a, b, home| {
        start_camera(a, b);
        share(a, b, "--res 720p --fps 30");
        moving(b, "watching ashare1:");
        moving(b, "watching ashare1's camera:");
        a.send("/share stop");
        a.wait("screen share stopped");
        b.wait("screen share ended by the other person");
        moving(b, "watching ashare1's camera:");
        share(a, b, "--res 720p --fps 30");
        moving(b, "watching ashare1:");
        a.send("/camera off");
        a.wait("camera off");
        assert!(!camera_on(home, 1));
        b.wait("camera ended by the other person");
        moving(b, "watching ashare1:");
    });
}

#[cfg(unix)]
#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn the_camera_goes_off_when_the_room_closes_the_program_ends_or_anyone_crashes() {
    rooms([Program::Rust, Program::Rust], |a, b, home| {
        start_camera(a, b);
        a.send("/exit");
        a.wait("camera off");
        assert!(!camera_on(home, 1));
        b.wait("ashare1 disconnected");
        open_room(a, b);
        start_camera(a, b);
        assert!(camera_on(home, 1));
        b.crash();
        camera_goes_off(home, Duration::from_secs(12));
    });
    rooms([Program::Rust, Program::Rust], |a, b, home| {
        start_camera(a, b);
        a.crash();
        camera_goes_off(home, Duration::from_secs(1));
    });
    rooms([Program::Rust, Program::Rust], |a, b, home| {
        start_camera(a, b);
        a.send("/quit");
        camera_goes_off(home, Duration::from_secs(5));
    });
}

#[cfg(unix)]
#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn older_clients_are_not_asked_for_the_camera() {
    rooms([Program::Rust, Program::Python], |a, _, home| {
        a.send("/camera on");
        a.wait("bshare2's version of Wire does not support the camera");
        assert!(!camera_on(home, 1));
    });
}
