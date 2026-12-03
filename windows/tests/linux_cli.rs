#![cfg(target_os = "linux")]

use std::process::{Command, Output};

fn hlas(args: &[&str]) -> Output {
    let data = std::env::temp_dir().join(format!("hlas-linux-cli-tests-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&data);
    // Never start or talk to the real desktop instance: its socket lives in
    // XDG_RUNTIME_DIR, so point that at the scratch directory too. Tests
    // must not start the desktop app itself either (it would keep running).
    Command::new(env!("CARGO_BIN_EXE_hlas"))
        .args(args)
        .env("XDG_DATA_HOME", &data)
        .env("XDG_CONFIG_HOME", &data)
        .env("XDG_RUNTIME_DIR", &data)
        .output()
        .expect("run the Linux CLI")
}

#[test]
fn cancel_without_a_running_instance_does_not_start_one() {
    let output = hlas(&["--cancel"]);
    assert_eq!(output.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&output.stderr).contains("nothing to cancel"));
}

#[test]
fn set_key_reads_stdin_and_refuses_an_empty_key() {
    // stdin is /dev/null here, so nothing reaches the keyring.
    let output = hlas(&["--set-key", "groq"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("no key on stdin"));

    let output = hlas(&["--set-key", "soniox"]);
    assert_eq!(output.status.code(), Some(2));
    let output = hlas(&["--clear-key"]);
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn version_identifies_linux() {
    let output = hlas(&["--version"]);
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        format!("Hlas for Linux {}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn help_lists_the_headless_commands() {
    let output = hlas(&["--help"]);
    assert!(output.status.success());
    let help = String::from_utf8_lossy(&output.stdout);
    for flag in [
        "--transcribe",
        "--out",
        "--engine",
        "--language",
        "--smart",
        "--download-model",
        "--version",
        "--help",
        "--toggle",
        "--cancel",
        "--set-key",
        "--clear-key",
    ] {
        assert!(help.contains(flag), "missing {flag}: {help}");
    }
    assert!(!help.contains("hlas.exe"));
}

#[test]
fn missing_input_uses_the_shared_cli_error() {
    let output = hlas(&["--transcribe"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--transcribe needs a file"));
}

#[test]
fn unknown_command_points_to_help() {
    let output = hlas(&["--unknown"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("see --help"));
}

#[test]
fn invalid_audio_fails_in_the_shared_decoder_before_using_an_engine() {
    let output = hlas(&[
        "--transcribe",
        concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"),
        "--engine",
        "local",
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Could not decode this audio file."));
}
