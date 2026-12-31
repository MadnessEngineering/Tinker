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

use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::model::{RunManifest, RunSummary, StepRecord};

/// `~/.tinker/runs` (beside session.json, cookie-fixtures and profiles).
pub fn runs_dir() -> PathBuf {
    crate::browser::session::default_session_path().with_file_name("runs")
}

/// Is `id` a run folder name Tinker could have made: 1-80 characters of
/// ASCII letters, digits, `-` and `_`, not starting with `-` or `.`?
pub fn valid_run_id(id: &str) -> bool {
    (1..=MAX_ID_LEN).contains(&id.len())
        && !id.starts_with(['-', '.'])
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

const MAX_ID_LEN: usize = 80;

const ID_SUFFIX_LEN: usize = "-1a2b".len();

/// The longest profile label that keeps an id within valid_run_id's 80
/// characters beside the timestamp and suffix.
const MAX_ID_LABEL: usize = MAX_ID_LEN - "20261231-101500-".len() - ID_SUFFIX_LEN;

/// A run id from its start time, profile label and a short suffix:
/// `20261231-101500-default-1a2b` (the label reduced to valid characters,
/// `default` when that leaves nothing; the suffix 4 lowercase hex digits).
pub fn make_run_id(started: &chrono::DateTime<chrono::Local>, profile: &str, suffix: u16) -> String {
    let label: String =
        profile.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')).take(MAX_ID_LABEL).collect();
    let label = if label.is_empty() { "default" } else { label.as_str() };
    format!("{}-{label}-{suffix:04x}", started.format("%Y%m%d-%H%M%S"))
}

const CLAIM_ATTEMPTS: u16 = 16;

/// Create the run's folder under `root` (creating `root` too), with `shots/`
/// inside, owner-only on Unix. The folder must not exist yet: on a clash the
/// suffix is bumped and tried again (up to 16 times). Answers the id used and
/// the folder.
pub fn claim_run_dir(root: &Path, base_id: &str) -> std::io::Result<(String, PathBuf)> {
    owner_only_dir(DirBuilder::new().recursive(true)).create(root)?;
    for attempt in 0..CLAIM_ATTEMPTS {
        let id = if attempt == 0 { base_id.to_string() } else { bumped_id(base_id, attempt) };
        // An id is joined onto `root`, so one that isn't a plain name could
        // land the run anywhere.
        if !valid_run_id(&id) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{id:?} isn't a run id")));
        }
        let dir = root.join(&id);
        match owner_only_dir(&mut DirBuilder::new()).create(&dir) {
            Ok(()) => {
                if let Err(e) = owner_only_dir(&mut DirBuilder::new()).create(dir.join("shots")) {
                    let _ = fs::remove_dir(&dir);
                    return Err(e);
                }
                return Ok((id, dir));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("{base_id} and the next {} run folders are taken", CLAIM_ATTEMPTS - 1),
    ))
}

/// `base_id` with its 4-hex-digit suffix moved on by `bump` (wrapping), or
/// with one added when it has none (the id cut short first when the suffix
/// wouldn't fit in 80 characters).
fn bumped_id(base_id: &str, bump: u16) -> String {
    let suffixed = base_id.rsplit_once('-').and_then(|(stem, suffix)| {
        let hex = suffix.len() == 4 && suffix.bytes().all(|b| b.is_ascii_hexdigit());
        hex.then(|| u16::from_str_radix(suffix, 16).ok()).flatten().map(|value| (stem, value))
    });
    match suffixed {
        Some((stem, value)) => format!("{stem}-{:04x}", value.wrapping_add(bump)),
        None => {
            let stem = base_id.get(..MAX_ID_LEN - ID_SUFFIX_LEN).unwrap_or(base_id);
            format!("{stem}-{bump:04x}")
        }
    }
}

fn owner_only_dir(builder: &mut DirBuilder) -> &mut DirBuilder {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
}

fn owner_only_file(options: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

/// Write `bytes` to `path` through a temp file in the same folder and a
/// rename, so readers see the old file or the new one, never half of one.
/// Owner-only (0600) on Unix.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("{} names no file", path.display())))?;
    let dir = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let (temp, mut file) = create_temp_beside(dir, name)?;
    // Synced before the rename so a crash can't leave the new name on a file
    // whose bytes never reached the disk.
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let result = written.and_then(|()| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// A new owner-only temp file in `dir` for writing `name`: hidden, unique to
/// this process and call, and created exclusively so a file (or symlink)
/// already at that name is never written through.
fn create_temp_beside(dir: &Path, name: &OsStr) -> io::Result<(PathBuf, File)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut clash = None;
    for _ in 0..8 {
        let mut temp_name = OsString::from(".");
        temp_name.push(name);
        temp_name.push(format!(".{}.{}.tmp", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let temp = dir.join(temp_name);
        match owner_only_file(OpenOptions::new().write(true).create_new(true)).open(&temp) {
            Ok(file) => return Ok((temp, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => clash = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(clash.unwrap_or_else(|| io::Error::other("no free temp file name")))
}

/// Append one line (plus `\n`) to `path`, creating it owner-only: all of it,
/// or nothing when the write fails. One writer per file.
pub fn append_line(path: &Path, line: &str) -> std::io::Result<()> {
    // A newline inside would split one record into lines load_run can't read.
    if line.contains('\n') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "a line to append can't contain a newline"));
    }
    let mut record = Vec::with_capacity(line.len() + 1);
    record.extend_from_slice(line.as_bytes());
    record.push(b'\n');
    append_all_or_nothing(path, &record, File::write_all)
}

/// `write` `record` at the end of `path`, cutting the file back to its old
/// length when that fails: a write cut short (a full disk, a network home
/// dropping out) would leave part of a record for the next one to be glued
/// onto, a bad line load_run can only skip while it's the last.
fn append_all_or_nothing(
    path: &Path,
    record: &[u8],
    write: impl FnOnce(&mut File, &[u8]) -> io::Result<()>,
) -> io::Result<()> {
    // Not opened for appending: Windows can't shorten a file opened that way.
    let mut file = owner_only_file(OpenOptions::new().write(true).create(true)).open(path)?;
    let end = file.seek(SeekFrom::End(0))?;
    write(&mut file, record).map_err(|e| match file.set_len(end) {
        Ok(()) => e,
        Err(cut) => io::Error::new(e.kind(), format!("{e}, and part of the line is left: {cut}")),
    })
}

/// The screenshot file names for step `seq`, pane `pane` (0-based):
/// (`shots/step-003-p1.png`, `shots/step-003-p1-thumb.png`,
/// `shots/step-003-p1-diff.png`). Steps are zero-padded to 3 digits (more
/// digits past 999).
pub fn shot_names(seq: u32, pane: usize) -> (String, String, String) {
    let stem = format!("shots/step-{seq:03}-p{}", pane.saturating_add(1));
    (format!("{stem}.png"), format!("{stem}-thumb.png"), format!("{stem}-diff.png"))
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
    list_runs_where(root, limit, usize::MAX, |_| true)
}

/// The newest `limit` runs `keep` accepts, looking through at most the
/// newest `scan` run folders (so one profile's runs don't hide another's).
pub fn list_runs_where(root: &Path, limit: usize, scan: usize, keep: impl Fn(&RunListing) -> bool) -> Vec<RunListing> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    // Symlinks aren't followed (file_type doesn't), like everything served
    // from here.
    let mut ids: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|id| valid_run_id(id))
        .collect();
    ids.sort_unstable_by(|a, b| b.cmp(a));
    ids.into_iter()
        .take(scan)
        .filter_map(|id| {
            let bytes = read_run_file(&root.join(&id).join("summary.json"), MAX_DOCUMENT_BYTES).ok()?;
            let summary = serde_json::from_slice(&bytes).ok()?;
            Some(RunListing { id, summary })
        })
        .filter(|listing| keep(listing))
        .take(limit)
        .collect()
}

/// The most of run.json or summary.json read back.
const MAX_DOCUMENT_BYTES: u64 = 64 << 20;

/// The most of steps.jsonl read back.
const MAX_STEPS_BYTES: u64 = 1 << 30;

/// A run file's bytes, when it's a plain file of at most `limit` bytes. Run
/// folders arrive as CI artifacts and baselines, so a file in one can be a
/// symlink to anywhere, a FIFO whose open blocks until someone writes to it,
/// or a device that never ends; it's checked before it's opened because the
/// open is what blocks.
fn read_run_file(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a plain file"));
    }
    if meta.len() > limit {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("larger than {} MiB", limit >> 20)));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or_default());
    File::open(path)?.take(limit).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// A saved run's manifest and steps (run.json and steps.jsonl), for a
/// baseline or a replay. A truncated last line (a run that died mid-write) is
/// skipped; any other bad line is an error naming the line.
pub fn load_run(root: &Path, id: &str) -> Result<(RunManifest, Vec<StepRecord>), String> {
    if !valid_run_id(id) {
        return Err(format!("{id:?} isn't a run id"));
    }
    let dir = root.join(id);
    let manifest_path = dir.join("run.json");
    let manifest_bytes = read_run_file(&manifest_path, MAX_DOCUMENT_BYTES)
        .map_err(|e| format!("couldn't read {}: {e}", manifest_path.display()))?;
    let manifest = serde_json::from_slice(&manifest_bytes).map_err(|e| format!("{}: {e}", manifest_path.display()))?;
    let steps_path = dir.join("steps.jsonl");
    let steps = match read_run_file(&steps_path, MAX_STEPS_BYTES) {
        Ok(bytes) => parse_steps(&bytes).map_err(|e| format!("{}: {e}", steps_path.display()))?,
        // A run that ended before its first step was written has none.
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(format!("couldn't read {}: {e}", steps_path.display())),
    };
    Ok((manifest, steps))
}

/// Steps from steps.jsonl's bytes. Read as bytes, not a string: a write cut
/// short can end mid-character, and only that line should be lost. The last
/// non-blank line is the one a dying writer leaves cut short, whether or not
/// its newline made it out; a cut leaves JSON unfinished or malformed, never
/// complete JSON of the wrong shape, so only those errors are skipped there.
fn parse_steps(bytes: &[u8]) -> Result<Vec<StepRecord>, String> {
    let lines: Vec<(usize, &[u8])> = bytes
        .split(|&b| b == b'\n')
        .enumerate()
        .filter(|(_, line)| !line.iter().all(u8::is_ascii_whitespace))
        .map(|(index, line)| (index + 1, line))
        .collect();
    let mut steps = Vec::with_capacity(lines.len());
    for (position, (number, line)) in lines.iter().enumerate() {
        match serde_json::from_slice::<StepRecord>(line) {
            Ok(step) => steps.push(step),
            Err(e) if position + 1 == lines.len() && (e.is_eof() || e.is_syntax()) => {}
            Err(e) => return Err(format!("line {number}: {e}")),
        }
    }
    Ok(steps)
}

/// For `tinker://runs/<path>`: the file under `root` that a request path
/// (`<id>/<file>`, the URI's path less its one leading `/`) names, and its
/// content type, or None (served as 404). Only GET-safe, plain names are
/// served:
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
    if request_path.contains('%') {
        return None;
    }
    let segments: Vec<&str> = request_path.split('/').collect();
    if !segments.iter().all(|segment| plain_segment(segment)) {
        return None;
    }
    let (id, in_shots, file) = match segments.as_slice() {
        [id, file] => (*id, false, *file),
        [id, "shots", file] => (*id, true, *file),
        _ => return None,
    };
    if !valid_run_id(id) || !valid_file_name(file) || windows_device_name(id) || windows_device_name(file) {
        return None;
    }
    let mime = served_mime(file)?;
    // Each folder on the way is checked too: a symlinked run or shots folder
    // would serve whatever it points at.
    let mut path = root.join(id);
    if !is_plain_dir(&path) {
        return None;
    }
    if in_shots {
        path.push("shots");
        if !is_plain_dir(&path) {
            return None;
        }
    }
    path.push(file);
    let meta = fs::symlink_metadata(&path).ok()?;
    meta.file_type().is_file().then_some((path, mime))
}

fn plain_segment(segment: &str) -> bool {
    !segment.is_empty() && !segment.starts_with('.') && !segment.contains(['\\', ':'])
}

fn valid_file_name(file: &str) -> bool {
    (1..=100).contains(&file.len()) && file.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Names Windows opens as a device whatever their extension (`nul.json` is
/// the null device, `con.html` the console). Tinker never writes them.
fn windows_device_name(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or(segment).to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|number| number.len() == 1 && number.bytes().all(|b| b.is_ascii_digit()))
}

fn served_mime(file: &str) -> Option<&'static str> {
    let (_, extension) = file.rsplit_once('.')?;
    match extension {
        "html" => Some("text/html; charset=utf-8"),
        "json" => Some("application/json"),
        "jsonl" => Some("application/x-ndjson"),
        "xml" => Some("application/xml"),
        "png" => Some("image/png"),
        _ => None,
    }
}

fn is_plain_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_dir())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::compare::model::{
        Finding, PaneSnapshot, RunMode, RunState, Verdict, VerdictCounts, WindowInfo,
    };

    /// A fresh folder under the system temp dir, removed when dropped (even
    /// when the test fails).
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "tinker-store-{name}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> =
            fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    fn manifest(id: &str) -> RunManifest {
        RunManifest {
            id: id.into(),
            name: id.into(),
            started: "2026-12-31T10:15:00-05:00".into(),
            finished: None,
            tinker_version: "0.3.0".into(),
            profile: "default".into(),
            window: WindowInfo { width: 1280.0, height: 800.0, scale: 2.0 },
            panes: Vec::new(),
            spec: None,
            baseline: None,
            mode: RunMode::Live,
            state: RunState::Running,
        }
    }

    fn step(seq: u32) -> StepRecord {
        StepRecord {
            seq,
            started_ms: 100 * seq as u64,
            snapped_ms: 100 * seq as u64 + 50,
            actions: Vec::new(),
            panes: vec![PaneSnapshot { pane: 0, title: "Devices “all”".into(), ..PaneSnapshot::default() }],
            findings: Vec::<Finding>::new(),
            verdict: Verdict::Same,
            merged: false,
        }
    }

    fn save_run(root: &Path, id: &str, steps_jsonl: &[u8]) {
        let dir = root.join(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("run.json"), serde_json::to_vec(&manifest(id)).unwrap()).unwrap();
        fs::write(dir.join("steps.jsonl"), steps_jsonl).unwrap();
    }

    fn save_summary(root: &Path, id: &str) {
        let dir = root.join(id);
        fs::create_dir_all(&dir).unwrap();
        let summary = RunSummary { manifest: manifest(id), steps: Vec::new(), counts: VerdictCounts::default() };
        fs::write(dir.join("summary.json"), serde_json::to_vec(&summary).unwrap()).unwrap();
    }

    fn line(step: &StepRecord) -> String {
        serde_json::to_string(step).unwrap()
    }

    const ID: &str = "20261231-101500-default-1a2b";

    #[test]
    fn run_ids_are_plain_names_of_at_most_80_characters() {
        for good in [ID, "a", "A_b-1", "_x", &"x".repeat(80)] {
            assert!(valid_run_id(good), "{good:?} is a run id");
        }
        for bad in ["", &"x".repeat(81), "-a", ".a", "a.b", "..", "a/b", "a\\b", "a:b", "a b", "é", "a%2e", "a\0"] {
            assert!(!valid_run_id(bad), "{bad:?} isn't a run id");
        }
    }

    #[test]
    fn run_ids_carry_the_start_time_the_profile_and_a_hex_suffix() {
        use chrono::TimeZone;
        let started = chrono::Local.with_ymd_and_hms(2026, 12, 31, 10, 15, 0).single().unwrap();
        assert_eq!(make_run_id(&started, "default", 0x1a2b), ID);
        assert_eq!(make_run_id(&started, "../W o r k!", 1), "20261231-101500-Work-0001");
        assert_eq!(make_run_id(&started, "temp_3-x", 0xffff), "20261231-101500-temp_3-x-ffff");
        assert_eq!(make_run_id(&started, "///", 0), "20261231-101500-default-0000", "nothing valid left");
        assert_eq!(make_run_id(&started, "ünïcödé", 0xa), "20261231-101500-ncd-000a");
        let long = make_run_id(&started, &"p".repeat(200), 7);
        assert!(valid_run_id(&long), "a long profile still makes a valid id: {long}");
        assert!(long.ends_with("-0007"));
    }

    #[test]
    fn shot_names_pad_steps_to_three_digits_and_count_panes_from_one() {
        assert_eq!(
            shot_names(3, 0),
            (
                "shots/step-003-p1.png".to_string(),
                "shots/step-003-p1-thumb.png".to_string(),
                "shots/step-003-p1-diff.png".to_string()
            )
        );
        assert_eq!(shot_names(999, 1).0, "shots/step-999-p2.png");
        assert_eq!(shot_names(1000, 2).1, "shots/step-1000-p3-thumb.png");
        assert_eq!(shot_names(0, 0).2, "shots/step-000-p1-diff.png");
    }

    #[test]
    fn claiming_makes_the_root_the_run_folder_and_its_shots() {
        let scratch = Scratch::new("claim");
        let root = scratch.0.join("nested").join("runs");
        let (id, dir) = claim_run_dir(&root, ID).unwrap();
        assert_eq!(id, ID);
        assert_eq!(dir, root.join(ID));
        assert!(dir.is_dir());
        assert!(dir.join("shots").is_dir());
    }

    #[test]
    fn a_clash_bumps_the_suffix_up_to_sixteen_tries() {
        let scratch = Scratch::new("clash");
        let root = scratch.0.join("runs");
        fs::create_dir_all(root.join(ID)).unwrap();
        let (id, dir) = claim_run_dir(&root, ID).unwrap();
        assert_eq!(id, "20261231-101500-default-1a2c");
        assert!(dir.join("shots").is_dir());

        fs::create_dir_all(root.join("20261231-101500-default-ffff")).unwrap();
        let (id, _) = claim_run_dir(&root, "20261231-101500-default-ffff").unwrap();
        assert_eq!(id, "20261231-101500-default-0000", "the suffix wraps");

        let base = "20261231-101500-default-0100";
        for n in 0..16u16 {
            fs::create_dir_all(root.join(format!("20261231-101500-default-{:04x}", 0x100 + n))).unwrap();
        }
        let err = claim_run_dir(&root, base).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert!(!root.join("20261231-101500-default-0110").exists(), "no 17th try");
    }

    #[test]
    fn a_clash_on_an_id_without_a_suffix_adds_one_cutting_the_id_to_fit() {
        let scratch = Scratch::new("clash-unsuffixed");
        let root = scratch.0.join("runs");
        let long = "x".repeat(80);
        let dashed = format!("{}-x", "y".repeat(74));
        for id in ["nightly", long.as_str(), dashed.as_str()] {
            fs::create_dir_all(root.join(id)).unwrap();
        }
        assert_eq!(claim_run_dir(&root, "nightly").unwrap().0, "nightly-0001");
        assert_eq!(claim_run_dir(&root, &long).unwrap().0, format!("{}-0001", "x".repeat(75)));
        assert_eq!(claim_run_dir(&root, &dashed).unwrap().0, format!("{}--0001", "y".repeat(74)));
    }

    #[test]
    fn claiming_refuses_ids_that_could_land_elsewhere() {
        let scratch = Scratch::new("claim-bad");
        let root = scratch.0.join("runs");
        for bad in ["../escape", "a/b", "", ".hidden"] {
            let err = claim_run_dir(&root, bad).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{bad:?}");
        }
        assert!(!scratch.0.join("escape").exists());
        assert!(names_in(&root).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn claimed_folders_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = Scratch::new("claim-mode");
        let root = scratch.0.join("runs");
        let (_, dir) = claim_run_dir(&root, ID).unwrap();
        for path in [&root, &dir, &dir.join("shots")] {
            let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{}", path.display());
        }
    }

    #[test]
    fn write_atomic_replaces_the_content_and_leaves_no_temp_files() {
        let scratch = Scratch::new("atomic");
        let path = scratch.0.join("summary.json");
        write_atomic(&path, b"{\"one\":1}").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"{\"one\":1}");
        write_atomic(&path, b"{}").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"{}");
        assert_eq!(names_in(&scratch.0), ["summary.json"]);
    }

    #[test]
    fn a_failed_atomic_write_cleans_up_after_itself() {
        let scratch = Scratch::new("atomic-fail");
        let blocked = scratch.0.join("report.html");
        fs::create_dir(&blocked).unwrap();
        fs::write(blocked.join("keep"), b"x").unwrap();
        assert!(write_atomic(&blocked, b"<!DOCTYPE html>").is_err(), "a folder isn't replaced by a file");
        assert_eq!(names_in(&scratch.0), ["report.html"]);
        assert!(write_atomic(Path::new("/"), b"x").is_err(), "a path naming no file is refused");
    }

    #[test]
    fn append_line_adds_whole_lines() {
        let scratch = Scratch::new("append");
        let path = scratch.0.join("steps.jsonl");
        append_line(&path, "{\"seq\":0}").unwrap();
        append_line(&path, "{\"seq\":1}").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"seq\":0}\n{\"seq\":1}\n");
        let err = append_line(&path, "{\n}").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"seq\":0}\n{\"seq\":1}\n", "nothing written");
    }

    #[test]
    fn an_append_cut_short_is_taken_back_so_later_lines_still_load() {
        let scratch = Scratch::new("append-cut");
        let root = &scratch.0;
        save_run(root, ID, b"");
        let path = root.join(ID).join("steps.jsonl");
        append_line(&path, &line(&step(0))).unwrap();
        let before = fs::read(&path).unwrap();

        let record = format!("{}\n", line(&step(1)));
        let err = append_all_or_nothing(&path, record.as_bytes(), |file, record| {
            file.write_all(&record[..record.len() / 2])?;
            Err(io::Error::other("no space left on device"))
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "no space left on device");
        assert_eq!(fs::read(&path).unwrap(), before, "none of the cut record is left");

        append_line(&path, &line(&step(2))).unwrap();
        append_line(&path, &line(&step(3))).unwrap();
        assert_eq!(load_run(root, ID).unwrap().1, [step(0), step(2), step(3)]);
    }

    #[cfg(unix)]
    #[test]
    fn written_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = Scratch::new("file-mode");
        let summary = scratch.0.join("summary.json");
        let steps = scratch.0.join("steps.jsonl");
        write_atomic(&summary, b"{}").unwrap();
        append_line(&steps, "{}").unwrap();
        for path in [&summary, &steps] {
            let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{}", path.display());
        }
    }

    #[test]
    fn list_runs_is_newest_first_up_to_the_limit_and_skips_unreadable_runs() {
        let scratch = Scratch::new("list");
        let root = &scratch.0;
        let oldest = "20261229-090000-default-0001";
        let middle = "20261230-090000-work-0002";
        let newest = "20261231-090000-default-0003";
        for id in [oldest, middle, newest] {
            save_summary(root, id);
        }
        let broken = "20261231-235959-default-0004";
        fs::create_dir_all(root.join(broken)).unwrap();
        fs::write(root.join(broken).join("summary.json"), b"{\"manifest\":").unwrap();
        fs::create_dir_all(root.join("20261231-235958-default-0005")).unwrap();
        fs::create_dir_all(root.join("20261231-235957-default-0006").join("summary.json")).unwrap();
        fs::write(root.join("20261231-235956-default-0007"), b"a file, not a run").unwrap();
        save_summary(root, "zz.not-a-run-id");

        let ids = |limit| list_runs(root, limit).into_iter().map(|run| run.id).collect::<Vec<_>>();
        assert_eq!(ids(10), [newest, middle, oldest]);
        assert_eq!(ids(2), [newest, middle], "unreadable runs don't use up the limit");
        assert!(ids(0).is_empty());
        let listed = list_runs(root, 1);
        assert_eq!(listed[0].summary.manifest.id, newest);
        assert!(list_runs(&root.join("missing"), 5).is_empty());
        let not_newest = |run: &RunListing| run.id != newest;
        let kept = |limit, scan| list_runs_where(root, limit, scan, not_newest).into_iter().map(|run| run.id).collect::<Vec<_>>();
        assert_eq!(kept(1, 100), [middle], "runs it doesn't keep don't use up the limit");
        assert!(kept(5, 1).is_empty(), "it looks through `scan` folders at most");
    }

    #[cfg(unix)]
    #[test]
    fn list_runs_does_not_follow_symlinked_folders() {
        let scratch = Scratch::new("list-link");
        let root = scratch.0.join("runs");
        save_summary(&root, ID);
        save_summary(&scratch.0, "20261231-120000-elsewhere-0001");
        std::os::unix::fs::symlink(scratch.0.join("20261231-120000-elsewhere-0001"), root.join("20261231-130000-link-0002"))
            .unwrap();
        let ids: Vec<String> = list_runs(&root, 10).into_iter().map(|run| run.id).collect();
        assert_eq!(ids, [ID]);
    }

    #[test]
    fn load_run_skips_a_truncated_last_line() {
        let scratch = Scratch::new("load");
        let root = &scratch.0;
        let (one, two, three) = (line(&step(0)), line(&step(1)), line(&step(2)));
        let mut cut = format!("{one}\n{two}\n").into_bytes();
        cut.extend_from_slice(&three.as_bytes()[..three.len() / 2]);

        save_run(root, ID, &cut);
        let (manifest, steps) = load_run(root, ID).unwrap();
        assert_eq!(manifest.id, ID);
        assert_eq!(steps, [step(0), step(1)]);

        cut.push(b'\n');
        save_run(root, ID, &cut);
        assert_eq!(load_run(root, ID).unwrap().1.len(), 2, "with or without its newline");

        let quote = three.find('“').unwrap();
        let mut mid_character = format!("{one}\n").into_bytes();
        mid_character.extend_from_slice(&three.as_bytes()[..quote + 1]);
        save_run(root, ID, &mid_character);
        assert_eq!(load_run(root, ID).unwrap().1, [step(0)], "cut inside a multi-byte character");

        save_run(root, ID, format!("{one}\n\n{two}\n\n").as_bytes());
        assert_eq!(load_run(root, ID).unwrap().1.len(), 2, "blank lines are nothing");
    }

    #[test]
    fn load_run_names_a_last_line_of_the_wrong_shape() {
        let scratch = Scratch::new("load-shape");
        let root = &scratch.0;
        save_run(root, ID, format!("{}\n{{\"seq\":\"one\"}}\n", line(&step(0))).as_bytes());
        let err = load_run(root, ID).unwrap_err();
        assert!(err.contains("line 2"), "complete JSON isn't a line cut short: {err}");
    }

    #[test]
    fn run_files_past_their_limit_or_not_files_are_not_read() {
        let scratch = Scratch::new("limit");
        let path = scratch.0.join("summary.json");
        fs::write(&path, b"{}{}").unwrap();
        assert_eq!(read_run_file(&path, 4).unwrap(), b"{}{}");
        assert_eq!(read_run_file(&path, 3).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(read_run_file(&scratch.0.join("missing.json"), 4).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(read_run_file(&scratch.0, 4).unwrap_err().kind(), io::ErrorKind::InvalidInput, "a folder");
    }

    #[cfg(unix)]
    #[test]
    fn runs_are_read_from_plain_files_only() {
        use std::os::unix::fs::symlink;
        use std::time::Duration;

        let scratch = Scratch::new("plain-files");
        let root = scratch.0.join("runs");
        save_summary(&root, ID);
        let outside = "20261231-090000-outside-0001";
        save_run(&scratch.0, outside, b"");
        save_summary(&scratch.0, outside);
        let linked = "20261231-110000-linked-0002";
        fs::create_dir_all(root.join(linked)).unwrap();
        for file in ["summary.json", "run.json", "steps.jsonl"] {
            symlink(scratch.0.join(outside).join(file), root.join(linked).join(file)).unwrap();
        }
        // Opening a FIFO blocks until something opens it to write.
        let piped = "20261231-120000-piped-0003";
        save_run(&root, piped, b"");
        fs::remove_file(root.join(piped).join("steps.jsonl")).unwrap();
        for file in ["summary.json", "steps.jsonl"] {
            let made = std::process::Command::new("mkfifo").arg(root.join(piped).join(file)).status().unwrap();
            assert!(made.success(), "mkfifo {file}");
        }

        let (sender, receiver) = std::sync::mpsc::channel();
        let reading = root.clone();
        std::thread::spawn(move || {
            let ids: Vec<String> = list_runs(&reading, 10).into_iter().map(|run| run.id).collect();
            let _ = sender.send((ids, load_run(&reading, piped)));
        });
        let (ids, piped_run) = receiver.recv_timeout(Duration::from_secs(10)).expect("nothing waits on a FIFO");
        assert_eq!(ids, [ID]);
        let err = piped_run.unwrap_err();
        assert!(err.contains("steps.jsonl: not a plain file"), "{err}");
        let err = load_run(&root, linked).unwrap_err();
        assert!(err.contains("run.json: not a plain file"), "{err}");
    }

    #[test]
    fn load_run_names_a_bad_line_before_the_last() {
        let scratch = Scratch::new("load-bad");
        let root = &scratch.0;
        let (one, two) = (line(&step(0)), line(&step(1)));
        save_run(root, ID, format!("{one}\n{{\"seq\":\n{two}\n").as_bytes());
        let err = load_run(root, ID).unwrap_err();
        assert!(err.contains("line 2"), "{err}");
        assert!(err.contains("steps.jsonl"), "{err}");
    }

    #[test]
    fn load_run_wants_a_run_id_and_a_manifest() {
        let scratch = Scratch::new("load-id");
        let root = scratch.0.join("runs");
        save_run(&scratch.0, "20261231-101500-outside-0001", b"");
        assert!(load_run(&root, "../20261231-101500-outside-0001").is_err());
        assert!(load_run(&root, ID).unwrap_err().contains("run.json"));

        fs::create_dir_all(root.join(ID)).unwrap();
        fs::write(root.join(ID).join("run.json"), b"{}").unwrap();
        assert!(load_run(&root, ID).unwrap_err().contains("run.json"), "a manifest missing its fields");

        fs::write(root.join(ID).join("run.json"), serde_json::to_vec(&manifest(ID)).unwrap()).unwrap();
        assert!(load_run(&root, ID).unwrap().1.is_empty(), "no steps written yet");
    }

    /// A run folder with every kind of file the server hands out.
    fn served_root(scratch: &Scratch) -> PathBuf {
        let root = scratch.0.join("runs");
        let run = root.join(ID);
        fs::create_dir_all(run.join("shots")).unwrap();
        for file in ["report.html", "summary.json", "steps.jsonl", "junit.xml", "run.json", "notes.txt"] {
            fs::write(run.join(file), b"x").unwrap();
        }
        fs::write(run.join("shots").join("step-003-p1.png"), b"png").unwrap();
        fs::write(run.join("shots").join(format!("{}.png", "x".repeat(96))), b"png").unwrap();
        fs::write(run.join("shots").join(format!("{}.png", "x".repeat(97))), b"png").unwrap();
        fs::create_dir_all(run.join("folder.json")).unwrap();
        fs::write(scratch.0.join("secret.json"), b"not a run file").unwrap();
        root
    }

    #[test]
    fn served_paths_resolve_the_two_shapes_with_their_types() {
        let scratch = Scratch::new("serve");
        let root = served_root(&scratch);
        let run = root.join(ID);
        let served = |path: &str| resolve_served_path(&root, path);
        assert_eq!(served(&format!("{ID}/report.html")), Some((run.join("report.html"), "text/html; charset=utf-8")));
        assert_eq!(served(&format!("{ID}/summary.json")), Some((run.join("summary.json"), "application/json")));
        assert_eq!(served(&format!("{ID}/run.json")), Some((run.join("run.json"), "application/json")));
        assert_eq!(served(&format!("{ID}/steps.jsonl")), Some((run.join("steps.jsonl"), "application/x-ndjson")));
        assert_eq!(served(&format!("{ID}/junit.xml")), Some((run.join("junit.xml"), "application/xml")));
        assert_eq!(
            served(&format!("{ID}/shots/step-003-p1.png")),
            Some((run.join("shots").join("step-003-p1.png"), "image/png"))
        );
        let longest = format!("{}.png", "x".repeat(96));
        assert_eq!(served(&format!("{ID}/shots/{longest}")), Some((run.join("shots").join(&longest), "image/png")));
    }

    #[test]
    fn served_paths_refuse_every_way_out_of_the_run() {
        let scratch = Scratch::new("serve-refuse");
        let root = served_root(&scratch);
        let refused = [
            "%2e%2e/%2e%2e/secret.json".to_string(),
            format!("{ID}/..%2Fsecret.json"),
            format!("{ID}%5Creport.html"),
            format!("{ID}/report%2Ehtml"),
            format!("{ID}//report.html"),
            format!("/{ID}/report.html"),
            format!("{ID}/report.html/"),
            "20261231.101500/report.html".to_string(),
            ".tinker/report.html".to_string(),
            "../secret.json".to_string(),
            format!("../runs/{ID}/report.html"),
            format!("{ID}/../{ID}/report.html"),
            format!("{ID}/./report.html"),
            format!("{ID}/shots/../report.html"),
            format!("{ID}/shots/./step-003-p1.png"),
            format!("{ID}\\report.html"),
            format!("{ID}/shots\\step-003-p1.png"),
            format!("{ID}/C:report.html"),
            "C:/runs/report.html".to_string(),
            format!("{ID}/report.html:stream"),
            format!("{ID}/.report.html"),
            format!("{ID}/notes.txt"),
            format!("{ID}/report.HTML"),
            format!("{ID}/report"),
            format!("{ID}/missing.json"),
            format!("{ID}/folder.json"),
            format!("{ID}/shots"),
            format!("{ID}/other/step-003-p1.png"),
            format!("{ID}/shots/deeper/step-003-p1.png"),
            format!("{ID}/report.html?x=1"),
            format!("{ID}/re port.html"),
            format!("{ID}/shots/{}.png", "x".repeat(97)),
            format!("{ID}/nul.json"),
            format!("{ID}/shots/COM1.png"),
            "CON/report.html".to_string(),
            ID.to_string(),
            String::new(),
        ];
        for path in &refused {
            assert_eq!(resolve_served_path(&root, path), None, "{path:?} is refused");
        }
    }

    #[cfg(unix)]
    #[test]
    fn served_paths_refuse_symlinks_out_of_the_root() {
        use std::os::unix::fs::symlink;
        let scratch = Scratch::new("serve-links");
        let root = served_root(&scratch);
        let run = root.join(ID);
        symlink(scratch.0.join("secret.json"), run.join("leak.json")).unwrap();
        symlink(scratch.0.join("secret.json"), run.join("shots").join("leak.png")).unwrap();
        symlink(run.join("report.html"), run.join("alias.html")).unwrap();

        let elsewhere = scratch.0.join("elsewhere");
        fs::create_dir_all(elsewhere.join("shots")).unwrap();
        fs::write(elsewhere.join("report.html"), b"x").unwrap();
        fs::write(elsewhere.join("shots").join("step-001-p1.png"), b"x").unwrap();
        symlink(&elsewhere, root.join("20261231-120000-linked-0001")).unwrap();

        let other = root.join("20261231-130000-default-0002");
        fs::create_dir_all(&other).unwrap();
        symlink(elsewhere.join("shots"), other.join("shots")).unwrap();

        for path in [
            format!("{ID}/leak.json"),
            format!("{ID}/shots/leak.png"),
            format!("{ID}/alias.html"),
            "20261231-120000-linked-0001/report.html".to_string(),
            "20261231-120000-linked-0001/shots/step-001-p1.png".to_string(),
            "20261231-130000-default-0002/shots/step-001-p1.png".to_string(),
        ] {
            assert_eq!(resolve_served_path(&root, &path), None, "{path:?} is refused");
        }

        fs::write(run.join("nul.json"), b"x").unwrap();
        assert_eq!(resolve_served_path(&root, &format!("{ID}/nul.json")), None, "device names, even where they're files");
    }
}
