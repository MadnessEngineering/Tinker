//! Compare runs' data: what a run records, what its checks find and what its
//! report shows. Plain serde data shared by the engine (UI thread), the writer
//! thread, the checks, the report and replay, so each can be built and tested
//! on its own.
//!
//! Nothing here may carry a secret: values typed into password, one-time-code
//! and card fields are dropped before an `Action` is built, URLs keep query
//! keys but never their values, and API calls never have headers or bodies.

use serde::{Deserialize, Serialize};

/// A run's identity and setup: `run.json` in the run's folder, written at the
/// start and again at the finish.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunManifest {
    /// The folder's name, e.g. `20261231-101500-default-1a2b`.
    pub id: String,
    /// What the user called the run (the id when they didn't).
    pub name: String,
    /// RFC 3339, local time.
    pub started: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished: Option<String>,
    pub tinker_version: String,
    /// The Tinker profile it ran in (`Profile::label()`).
    pub profile: String,
    pub window: WindowInfo,
    pub panes: Vec<PaneInfo>,
    /// The expectations it ran with, copied in so the report stands alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec: Option<Spec>,
    /// The run whose steps this one is compared against, by id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<String>,
    pub mode: RunMode,
    pub state: RunState,
}

/// The window the panes were in, in logical points.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct WindowInfo {
    pub width: f64,
    pub height: f64,
    /// Backing scale (2 on Retina).
    pub scale: f64,
}

/// One pane of the run's split, left to right (top to bottom when stacked).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaneInfo {
    /// 0-based position in the split.
    pub index: usize,
    /// The user's name (fixture), else the jar's, else `Pane N`.
    pub label: String,
    /// The role the spec gives this user (`admin`, `viewer`...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// The tab's id in this Tinker run (changes every run: key baselines by `index` and `label`).
    pub tab: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jar: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixture: Option<String>,
    /// Where the pane was when the run started (redacted like every URL here).
    pub start_url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunMode {
    /// Recorded from someone (or an agent) driving the leading pane.
    Live,
    /// A saved run's actions played into every pane.
    Replay,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RunState {
    Running,
    Finished,
    /// Ended by something other than `stop`: the split ended, a pane closed,
    /// Tinker quit mid-run.
    Aborted { reason: String },
}

/// What kind of thing the user did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    /// A press and release (a click, double click, or a press held).
    Click,
    /// A press that moved before its release.
    Drag,
    /// A field's value (text typed, an option picked).
    Value,
    /// Enter, Escape or Tab.
    Key,
    /// The wheel over something that doesn't scroll.
    Wheel,
    /// A page or box scrolled.
    Scroll,
    /// The address bar (or `tinker ctl open`, the API) went somewhere.
    Navigate,
    Back,
    Forward,
    Reload,
    /// `tinker ctl compare checkpoint`: no action, just a snapshot.
    Checkpoint,
}

/// One thing the user did, as the leading pane reported it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Action {
    /// Milliseconds since the run started.
    pub at_ms: u64,
    /// The pane it was done in (the leader then).
    pub pane: usize,
    pub kind: ActionKind,
    /// For reports: `click button “Save”`, `type into input[name=email]`.
    pub label: String,
    /// The mirror event as mirror.js sent it, for replay, with secret values
    /// removed (`secret: true` marks a value that was dropped). Null for
    /// navigation and checkpoints.
    #[serde(default)]
    pub evt: serde_json::Value,
    /// Where a navigation went (redacted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// A step: what was done since the last snapshot, and every pane after it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepRecord {
    /// 0 is the snapshot taken when the run starts; actions start at 1.
    pub seq: u32,
    /// Milliseconds since the run started: first action, and when the last
    /// pane's snapshot was taken.
    pub started_ms: u64,
    pub snapped_ms: u64,
    pub actions: Vec<Action>,
    pub panes: Vec<PaneSnapshot>,
    pub findings: Vec<Finding>,
    pub verdict: Verdict,
    /// More actions arrived while the panes were settling, so they were
    /// folded into this step and the settle started over.
    #[serde(default)]
    pub merged: bool,
}

/// One pane after a step settled.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct PaneSnapshot {
    pub pane: usize,
    /// Redacted: origin, path and query keys (never values or fragments).
    pub url: String,
    pub title: String,
    pub settle: Settle,
    /// Visible controls, landmarks and headings, in document order.
    pub controls: Vec<Control>,
    /// The spec's regions, by name.
    #[serde(default)]
    pub regions: Vec<RegionValue>,
    /// API calls started since the last step (fetch and XHR, top document).
    #[serde(default)]
    pub api: Vec<ApiCall>,
    /// Console errors and uncaught exceptions since the last step.
    #[serde(default)]
    pub console: Vec<ConsoleError>,
    /// alert, confirm and prompt calls since the last step (WebKit answers
    /// them itself: OK, Cancel, Cancel).
    #[serde(default)]
    pub dialogs: Vec<Dialog>,
    /// The masked screenshot, relative to the run folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot: Option<String>,
    pub metrics: Metrics,
    /// How the step's actions landed here (followers only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landing: Option<Landing>,
    /// Why the pane has no snapshot this step (gone, crashed, timed out).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The page had more controls than its snapshot lists (the probe stops
    /// at its caps), so its controls aren't compared one by one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub controls_truncated: bool,
}

/// How a pane's wait for quiet went.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Settle {
    /// False: the deadline passed first (`reasons` says what was still busy).
    pub settled: bool,
    pub elapsed_ms: u64,
    #[serde(default)]
    pub reasons: Vec<String>,
    /// The page was hidden (window behind others, minimized): its timers run
    /// slow, so timings are rough.
    #[serde(default)]
    pub hidden: bool,
}

/// A visible control, landmark or heading, as role and accessible name.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Control {
    /// ARIA role, explicit or implicit: button, link, textbox, checkbox,
    /// radio, combobox, listbox, option, tab, menuitem, switch, slider,
    /// heading (with level: heading2), navigation, main, dialog, row,
    /// columnheader, img...
    pub role: String,
    /// Accessible name, whitespace collapsed, at most 120 characters.
    pub name: String,
    /// disabled, checked, mixed, expanded, collapsed, selected, pressed,
    /// required, readonly, invalid, current. Sorted.
    #[serde(default)]
    pub state: Vec<String>,
}

/// The text in one of the spec's regions.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RegionValue {
    pub name: String,
    /// None: no element matched the region's selector.
    pub text: Option<String>,
}

/// An API call (fetch or XHR) without headers or bodies.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ApiCall {
    pub method: String,
    pub origin: String,
    pub path: String,
    /// The path with ids, uuids, hashes and numbers collapsed to `:id`, for
    /// matching calls across users.
    pub template: String,
    /// Sorted, values dropped.
    #[serde(default)]
    pub query_keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    pub outcome: CallOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum CallOutcome {
    /// A response came (any status).
    #[default]
    Done,
    /// No response: network error, CORS, aborted.
    Failed { error: String },
    /// Still waiting when the pane was snapshotted.
    Pending,
    /// Its page went away before it finished.
    Abandoned,
}

/// A console error or uncaught exception.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ConsoleError {
    /// `console` (console.error), `exception` or `rejection`.
    pub kind: String,
    /// The message, at most 300 characters.
    pub text: String,
    /// The message with numbers, hex, uuids and URLs collapsed, for matching
    /// across panes.
    pub normalized: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Dialog {
    /// alert, confirm or prompt.
    pub kind: String,
    /// The message, at most 200 characters.
    pub text: String,
}

/// The pane's viewport and its screenshot's size.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Metrics {
    /// innerWidth and innerHeight, CSS px.
    pub css_width: f64,
    pub css_height: f64,
    pub dpr: f64,
    pub scroll_x: f64,
    pub scroll_y: f64,
    #[serde(default)]
    pub png_width: u32,
    #[serde(default)]
    pub png_height: u32,
}

/// How a step's actions landed in a follower.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Landing {
    pub sent: u32,
    pub landed: u32,
    /// The follower's notices for what it couldn't follow.
    #[serde(default)]
    pub missed: Vec<String>,
}

/// Which check found something.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Check {
    /// Panes ended up on different paths.
    Route,
    /// A control, landmark or heading in some panes and not others, or in a
    /// different state.
    Controls,
    /// An API endpoint called by some panes only, or answering differently.
    Api,
    /// Console errors in some panes only.
    Console,
    /// A spec region whose text should match (or differ) doesn't.
    Values,
    /// A dialog in some panes only.
    Dialogs,
    /// A pane didn't settle, or couldn't be snapshotted.
    Settle,
    /// Screenshots differ beyond the tolerance.
    Visual,
    /// A follower couldn't follow an action.
    Landing,
    /// Title differs.
    Title,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Worth showing, never a failure (timings, background calls).
    Info,
    /// Probably a difference worth a look.
    Warn,
    /// A difference that fails the step unless the spec allows it.
    Fail,
}

/// What a finding compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Against {
    /// The run's panes with each other.
    Panes,
    /// One pane with the same pane in the baseline run.
    Baseline,
}

/// Something a check found.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Finding {
    pub check: Check,
    pub severity: Severity,
    /// The panes it's about (indexes).
    pub panes: Vec<usize>,
    pub against: Against,
    /// One line for people: `Pane 2 (viewer) lacks button “Delete device”`.
    pub message: String,
    /// Stable and data-free where possible, for allowances, dedupe and
    /// comparing runs: `controls:lacks:button:delete device`.
    pub key: String,
    /// Check-specific detail (status per pane, pixel counts...).
    #[serde(default)]
    pub detail: serde_json::Value,
    /// The spec allowance that expects this difference (its id or `why`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_by: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Nothing differs.
    #[default]
    Same,
    /// Only differences the spec allows (or info).
    Expected,
    /// A warn or fail difference the spec doesn't allow.
    Unexpected,
    /// A pane couldn't be checked (gone, crashed, never settled).
    Error,
}

/// The run so far, for `summary.json`, `tinker ctl compare status` and the
/// control center: rewritten after every step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunSummary {
    pub manifest: RunManifest,
    pub steps: Vec<StepSummary>,
    pub counts: VerdictCounts,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepSummary {
    pub seq: u32,
    /// The step's actions' labels joined, or `start` / the checkpoint's label.
    pub label: String,
    pub verdict: Verdict,
    pub findings: usize,
    pub unexpected: usize,
    /// Each pane's thumbnail, relative to the run folder.
    pub thumbnails: Vec<Option<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct VerdictCounts {
    pub same: u32,
    pub expected: u32,
    pub unexpected: u32,
    pub error: u32,
}

impl VerdictCounts {
    pub fn add(&mut self, verdict: Verdict) {
        match verdict {
            Verdict::Same => self.same += 1,
            Verdict::Expected => self.expected += 1,
            Verdict::Unexpected => self.unexpected += 1,
            Verdict::Error => self.error += 1,
        }
    }
}

/// A rectangle to black out, in CSS px from the pane's viewport top-left.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct MaskRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

// ---------------------------------------------------------------------------
// The spec: what a run expects. A JSON file (`tinker ctl compare start --spec
// FILE`), every field optional.
// ---------------------------------------------------------------------------

/// Expectations for a run: who the panes are, what may differ, what to hide.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Spec {
    pub name: Option<String>,
    /// Where each user's pane starts (with `users`).
    pub url: Option<String>,
    /// One pane per user, left to right. With a `fixture`, the pane opens in
    /// a throwaway jar signed in from that cookie fixture (macOS 14+).
    pub users: Vec<SpecUser>,
    /// CSS selectors blacked out in saved screenshots and left out of visual
    /// diffs (names, avatars, clocks, live readings).
    pub masks: Vec<String>,
    /// Bits of text to compare across panes.
    pub regions: Vec<SpecRegion>,
    /// Differences that are expected (role-gated controls, per-org data).
    pub allow: Vec<Allowance>,
    /// API paths left out of the API check and of the settle wait (long
    /// polling, telemetry): substrings, or `/regex/`.
    pub ignore_requests: Vec<String>,
    pub visual: VisualSpec,
    pub settle: SettleSpec,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SpecUser {
    pub name: String,
    /// The cookie fixture to sign the pane in from (defaults to `name`).
    pub fixture: Option<String>,
    pub role: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SpecRegion {
    pub name: String,
    pub selector: String,
    pub expect: RegionExpect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegionExpect {
    /// Every pane shows the same text.
    #[default]
    Same,
    /// The panes show different text (per-org data must not leak).
    Differ,
    /// Recorded for the report only.
    Any,
}

/// One expected difference. Fields narrow it: an allowance matches a finding
/// when every field it sets matches.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Allowance {
    /// Shown in the report when it matches (else `why`, else its position).
    pub id: Option<String>,
    pub why: Option<String>,
    /// The panes it covers, by the spec user's role or name (none: any pane).
    pub role: Option<String>,
    pub user: Option<String>,
    /// The check it covers (none: any).
    pub check: Option<Check>,
    /// Controls these panes may lack: `role:name`, `role:/regex/`, or with
    /// `*` for any role. Names compare case-insensitively, whitespace
    /// collapsed, digits as `#`.
    pub lacks: Option<String>,
    /// Controls only these panes may have (same pattern).
    pub extra: Option<String>,
    /// API endpoints that may differ in these panes: `METHOD /path` with the
    /// path as a template or `/regex/`; `*` for any method.
    pub api: Option<String>,
    /// With `api`: the statuses those panes may get (any, when unset).
    pub status: Option<Vec<u16>>,
    /// A spec region (by name) these panes may show differently.
    pub region: Option<String>,
    /// A path (template or `/regex/`) these panes may be on instead.
    pub route: Option<String>,
    /// Escape hatch: a `/regex/` (or exact string) on the finding's key.
    pub key: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VisualSpec {
    /// Fraction of pixels (0-1) that may change before a pane fails.
    pub tolerance: f64,
    /// Per-pixel difference (0-1) below which a pixel counts as unchanged.
    pub threshold: f64,
    /// Diff panes against each other too (only meaningful when they are the
    /// same user on different builds); otherwise each pane is diffed against
    /// its own baseline only.
    pub cross_pane: bool,
}

impl Default for VisualSpec {
    fn default() -> Self {
        VisualSpec { tolerance: 0.01, threshold: 0.1, cross_pane: false }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SettleSpec {
    /// How long a pane must stay quiet (no requests, no DOM changes).
    pub quiet_ms: u64,
    /// When to give up waiting and snapshot anyway (the step then notes it).
    pub timeout_ms: u64,
}

impl Default for SettleSpec {
    fn default() -> Self {
        SettleSpec { quiet_ms: 500, timeout_ms: 10_000 }
    }
}

/// What the checks get to know about the panes besides their snapshots.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct StepContext {
    pub panes: Vec<PaneInfo>,
    /// The pane that led the step (0 for checkpoints and the start).
    pub leader: usize,
}

impl StepContext {
    /// `Pane 2 (viewer)`: 1-based, with the label when it isn't just the
    /// pane's number.
    pub fn pane_name(&self, index: usize) -> String {
        match self.panes.get(index) {
            Some(info) if !info.label.is_empty() && info.label != format!("Pane {}", index + 1) => {
                format!("Pane {} ({})", index + 1, info.label)
            }
            _ => format!("Pane {}", index + 1),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spec_parses_with_every_field_optional() {
        let spec: Spec = serde_json::from_str("{}").unwrap();
        assert_eq!(spec, Spec::default());
        assert_eq!(spec.settle.quiet_ms, 500);
        assert!(!spec.visual.cross_pane);
    }

    #[test]
    fn unknown_spec_fields_are_refused() {
        assert!(serde_json::from_str::<Spec>(r#"{"maks": []}"#).is_err());
    }

    #[test]
    fn run_state_and_outcome_round_trip_tagged() {
        let state = RunState::Aborted { reason: "split ended".into() };
        let json = serde_json::to_string(&state).unwrap();
        assert_eq!(json, r#"{"state":"aborted","reason":"split ended"}"#);
        assert_eq!(serde_json::from_str::<RunState>(&json).unwrap(), state);
        let failed = CallOutcome::Failed { error: "cors".into() };
        assert_eq!(serde_json::to_string(&failed).unwrap(), r#"{"outcome":"failed","error":"cors"}"#);
    }

    #[test]
    fn panes_are_named_by_number_and_label() {
        let pane = |index: usize, label: &str| PaneInfo {
            index, label: label.into(), role: None, tab: index, jar: None, fixture: None, start_url: String::new(),
        };
        let ctx = StepContext { panes: vec![pane(0, "admin"), pane(1, "Pane 2")], leader: 0 };
        assert_eq!(ctx.pane_name(0), "Pane 1 (admin)");
        assert_eq!(ctx.pane_name(1), "Pane 2");
        assert_eq!(ctx.pane_name(5), "Pane 6");
    }

    #[test]
    fn verdicts_count() {
        let mut counts = VerdictCounts::default();
        for v in [Verdict::Same, Verdict::Unexpected, Verdict::Unexpected, Verdict::Error] {
            counts.add(v);
        }
        assert_eq!(counts, VerdictCounts { same: 1, expected: 0, unexpected: 2, error: 1 });
    }
}
