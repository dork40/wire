//! What the program needs to start. Everything else is loaded when it is used, so that chat works without it.
#![cfg(target_os = "linux")]
use std::process::Command;

const EVERYWHERE: [&str; 6] = ["linux-vdso", "ld-linux", "libc.so", "libm.so", "libgcc_s.so", "libstdc++.so"];

#[test]
fn needs_only_libraries_that_every_system_has() {
    // The loader prints the libraries instead of starting the program.
    let output = Command::new(env!("CARGO_BIN_EXE_wire-rs")).env("LD_TRACE_LOADED_OBJECTS", "1").output().unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("libc.so"), "{text}");
    let others: Vec<&str> = text.lines().filter(|line| !EVERYWHERE.iter().any(|name| line.contains(name))).collect();
    assert!(others.is_empty(), "{others:#?}");
}
