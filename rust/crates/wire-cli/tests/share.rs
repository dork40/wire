//! `/share` between the real programs, with made-up pictures and without windows.
//! Run with `cargo test -- --include-ignored` and WIRE_TEST_PYTHON set (see scripts/vectors.py).
mod common;

use std::time::Duration;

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

fn rooms(programs: [Program; 2], work: impl FnOnce(&mut Client, &mut Client, &Server)) {
    let server = Server::start();
    let (home_a, home_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = Client::start(programs[0], "ashare1", home_a.path(), &server);
    let mut b = Client::start(programs[1], "bshare2", home_b.path(), &server);
    a.sign_up();
    b.sign_up();
    open_room(&mut a, &mut b);
    work(&mut a, &mut b, &server);
}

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

/// Python asks for a share, sees ours, and its own /share stop is understood.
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
