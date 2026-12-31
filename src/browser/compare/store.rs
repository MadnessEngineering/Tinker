//! Where runs live on disk, and reading them back: `~/.tinker/runs/<id>/`,
//! private to the user (folders 0700, files 0600 on Unix), written so a
//! half-written file is never read (temp file, then rename).
//!
//! ```text
//! ~/.tinker/runs/<id>/
//!   run.json        RunManifest
//!   steps.jsonl     one StepRecord per line, appended
//!   summary.json    RunSummary, rewritten after each step
//!   report.html     rewritten after each step
//!   junit.xml       at the finish
//!   shots/step-003-p2.png        masked screenshot (pane 2, 1-based)
//!   shots/step-003-p2-thumb.png  its thumbnail
//!   shots/step-003-p2-diff.png   its diff, when one was drawn
//! ```

use std::path::{Path, PathBuf};

use super::model::{RunManifest, RunSummary, StepRecord};

/// `~/.tinker/runs` (beside session.json, cookie-fixtures and profiles).
pub fn runs_dir() -> PathBuf {
    crate::browser::session::default_session_path().with_file_name("runs")
}

/// Is `id` a run folder name Tinker could have made: 1-80 characters of
/// ASCII letters, digits, `-` and `_`, not starting with `-` or `.`?
pub fn valid_run_id(id: &str) -> bool {
    let _ = id;
    false
}

/// A run id from its start time, profile label and a short suffix:
/// `20261231-101500-default-1a2b` (the label reduced to valid characters,
/// `default` when that leaves nothing; the suffix 4 lowercase hex digits).
pub fn make_run_id(started: &chrono::DateTime<chrono::Local>, profile: &str, suffix: u16) -> String {
    let _ = (started, profile, suffix);
    String::new()
}

/// Create the run's folder under `root` (creating `root` too), with `shots/`
/// inside, owner-only on Unix. The folder must not exist yet: on a clash the
/// suffix is bumped and tried again (up to 16 times). Answers the id used and
/// the folder.
pub fn claim_run_dir(root: &Path, base_id: &str) -> std::io::Result<(String, PathBuf)> {
    let _ = (root, base_id);
    Err(std::io::Error::other("not built yet"))
}

/// Write `bytes` to `path` through a temp file in the same folder and a
/// rename, so readers see the old file or the new one, never half of one.
/// Owner-only (0600) on Unix.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let _ = (path, bytes);
    Ok(())
}

/// Append one line (plus `\n`) to `path`, creating it owner-only.
pub fn append_line(path: &Path, line: &str) -> std::io::Result<()> {
    let _ = (path, line);
    Ok(())
}

/// The screenshot file names for step `seq`, pane `pane` (0-based):
/// (`shots/step-003-p1.png`, `shots/step-003-p1-thumb.png`,
/// `shots/step-003-p1-diff.png`). Steps are zero-padded to 3 digits (more
/// digits past 999).
pub fn shot_names(seq: u32, pane: usize) -> (String, String, String) {
    let _ = (seq, pane);
    (String::new(), String::new(), String::new())
}

/// One run in a listing.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct RunListing {
    pub id: String,
    pub summary: RunSummary,
}

/// The newest `limit` runs under `root` (by folder name, newest first), read
/// from their summary.json; folders without a readable one are skipped.
pub fn list_runs(root: &Path, limit: usize) -> Vec<RunListing> {
    let _ = (root, limit);
    Vec::new()
}

/// A saved run's manifest and steps (run.json and steps.jsonl), for a
/// baseline or a replay. A truncated last line (a run that died mid-write) is
/// skipped; any other bad line is an error naming the line.
pub fn load_run(root: &Path, id: &str) -> Result<(RunManifest, Vec<StepRecord>), String> {
    let _ = (root, id);
    Err("not built yet".to_string())
}

/// For `tinker://runs/<path>`: the file under `root` that a request path
/// names, and its content type, or None (served as 404). Only GET-safe,
/// plain names are served:
/// - no `%` anywhere (Tinker never writes names that need escaping);
/// - segments split on `/`, none empty, `.`, `..`, or starting with `.`,
///   and none containing `\` or `:`;
/// - exactly `<id>/<file>` or `<id>/shots/<file>`, with `<id>` a valid run
///   id and `<file>` 1-100 characters of [A-Za-z0-9._-];
/// - extension allowlist: html (text/html; charset=utf-8), json
///   (application/json), jsonl (application/x-ndjson), xml (application/xml),
///   png (image/png);
/// - the file exists, is a regular file, and isn't a symlink (checked on the
///   path itself, not followed).
pub fn resolve_served_path(root: &Path, request_path: &str) -> Option<(PathBuf, &'static str)> {
    let _ = (root, request_path);
    None
}
