#![allow(clippy::expect_used)]
//! A closed stdout must end the process quietly, not with a panic message.

use std::process::{Command, Stdio};

#[cfg(unix)]
const EXPECTED: i32 = 141;
#[cfg(not(unix))]
const EXPECTED: i32 = 1;

fn run_with_closed_stdout(args: &[&str]) {
    // The read end is dropped before the child starts, so its first write
    // fails with EPIPE deterministically.
    let (reader, writer) = std::io::pipe().expect("pipe");
    drop(reader);
    let output = Command::new(env!("CARGO_BIN_EXE_relay-cli"))
        .args(args)
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(Stdio::piped())
        .output()
        .expect("spawn relay-cli");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("panicked"), "stderr: {stderr}");
    assert!(!stderr.contains("Broken pipe"), "stderr: {stderr}");
    assert_eq!(output.status.code(), Some(EXPECTED), "args: {args:?}");
}

#[test]
fn completions_exit_quietly_on_closed_stdout() {
    run_with_closed_stdout(&["completions", "bash"]);
}

#[test]
fn help_exits_quietly_on_closed_stdout() {
    run_with_closed_stdout(&["--help"]);
}

#[test]
fn normal_run_still_succeeds() {
    let output = Command::new(env!("CARGO_BIN_EXE_relay-cli"))
        .args(["completions", "bash"])
        .stdin(Stdio::null())
        .output()
        .expect("spawn relay-cli");
    assert_eq!(output.status.code(), Some(0));
    assert!(!output.stdout.is_empty());
}
