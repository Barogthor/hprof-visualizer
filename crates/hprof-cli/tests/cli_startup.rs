//! Integration tests for binary startup ordering and fast-fail behavior.

use assert_cmd::Command;
use predicates::prelude::*;

fn bin() -> Command {
    Command::cargo_bin("hprof-visualizer").unwrap()
}

/// CLI-12: an invalid keymap must fail before the (missing) file is even touched,
/// and the error must be about the keymap — not the file.
#[test]
fn invalid_keymap_fails_before_file_load() {
    bin()
        .args(["--keymap", "querty", "/does/not/exist.hprof"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("invalid keymap"));
}

/// CLI-04: `--help` must short-circuit in clap before the splash banner or any
/// config I/O — stderr stays free of ASCII art.
#[test]
fn help_does_not_print_splash() {
    bin()
        .arg("--help")
        .assert()
        .success()
        .stderr(predicates::str::contains("+---").not());
}
