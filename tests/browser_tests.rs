use assert_cmd::Command;
use std::time::Duration;
use predicates::prelude::*;
use std::fs;

/// The tinker binary with the default log settings, whatever the shell running the tests has.
fn tinker() -> Command {
    let mut cmd = Command::cargo_bin("tinker").unwrap();
    cmd.env_remove("RUST_LOG").env_remove("TINKER_LOG_MAX_MB");
    cmd
}

#[test]
fn test_browser_headless_startup() {
    let mut cmd = tinker();
    let assert = cmd
        .arg("--headless")
        .timeout(Duration::from_secs(5))
        .assert();

    assert
        .success()
        .stdout(predicate::str::contains("Starting Tinker Workshop"));
}

#[test]
fn test_browser_with_url() {
    let mut cmd = tinker();
    let assert = cmd
        .args(["--headless", "--url", "https://example.com/start?token=hunter2#frag"])
        .timeout(Duration::from_secs(5))
        .assert();

    // The tab at info, not its URL.
    assert
        .success()
        .stdout(predicate::str::contains("Navigating tab"))
        .stdout(predicate::str::contains("example.com").not())
        .stdout(predicate::str::contains("hunter2").not());
}

#[test]
fn urls_reach_a_debug_log_without_their_secrets() {
    let mut cmd = tinker();
    let assert = cmd
        .env("RUST_LOG", "tinker=debug")
        .args(["--headless", "--url", "https://user:pw@example.com/start?token=hunter2#frag"])
        .timeout(Duration::from_secs(5))
        .assert();

    assert
        .success()
        .stdout(predicate::str::contains("navigates to https://example.com/start?token"))
        .stdout(predicate::str::contains("hunter2").not())
        .stdout(predicate::str::contains("pw@").not())
        .stdout(predicate::str::contains("frag").not());
}

#[test]
fn rust_log_replaces_the_default_filter() {
    let mut cmd = tinker();
    let assert = cmd
        .env("RUST_LOG", "warn")
        .args(["--headless", "--url", "https://example.com/"])
        .timeout(Duration::from_secs(5))
        .assert();

    assert
        .success()
        .stdout(predicate::str::contains("Starting Tinker Workshop").not());
}

#[test]
fn mcp_mode_logs_to_stderr_redacted() {
    let mut cmd = tinker();
    let assert = cmd
        .env("RUST_LOG", "trace")
        .args(["--mcp", "--headless", "--url", "https://example.com/start?token=hunter2"])
        .write_stdin("")
        .timeout(Duration::from_secs(10))
        .assert();

    let output = assert.get_output();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.stdout.is_empty(), "stdout carries only the protocol: {}", String::from_utf8_lossy(&output.stdout));
    assert!(stderr.contains("Navigating tab") && stderr.contains("example.com/start?token"), "{stderr}");
    assert!(!stderr.contains("hunter2"), "{stderr}");
}

#[test]
fn test_browser_with_multiple_tabs() {
    let mut cmd = tinker();
    let assert = cmd
        .args(["--headless", "--tabs", "3"])
        .timeout(Duration::from_secs(5))
        .assert();

    assert
        .success()
        .stdout(predicate::str::contains("Created new tab"));
}

#[test]
fn test_browser_recording() {
    let record_path = "test_recording.json";

    // Clean up any existing recording
    let _ = fs::remove_file(record_path);

    let mut cmd = tinker();
    let assert = cmd
        .args([
            "--headless",
            "--record",
            "--record-path",
            record_path,
            "--url",
            "https://github.com/DanEdens/Tinker"
        ])
        .timeout(Duration::from_secs(5))
        .assert();

    assert
        .success()
        .stdout(predicate::str::contains("Recording will be saved to"));

    // Verify the recording file was created
    assert!(fs::metadata(record_path).is_ok());

    // Clean up
    let _ = fs::remove_file(record_path);
}

#[test]
fn test_browser_replay() {
    let record_path = "test_replay.json";

    // First create a recording
    let mut cmd = tinker();
    let assert = cmd
        .args([
            "--headless",
            "--record",
            "--record-path",
            record_path,
            "--url",
            "https://github.com/DanEdens/Tinker"
        ])
        .timeout(Duration::from_secs(5))
        .assert();

    assert.success();

    // Then replay it
    let mut cmd = tinker();
    let assert = cmd
        .args([
            "--headless",
            "--replay",
            record_path,
            "--replay-speed",
            "2.0"
        ])
        .timeout(Duration::from_secs(5))
        .assert();

    assert
        .success()
        .stdout(predicate::str::contains("Replaying events"));

    // Clean up
    let _ = fs::remove_file(record_path);
}

#[test]
fn test_browser_record_without_path() {
    let mut cmd = tinker();
    let assert = cmd
        .args(["--headless", "--record"])
        .timeout(Duration::from_secs(5))
        .assert();

    assert
        .failure()
        .stderr(predicate::str::contains("--record-path is required"));
}
