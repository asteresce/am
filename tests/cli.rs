//! Tests for the `am` binary's command surface.

use std::process::Command;

const COMMANDS: &[&str] = &[
    "init", "update", "fetch", "ls", "show", "validate", "check", "status", "render", "sync",
];

#[test]
fn help_mentions_every_command() {
    let output = Command::new(env!("CARGO_BIN_EXE_am"))
        .arg("--help")
        .output()
        .expect("failed to run the am binary");

    assert!(output.status.success(), "`am --help` should succeed");
    let stdout = String::from_utf8(output.stdout).expect("help output should be UTF-8");
    for command in COMMANDS {
        assert!(stdout.contains(command), "help should mention `{command}`");
    }
}

#[test]
fn version_is_reported() {
    let output = Command::new(env!("CARGO_BIN_EXE_am"))
        .arg("--version")
        .output()
        .expect("failed to run the am binary");

    assert!(output.status.success(), "`am --version` should succeed");
    let stdout = String::from_utf8(output.stdout).expect("version output should be UTF-8");
    assert!(
        stdout.contains("am"),
        "version should name the binary: {stdout}"
    );
}

#[test]
fn unknown_commands_are_rejected() {
    let output = Command::new(env!("CARGO_BIN_EXE_am"))
        .arg("explode")
        .output()
        .expect("failed to run the am binary");

    assert!(
        !output.status.success(),
        "unknown subcommands must exit nonzero"
    );
}
