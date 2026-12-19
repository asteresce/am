//! Tests for the `tack` binary's command surface.

use std::process::Command;

const COMMANDS: &[&str] = &[
    "init", "update", "fetch", "ls", "show", "validate", "check", "status", "render", "sync",
    "cache",
];

#[test]
fn help_mentions_every_command() {
    let output = Command::new(env!("CARGO_BIN_EXE_tack"))
        .arg("--help")
        .output()
        .expect("failed to run the tack binary");

    assert!(output.status.success(), "`tack --help` should succeed");
    let stdout = String::from_utf8(output.stdout).expect("help output should be UTF-8");
    assert!(
        stdout.contains("tack"),
        "help should name the binary: {stdout}"
    );
    for command in COMMANDS {
        assert!(stdout.contains(command), "help should mention `{command}`");
    }
}

#[test]
fn cache_help_mentions_every_cache_command() {
    let output = Command::new(env!("CARGO_BIN_EXE_tack"))
        .args(["cache", "--help"])
        .output()
        .expect("failed to run the tack binary");

    assert!(
        output.status.success(),
        "`tack cache --help` should succeed"
    );
    let stdout = String::from_utf8(output.stdout).expect("help output should be UTF-8");
    for command in ["ls", "show", "path", "gc", "prune"] {
        assert!(
            stdout.contains(command),
            "cache help should mention `{command}`: {stdout}"
        );
    }
}

#[test]
fn version_is_reported() {
    let output = Command::new(env!("CARGO_BIN_EXE_tack"))
        .arg("--version")
        .output()
        .expect("failed to run the tack binary");

    assert!(output.status.success(), "`tack --version` should succeed");
    let stdout = String::from_utf8(output.stdout).expect("version output should be UTF-8");
    assert_eq!(stdout.trim(), "tack 0.4.0");
}

#[test]
fn unknown_commands_are_rejected() {
    let output = Command::new(env!("CARGO_BIN_EXE_tack"))
        .arg("explode")
        .output()
        .expect("failed to run the tack binary");

    assert!(
        !output.status.success(),
        "unknown subcommands must exit nonzero"
    );
}
