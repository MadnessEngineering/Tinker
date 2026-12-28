use assert_cmd::Command;
use predicates::prelude::*;

#[test]
fn test_help_command() {
    let mut cmd = Command::cargo_bin("tinker").unwrap();
    cmd.arg("--help")
        .assert()
        .success()
        .stdout(predicates::str::contains("A craftsperson's browser"));
}

#[test]
fn test_version_command() {
    let mut cmd = Command::cargo_bin("tinker").unwrap();
    cmd.arg("--version")
        .assert()
        .success()
        .stdout(predicates::str::contains(env!("CARGO_PKG_VERSION")));
}

#[test]
fn ctl_help_lists_subcommands() {
    let mut cmd = Command::cargo_bin("tinker").unwrap();
    let assert = cmd.args(["ctl", "--help"]).assert().success();
    let out = String::from_utf8_lossy(&assert.get_output().stdout).to_string();
    for sub in ["status", "open", "info", "js", "find", "click", "type", "highlight", "wait", "tab"] {
        assert!(out.contains(sub), "ctl --help is missing {}: {}", sub, out);
    }
}

#[test]
fn ctl_unreachable_exits_3_without_starting_a_browser() {
    // Port 9 (discard) is closed on a dev box; `status` only reports (it
    // doesn't start Tinker), fails fast, and never logs to stdout.
    let mut cmd = Command::cargo_bin("tinker").unwrap();
    cmd.args(["ctl", "--endpoint", "http://127.0.0.1:9", "status"])
        .timeout(std::time::Duration::from_secs(20))
        .assert()
        .code(3)
        .stdout("")
        .stderr(predicates::str::contains("Tinker isn't running at http://127.0.0.1:9"));
}

#[test]
fn ctl_no_start_leaves_tinker_stopped() {
    // A command that needs the browser starts it, unless told not to.
    let mut cmd = Command::cargo_bin("tinker").unwrap();
    cmd.args(["ctl", "--no-start", "--endpoint", "http://127.0.0.1:9", "tab", "list"])
        .timeout(std::time::Duration::from_secs(20))
        .assert()
        .code(3)
        .stderr(predicates::str::contains("isn't running"));
    let mut cmd = Command::cargo_bin("tinker").unwrap();
    cmd.env("TINKER_START", "0")
        .args(["ctl", "--endpoint", "http://127.0.0.1:9", "info"])
        .timeout(std::time::Duration::from_secs(20))
        .assert()
        .code(3)
        .stderr(predicates::str::contains("Started").not());
}

#[test]
fn ctl_wait_requires_a_condition() {
    let mut cmd = Command::cargo_bin("tinker").unwrap();
    cmd.args(["ctl", "wait"]).assert().code(2);
}

#[test]
fn tinker_api_env_accepts_one() {
    // The app bundle's Info.plist sets TINKER_API=1; clap's default bool
    // parser rejected "1" and the app exited before opening a window.
    let mut cmd = Command::cargo_bin("tinker").unwrap();
    cmd.env("TINKER_API", "1").args(["ctl", "--help"]).assert().success();
}

// TODO: Add tests for the --headless, --url, --tabs, --record, --record-path, --replay, and --replay-speed options
