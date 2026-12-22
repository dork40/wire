//! The real programs against each other, on the loopback interface.
//! Run with `cargo test -- --include-ignored` and WIRE_TEST_PYTHON set (see scripts/vectors.py).
mod common;

use std::thread::sleep;
use std::time::{Duration, Instant};

use common::*;

#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn rust_offers_python_answers() {
    friends_and_chat(Program::Rust, Program::Python);
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn python_offers_rust_answers() {
    friends_and_chat(Program::Python, Program::Rust);
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn rust_offers_rust_answers() {
    friends_and_chat(Program::Rust, Program::Rust);
}

/// One data folder used by both programs in turn: account, stored identities and history.
#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn both_programs_share_an_account_and_its_history() {
    let server = Server::start();
    let (home, other_home, new_home) =
        (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut other = Client::start(Program::Python, "other1", other_home.path(), &server);
    other.sign_up();
    for (round, program) in [Program::Rust, Program::Python, Program::Rust].into_iter().enumerate() {
        let mut me = Client::start(program, "shared1", home.path(), &server);
        if round == 0 {
            me.sign_up()
        } else {
            me.log_in()
        }
        me.send("/open other1");
        other.wait("shared1 wants to open a room");
        other.send("/accept shared1");
        // Python prints the earlier messages after "room open", Rust before it.
        if program == Program::Python {
            me.wait("room open: other1");
        }
        for earlier in 0..round {
            me.wait(&format!("shared1 > round {earlier}"));
            me.wait(&format!("other1 > answer {earlier}"));
        }
        other.wait("room open: shared1");
        if program == Program::Rust {
            me.wait("room open: other1");
        }
        me.send(&format!("round {round}"));
        other.wait(&format!("shared1 > round {round}"));
        other.send(&format!("answer {round}"));
        me.wait(&format!("other1 > answer {round}"));
        me.quit();
        other.wait("shared1 disconnected");
    }
    // The encrypted backup made by Python restores on a new computer with Rust.
    other.quit();
    let mut restored = Client::start(Program::Rust, "other1", new_home.path(), &server);
    restored.send("login other1");
    restored.send(PASSWORD);
    restored.wait("encrypted identity restored");
    restored.wait("username directory online");
}

/// A mesh of three. The members never opened rooms with each other, so the links are made for the group.
fn group_chat(programs: [Program; 3]) {
    let server = Server::start();
    let homes: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let names = ["anna1", "bert2", "carl3"];
    let mut people: Vec<Client> =
        (0..3).map(|i| Client::start(programs[i], names[i], homes[i].path(), &server)).collect();
    people.iter_mut().for_each(Client::sign_up);
    people[0].send("/group create trio bert2 carl3");
    for person in &mut people[1..] {
        person.wait("invited you to group trio");
        person.send("/group accept trio");
    }
    // The server sends the list after every change, sometimes an older one last. Ask again once it is quiet.
    let start = Instant::now();
    while !people.iter_mut().all(|person| {
        person.send("/group list");
        sleep(Duration::from_millis(300));
        person.output().contains("[3/3 online]")
    }) {
        assert!(start.elapsed() < Duration::from_secs(20), "{}", people[0].output());
    }
    sleep(Duration::from_secs(1));
    for person in &mut people {
        person.skip();
        person.send("/group list");
        person.wait("[3/3 online]");
        person.send("/group open trio");
        person.wait("group open: trio");
    }
    for from in 0..3 {
        for number in 0..2 {
            people[from].send(&format!("hello {number} from {from}"));
        }
        let expected = |number| format!("[trio] {} > hello {number} from {from}", names[from]);
        for to in (0..3).filter(|to| *to != from) {
            if let Err(problem) = people[to].try_wait(&expected(0)).and_then(|()| people[to].try_wait(&expected(1))) {
                panic!("{problem}\nsender:\n{}", people[from].output());
            }
        }
    }
    // Shown once each, and a link for a group is not announced as a room.
    for (i, person) in people.iter().enumerate() {
        let output = person.output();
        assert_eq!(output.matches("[trio] ").count(), 4, "{}:\n{output}", names[i]);
        assert!(!output.contains("room open"), "{output}");
    }
    // The link that exists for the group becomes the room.
    let (first, rest) = people.split_at_mut(1);
    open_room(&mut rest[0], &mut first[0]);
    chat(&mut first[0], &mut rest[0]);
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn group_of_two_rust_and_one_python() {
    group_chat([Program::Rust, Program::Python, Program::Rust]);
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn group_of_two_python_and_one_rust() {
    group_chat([Program::Python, Program::Rust, Program::Python]);
}
