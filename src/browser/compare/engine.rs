//! Compare runs on the UI thread: the shell around machine.rs. It feeds the
//! machine what happens (mirror events and replies, probes, page loads,
//! timers), carries out what the machine asks (probe a pane, screenshot it,
//! wake up later, write a finished step), and hands image and file work to
//! the run's writer thread, so the UI thread never waits on pixels or disk.
//!
//! The run's lock (`BrowserEngine::compare`) is a leaf: it's never held while
//! calling anything that takes another engine lock or touches a WebView.
//! Logs carry run ids, step numbers and counts, never URLs, labels or page
//! text (those stay in the run's own owner-only folder).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Instant;

use serde_json::{json, Value};
use tracing::{debug, error, info, warn};

use super::machine::{self, Assembled, Assembler, Effect, FinishedStep, Input, Machine, PaneOutcome};
use super::model::{
    Action, ActionKind, ApiCall, CallOutcome, ConsoleError, Landing, MaskRect, PaneInfo, PaneSnapshot, RunManifest, RunMode,
    RunState, Spec, SpecUser, StepContext, StepRecord, Verdict, VerdictCounts, WindowInfo,
};
use super::{checks, normalize, pixels, report, spec as specs, store};
use crate::browser::{BrowserEngine, TabCommand};

/// Thumbnails in the report are at most this wide.
const THUMB_WIDTH: u32 = 360;

/// How often probing panes are asked whether they've settled. The page has
/// its own timer, but a hidden window throttles it to seconds apart.
const POLL_MS: u64 = 150;

/// What the engine keeps about compare runs.
#[derive(Default)]
pub(crate) struct CompareState {
    run: Option<Run>,
    /// Panes being opened for a run that starts once they're all there.
    opening: Option<Opening>,
    /// The last run to finish (for `status` and `open`), or why the last
    /// start failed.
    last: Option<Value>,
}

/// A run's panes, opened one user at a time.
struct Opening {
    window: usize,
    url: String,
    spec: Spec,
    name: Option<String>,
    baseline: Option<String>,
    users: Vec<SpecUser>,
    opened: Vec<(usize, Option<String>)>,
}

/// A run in progress.
pub(crate) struct Run {
    id: String,
    dir: PathBuf,
    window: usize,
    /// Pane index → tab id.
    tabs: Vec<usize>,
    manifest: RunManifest,
    spec: Spec,
    started: Instant,
    machine: Machine,
    assembler: Assembler,
    collector: Collector,
    /// Each pane's answered probe: its id, mask rectangles and CSS width,
    /// kept until its screenshot comes.
    probed: HashMap<usize, (u64, Vec<MaskRect>, f64)>,
    /// How the current step's actions landed in each follower.
    landing: HashMap<usize, Landing>,
    /// The mirror replies counted in `landing` (hover moves aren't: a
    /// follower missing a hover isn't a step gone wrong).
    counted: HashSet<u64>,
    writer: Sender<WriterMsg>,
    /// Wake-ups asked for (ms since the start), and the one a timer is set for.
    wakes: BTreeSet<u64>,
    timer_at: Option<u64>,
    counts: VerdictCounts,
    steps_done: u32,
    notes: Vec<String>,
    stopping: bool,
}

impl Run {
    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn pane_of(&self, tab: usize) -> Option<usize> {
        self.tabs.iter().position(|t| *t == tab)
    }

    fn report_path(&self) -> PathBuf {
        self.dir.join("report.html")
    }

    fn status(&self, state: &str) -> Value {
        json!({
            "state": state,
            "id": self.id,
            "name": self.manifest.name,
            "folder": self.dir,
            "report": self.report_path(),
            "url": super::super::newtab::runs_url(&self.id),
            "window": self.window,
            "panes": self.manifest.panes.iter().map(|p| json!({ "index": p.index, "label": p.label, "role": p.role, "tab": p.tab, "jar": p.jar })).collect::<Vec<_>>(),
            "steps": self.steps_done,
            "step": self.machine.current_seq(),
            "settling": self.machine.settling(),
            "counts": self.counts,
            "notes": self.notes,
            "baseline": self.manifest.baseline,
            "mode": self.manifest.mode,
        })
    }

    /// Feed actions that finished together: the step settles once, after
    /// the last (`sent`: the mirror replies owed for it).
    fn feed_batch(&mut self, now: u64, actions: Vec<Action>, sent: &[(usize, u64)], expect_load: bool) -> Vec<Effect> {
        let count = actions.len();
        let mut fx = Vec::new();
        for (i, action) in actions.into_iter().enumerate() {
            fx.extend(if i + 1 == count {
                self.machine.on(now, Input::Action { action, sent: sent.to_vec(), expect_load })
            } else {
                self.machine.on(now, Input::Also { action })
            });
        }
        fx
    }

    /// The settle probe's options for compare.js.
    fn probe_options(&self) -> Value {
        json!({
            "quiet_ms": self.spec.settle.quiet_ms,
            "max_ms": self.spec.settle.timeout_ms,
            "grace_ms": 150,
            "ignore": self.spec.ignore_requests,
            "masks": self.spec.masks,
            "regions": self.spec.regions.iter().map(|r| json!({ "name": r.name, "selector": r.selector })).collect::<Vec<_>>(),
        })
    }
}

// ---------------------------------------------------------------------------
// API calls and console errors, per pane and step
// ---------------------------------------------------------------------------

/// Each pane's API calls and console errors since its step opened. A call
/// belongs to the step it started in; anything that happens between a pane's
/// snapshot and the next step (background polling) isn't kept.
#[derive(Debug, Default)]
pub(crate) struct Collector {
    panes: Vec<PaneLog>,
}

#[derive(Debug, Default)]
struct PaneLog {
    open: bool,
    /// Calls started in this window and not answered yet, by the page's id.
    pending: HashMap<String, (ApiCall, u64)>,
    calls: Vec<ApiCall>,
    console: Vec<ConsoleError>,
}

/// The most calls and console errors kept per pane and step.
const MAX_CALLS: usize = 500;
const MAX_CONSOLE: usize = 100;

impl Collector {
    pub(crate) fn new(panes: usize) -> Self {
        Collector { panes: (0..panes).map(|_| PaneLog::default()).collect() }
    }

    /// A step opened (or more was done in it): every pane listens.
    pub(crate) fn open_all(&mut self) {
        for log in &mut self.panes {
            log.open = true;
        }
    }

    /// Pane `pane` was snapshotted: what follows isn't this step's.
    pub(crate) fn close(&mut self, pane: usize) {
        if let Some(log) = self.panes.get_mut(pane) {
            log.open = false;
        }
    }

    /// A page message (content_init.js) from pane `pane` at `now_ms`.
    pub(crate) fn on_ipc(&mut self, pane: usize, now_ms: u64, data: &Value) {
        let Some(log) = self.panes.get_mut(pane) else { return };
        let id = data["id"].as_str().map(str::to_string).or_else(|| data["id"].as_u64().map(|n| n.to_string()));
        match data["type"].as_str().unwrap_or("") {
            "netRequest" if log.open => {
                let (Some(id), Some(url)) = (id, data["url"].as_str()) else { return };
                if log.pending.len() + log.calls.len() >= MAX_CALLS {
                    return;
                }
                let (origin, path, query_keys) = normalize::split_url(url);
                let call = ApiCall {
                    method: normalize::truncate_chars(data["method"].as_str().unwrap_or("GET"), 10).to_uppercase(),
                    template: normalize::path_template(&path),
                    origin,
                    path: normalize::truncate_chars(&path, 300),
                    query_keys,
                    status: None,
                    outcome: CallOutcome::Pending,
                    duration_ms: None,
                    size: None,
                };
                log.pending.insert(id, (call, now_ms));
            }
            "netResponse" => {
                let Some((mut call, started)) = id.and_then(|id| log.pending.remove(&id)) else { return };
                call.status = data["status"].as_u64().and_then(|s| u16::try_from(s).ok());
                call.outcome = CallOutcome::Done;
                call.duration_ms = Some(now_ms.saturating_sub(started));
                call.size = data["size"].as_u64().filter(|s| *s > 0);
                log.calls.push(call);
            }
            "netFailed" => {
                let Some((mut call, started)) = id.and_then(|id| log.pending.remove(&id)) else { return };
                call.outcome = CallOutcome::Failed { error: normalize::truncate_chars(data["error"].as_str().unwrap_or("failed"), 120) };
                call.duration_ms = Some(now_ms.saturating_sub(started));
                log.calls.push(call);
            }
            "console" if log.open && data["level"] == "error" => {
                if log.console.len() < MAX_CONSOLE {
                    let text = data["message"].as_str().unwrap_or("");
                    log.console.push(ConsoleError { kind: "console".into(), text: normalize::truncate_chars(text, 300), normalized: normalize::normalize_message(text) });
                }
            }
            "jsError" if log.open => {
                if log.console.len() < MAX_CONSOLE {
                    let text = data["message"].as_str().unwrap_or("");
                    let kind = if data["errorType"] == "UnhandledRejection" { "rejection" } else { "exception" };
                    log.console.push(ConsoleError { kind: kind.into(), text: normalize::truncate_chars(text, 300), normalized: normalize::normalize_message(text) });
                }
            }
            _ => {}
        }
    }

    /// Pane `pane`'s page went away: calls it had going won't finish.
    pub(crate) fn page_replaced(&mut self, pane: usize) {
        let Some(log) = self.panes.get_mut(pane) else { return };
        for (_, (mut call, _)) in log.pending.drain() {
            call.outcome = CallOutcome::Abandoned;
            log.calls.push(call);
        }
    }

    /// Pane `pane`'s calls and console errors for the step just finished
    /// (calls still going are Pending), leaving it empty for the next.
    pub(crate) fn take(&mut self, pane: usize) -> (Vec<ApiCall>, Vec<ConsoleError>) {
        let Some(log) = self.panes.get_mut(pane) else { return (Vec::new(), Vec::new()) };
        let mut calls = std::mem::take(&mut log.calls);
        calls.extend(log.pending.drain().map(|(_, (call, _))| call));
        (calls, std::mem::take(&mut log.console))
    }
}

// ---------------------------------------------------------------------------
// The writer thread
// ---------------------------------------------------------------------------

pub(crate) enum WriterMsg {
    /// A pane's raw screenshot (masked before anything is written).
    Shot { seq: u32, pane: usize, png: Vec<u8>, masks: Vec<MaskRect>, css_width: f64 },
    /// A finished step, without screenshots or findings yet.
    Step { record: StepRecord, ctx: StepContext },
    /// The run is over.
    Finish { manifest: RunManifest },
}

struct ShotFile {
    name: String,
    png: Vec<u8>,
    width: u32,
    height: u32,
}

struct Writer {
    dir: PathBuf,
    manifest: RunManifest,
    spec: Spec,
    baseline: Option<(PathBuf, Vec<StepRecord>)>,
    steps: Vec<StepRecord>,
    shots: HashMap<(u32, usize), ShotFile>,
    notify: Option<Sender<TabCommand>>,
}

impl Writer {
    fn run(mut self, rx: Receiver<WriterMsg>) {
        self.write_manifest();
        self.write_summary();
        for msg in rx {
            match msg {
                WriterMsg::Shot { seq, pane, png, masks, css_width } => self.shot(seq, pane, &png, &masks, css_width),
                WriterMsg::Step { record, ctx } => self.step(record, ctx),
                WriterMsg::Finish { manifest } => {
                    self.manifest = manifest;
                    self.write_manifest();
                    self.write_summary();
                    let summary = report::summarize(&self.manifest, &self.steps);
                    if let Err(e) = store::write_atomic(&self.dir.join("junit.xml"), report::render_junit(&summary, &self.steps).as_bytes()) {
                        warn!("Compare run {}: couldn't write junit.xml: {}", self.manifest.id, e);
                    }
                    info!("Compare run {} written: {} steps", self.manifest.id, self.steps.len());
                    if let Some(ref notify) = self.notify {
                        let _ = notify.send(TabCommand::CompareWritten { run: self.manifest.id.clone(), steps: self.steps.len() as u32, counts: summary.counts });
                    }
                    return;
                }
            }
        }
    }

    fn write_manifest(&self) {
        match serde_json::to_vec_pretty(&self.manifest) {
            Ok(json) => {
                if let Err(e) = store::write_atomic(&self.dir.join("run.json"), &json) {
                    warn!("Compare run {}: couldn't write run.json: {}", self.manifest.id, e);
                }
            }
            Err(e) => error!("Compare run {}: run.json: {}", self.manifest.id, e),
        }
    }

    fn write_summary(&self) {
        let summary = report::summarize(&self.manifest, &self.steps);
        if let Ok(json) = serde_json::to_vec_pretty(&summary) {
            if let Err(e) = store::write_atomic(&self.dir.join("summary.json"), &json) {
                warn!("Compare run {}: couldn't write summary.json: {}", self.manifest.id, e);
            }
        }
        if let Err(e) = store::write_atomic(&self.dir.join("report.html"), report::render_html(&summary, &self.steps).as_bytes()) {
            warn!("Compare run {}: couldn't write report.html: {}", self.manifest.id, e);
        }
    }

    fn shot(&mut self, seq: u32, pane: usize, png: &[u8], masks: &[MaskRect], css_width: f64) {
        let width = image::load_from_memory(png).map(|img| img.width()).unwrap_or(0);
        let scale = if css_width > 0.0 && width > 0 { width as f64 / css_width } else { 1.0 };
        let masked = match pixels::mask_png(png, masks, scale) {
            Ok(masked) => masked,
            Err(e) => {
                warn!("Compare run {}: step {} pane {} screenshot unusable: {}", self.manifest.id, seq, pane + 1, e);
                return;
            }
        };
        let (name, thumb, _) = store::shot_names(seq, pane);
        if let Err(e) = store::write_atomic(&self.dir.join(&name), &masked.png) {
            warn!("Compare run {}: couldn't write a screenshot: {}", self.manifest.id, e);
            return;
        }
        match pixels::thumbnail(&masked.png, THUMB_WIDTH) {
            Ok(small) => {
                let _ = store::write_atomic(&self.dir.join(&thumb), &small);
            }
            Err(e) => warn!("Compare run {}: thumbnail: {}", self.manifest.id, e),
        }
        self.shots.insert((seq, pane), ShotFile { name, png: masked.png, width: masked.width, height: masked.height });
    }

    fn diff(&self, a: &[u8], b: &[u8], name: &str) -> Option<(pixels::DiffReport, Option<String>)> {
        let opts = pixels::DiffOptions { threshold: self.spec.visual.threshold, ..pixels::DiffOptions::default() };
        let report = pixels::diff_png(a, b, &opts).ok()?;
        let file = report.diff_png.as_ref().and_then(|png| store::write_atomic(&self.dir.join(name), png).ok().map(|_| name.to_string()));
        Some((report, file))
    }

    fn step(&mut self, mut record: StepRecord, ctx: StepContext) {
        let seq = record.seq;
        for pane in &mut record.panes {
            if let Some(shot) = self.shots.get(&(seq, pane.pane)) {
                pane.screenshot = Some(shot.name.clone());
                pane.metrics.png_width = shot.width;
                pane.metrics.png_height = shot.height;
            }
        }
        let mut findings = checks::compare_panes(&ctx, &record.panes, &self.spec);

        if self.spec.visual.cross_pane {
            let reference = ctx.leader;
            if let Some(reference_shot) = self.shots.get(&(seq, reference)) {
                for pane in record.panes.iter().filter(|p| p.pane != reference && p.error.is_none()) {
                    let Some(shot) = self.shots.get(&(seq, pane.pane)) else { continue };
                    let (_, _, diff_name) = store::shot_names(seq, pane.pane);
                    let name = diff_name.replace("-diff.png", "-pane-diff.png");
                    if let Some((diff, file)) = self.diff(&reference_shot.png, &shot.png, &name) {
                        findings.extend(checks::visual_finding(&ctx, pane.pane, Some(reference), &diff, file.as_deref(), &self.spec));
                    }
                }
            }
        }

        if let Some((base_dir, base_steps)) = self.baseline.as_ref() {
            if let Some(then) = base_steps.iter().find(|s| s.seq == seq) {
                for now in &record.panes {
                    let Some(then_pane) = then.panes.iter().find(|p| p.pane == now.pane) else { continue };
                    findings.extend(checks::compare_baseline(&ctx, now, then_pane, &self.spec));
                    let (Some(shot), Some(then_shot)) = (self.shots.get(&(seq, now.pane)), then_pane.screenshot.as_ref()) else { continue };
                    let Ok(then_png) = std::fs::read(base_dir.join(then_shot)) else { continue };
                    let (_, _, diff_name) = store::shot_names(seq, now.pane);
                    if let Some((diff, file)) = self.diff(&then_png, &shot.png, &diff_name) {
                        findings.extend(checks::visual_finding(&ctx, now.pane, None, &diff, file.as_deref(), &self.spec));
                    }
                }
            }
        }

        specs::apply_allowances(&mut findings, &ctx, &self.spec);
        record.verdict = specs::verdict(&findings);
        record.findings = findings;
        match serde_json::to_string(&record) {
            Ok(line) => {
                if let Err(e) = store::append_line(&self.dir.join("steps.jsonl"), &line) {
                    warn!("Compare run {}: couldn't append step {}: {}", self.manifest.id, seq, e);
                }
            }
            Err(e) => error!("Compare run {}: step {}: {}", self.manifest.id, seq, e),
        }
        let unexpected: Vec<String> = record
            .findings
            .iter()
            .filter(|f| f.allowed_by.is_none() && f.severity != super::model::Severity::Info)
            .map(|f| f.message.clone())
            .take(3)
            .collect();
        let verdict = record.verdict;
        self.steps.push(record);
        self.shots.retain(|(s, _), _| *s != seq);
        self.write_summary();
        debug!("Compare run {}: step {} written ({:?})", self.manifest.id, seq, verdict);
        if let Some(ref notify) = self.notify {
            let _ = notify.send(TabCommand::CompareStepDone { run: self.manifest.id.clone(), seq, verdict, notes: unexpected });
        }
    }
}

/// A run's folder name suffix: the clock's low bits (two runs started in the
/// same second still differ; claim_run_dir bumps it on a clash anyway).
fn suffix() -> u16 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| (d.subsec_nanos() >> 8) as u16).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// The engine side
// ---------------------------------------------------------------------------

impl BrowserEngine {
    /// Compare runs for the API (`/api/compare`, `tinker ctl compare`, MCP):
    /// `{op: start|checkpoint|stop|status|list, ...}`. Answers at once (the
    /// API waits 10 s at most); a run reports progress through `status`.
    pub(crate) fn compare_request(&mut self, request: &Value) -> Result<Value, String> {
        match request["op"].as_str().unwrap_or("status") {
            "start" => self.compare_start(request),
            "checkpoint" => self.compare_checkpoint(request["label"].as_str().unwrap_or("checkpoint")),
            "stop" => Ok(self.compare_stop()),
            "status" => Ok(self.compare_status()),
            "list" => {
                let limit = request["limit"].as_u64().unwrap_or(10).clamp(1, 100) as usize;
                Ok(json!(self.compare_runs(limit)))
            }
            "report" => self.compare_report(request["id"].as_str()),
            "open" => self.compare_open(request["id"].as_str()),
            other => Err(format!("compare takes start, checkpoint, stop, status, list, report or open, not {other:?}")),
        }
    }

    /// May this profile see a run made by profile `owner`? Its own, or any
    /// when it's an admin: runs hold screenshots of signed-in pages, and
    /// profiles keep their sign-ins apart.
    fn compare_may_see(&self, owner: &str) -> bool {
        owner == self.profile.label() || self.settings.lock().is_ok_and(|s| s.cookies.is_admin(&self.profile))
    }

    /// The newest `limit` runs this profile may see.
    fn compare_runs(&self, limit: usize) -> Vec<store::RunListing> {
        // Read past runs other profiles made, up to a point.
        store::list_runs(&store::runs_dir(), limit.saturating_mul(4).min(400))
            .into_iter()
            .filter(|r| self.compare_may_see(&r.summary.manifest.profile))
            .take(limit)
            .collect()
    }

    /// Run `id` (or the newest), if this profile may see it.
    fn compare_find(&self, id: Option<&str>) -> Result<(RunManifest, Vec<StepRecord>), String> {
        let id = match id {
            Some(id) if store::valid_run_id(id) => id.to_string(),
            Some(id) => return Err(format!("{id:?} isn't a run id (see compare list)")),
            None => self.compare_runs(1).into_iter().next().map(|r| r.id).ok_or("there are no runs yet")?,
        };
        let (manifest, steps) = store::load_run(&store::runs_dir(), &id)?;
        if !self.compare_may_see(&manifest.profile) {
            return Err(format!("no run {id}"));
        }
        Ok((manifest, steps))
    }

    /// A run's summary, with what each step found unexpected.
    fn compare_report(&self, id: Option<&str>) -> Result<Value, String> {
        let (manifest, steps) = self.compare_find(id)?;
        let summary = report::summarize(&manifest, &steps);
        let unexpected: Vec<Value> = steps
            .iter()
            .filter(|s| matches!(s.verdict, Verdict::Unexpected | Verdict::Error))
            .map(|s| {
                let label = summary.steps.iter().find(|t| t.seq == s.seq).map(|t| t.label.clone()).unwrap_or_default();
                let messages: Vec<&str> = s
                    .findings
                    .iter()
                    .filter(|f| f.allowed_by.is_none() && f.severity != super::model::Severity::Info)
                    .map(|f| f.message.as_str())
                    .collect();
                json!({ "seq": s.seq, "label": label, "verdict": s.verdict, "messages": messages })
            })
            .collect();
        let dir = store::runs_dir().join(&manifest.id);
        Ok(json!({
            "id": manifest.id,
            "folder": dir,
            "report": dir.join("report.html"),
            "url": super::super::newtab::runs_url(&manifest.id),
            "summary": summary,
            "unexpected": unexpected,
        }))
    }

    /// Open a run's report in a new tab.
    fn compare_open(&mut self, id: Option<&str>) -> Result<Value, String> {
        let (manifest, _) = self.compare_find(id)?;
        let url = super::super::newtab::runs_url(&manifest.id);
        let tab = self.create_tab_full(&url, None, None).map_err(|e| e.to_string())?;
        Ok(json!({ "id": manifest.id, "url": url, "tab": tab }))
    }

    fn compare_status(&self) -> Value {
        let Ok(state) = self.compare.lock() else { return json!({ "state": "unknown" }) };
        if let Some(run) = state.run.as_ref() {
            return run.status(if run.stopping { "stopping" } else { "running" });
        }
        if let Some(opening) = state.opening.as_ref() {
            return json!({ "state": "opening", "users": opening.users.iter().map(|u| &u.name).collect::<Vec<_>>(), "opened": opening.opened.len() });
        }
        match state.last.clone() {
            Some(mut last) => {
                if let Some(map) = last.as_object_mut() {
                    map.insert("state".into(), json!("idle"));
                }
                last
            }
            None => json!({ "state": "idle" }),
        }
    }

    fn compare_start(&mut self, request: &Value) -> Result<Value, String> {
        {
            let state = self.compare.lock().map_err(|_| "compare state is unavailable".to_string())?;
            if let Some(run) = state.run.as_ref() {
                return Err(format!("run {} is still going: stop it first", run.id));
            }
            if state.opening.is_some() {
                return Err("a run's panes are still opening".to_string());
            }
        }
        let mut spec = match request.get("spec") {
            Some(Value::Null) | None => Spec::default(),
            Some(value) => serde_json::from_value::<Spec>(value.clone()).map_err(|e| format!("spec: {e}"))?,
        };
        if let Some(users) = request["users"].as_array() {
            spec.users = users.iter().filter_map(|u| u.as_str()).map(|name| SpecUser { name: name.to_string(), fixture: None, role: None }).collect();
        }
        if let Some(url) = request["url"].as_str() {
            spec.url = Some(url.to_string());
        }
        specs::validate(&spec)?;
        // As split and mirror do: the window named becomes the focused one,
        // which mirroring works in.
        let window = match request["window"].as_u64() {
            Some(w) => {
                let w = w as usize;
                if !self.tabs.lock().map(|mut t| t.set_focused(w)).unwrap_or(false) {
                    return Err(format!("there's no window {w}"));
                }
                w
            }
            None => self.focused_window(),
        };
        let name = request["name"].as_str().map(str::to_string).or_else(|| spec.name.clone());
        let baseline = request["baseline"].as_str().map(str::to_string);
        if let Some(ref id) = baseline {
            self.compare_find(Some(id)).map_err(|e| format!("baseline: {e}"))?;
        }

        // Users and a page: a pane is opened for each user. Users alone name
        // the panes of the split on screen, in order.
        if let (false, Some(url)) = (spec.users.is_empty(), spec.url.clone()) {
            if !(2..=super::super::tabs::MAX_SPLIT_PANES).contains(&spec.users.len()) {
                return Err(format!("a run has 2 or 3 users, not {}", spec.users.len()));
            }
            if !super::super::cookies::profiles_supported() {
                return Err("signing panes in from fixtures needs macOS 14 or later".to_string());
            }
            let users = spec.users.clone();
            if let Ok(mut state) = self.compare.lock() {
                state.opening = Some(Opening { window, url, spec, name, baseline, users: users.clone(), opened: Vec::new() });
            }
            self.compare_open_next();
            return Ok(json!({ "state": "opening", "users": users.iter().map(|u| &u.name).collect::<Vec<_>>() }));
        }

        let (tabs, jars) = self.tabs.lock().map_err(|_| "tabs are unavailable".to_string()).and_then(|t| {
            let split = t.showing_split(window).ok_or("there's no split on screen to compare: split two or three tabs first (or give users and a url)")?;
            let jars = split.tabs.iter().map(|id| t.get_tab(*id).and_then(|tab| tab.jar.clone())).collect::<Vec<_>>();
            Ok((split.tabs.clone(), jars))
        })?;
        if !spec.users.is_empty() && spec.users.len() != tabs.len() {
            return Err(format!("the split has {} panes but {} users are named (give a url to open a pane for each)", tabs.len(), spec.users.len()));
        }
        self.compare_begin(window, tabs, jars, spec, name, baseline, false)
    }

    /// Open the next user's pane (a throwaway jar signed in from their
    /// fixture); once all are open, split, mirror and start.
    fn compare_open_next(&mut self) {
        let next = self.compare.lock().ok().and_then(|state| {
            let opening = state.opening.as_ref()?;
            let user = opening.users.get(opening.opened.len())?.clone();
            Some((opening.url.clone(), opening.window, user))
        });
        let Some((url, window, user)) = next else {
            self.compare_opened();
            return;
        };
        let fixture = user.fixture.clone().unwrap_or_else(|| user.name.clone());
        let engine = self.clone();
        let reply = self.alloc_js_id();
        if let Ok(mut callbacks) = self.js_callbacks.lock() {
            callbacks.insert(reply, Box::new(move |result: Result<String, String>| {
                let mut engine = engine;
                let parsed = result.and_then(|json| serde_json::from_str::<Value>(&json).map_err(|e| e.to_string()));
                match parsed {
                    Ok(tab) => {
                        let id = tab["id"].as_u64().map(|n| n as usize);
                        let jar = tab["jar"].as_str().map(str::to_string);
                        let more = engine.compare.lock().ok().map(|mut state| {
                            if let (Some(opening), Some(id)) = (state.opening.as_mut(), id) {
                                opening.opened.push((id, jar));
                                true
                            } else {
                                false
                            }
                        });
                        if more == Some(true) {
                            engine.compare_open_next();
                        }
                    }
                    Err(e) => engine.compare_open_failed(&format!("opening a pane: {e}")),
                }
            }));
        }
        self.create_tab_command(url, Some(super::super::jars::TEMP_JAR.to_string()), Some(fixture), Some(window.to_string()), Some(reply));
    }

    fn compare_open_failed(&mut self, why: &str) {
        let opened = self.compare.lock().ok().and_then(|mut state| {
            state.last = Some(json!({ "error": why }));
            state.opening.take()
        });
        warn!("Compare run didn't start: a pane couldn't be opened");
        for (id, _) in opened.map(|o| o.opened).unwrap_or_default() {
            let _ = self.close_tab(id);
        }
    }

    fn compare_opened(&mut self) {
        let Some(opening) = self.compare.lock().ok().and_then(|mut state| state.opening.take()) else { return };
        let tabs: Vec<usize> = opening.opened.iter().map(|(id, _)| *id).collect();
        let jars: Vec<Option<String>> = opening.opened.iter().map(|(_, jar)| jar.clone()).collect();
        let split = self.tabs.lock().map_err(|_| "tabs are unavailable".to_string())
            .and_then(|mut t| t.set_split(&tabs, super::super::tabs::SplitAxis::Columns).map(|_| ()));
        let started = split.and_then(|_| {
            self.switch_to_tab(tabs[0]).map_err(|e| e.to_string())?;
            self.compare_begin(opening.window, tabs.clone(), jars, opening.spec, opening.name, opening.baseline, true)
        });
        if let Err(e) = started {
            if let Ok(mut state) = self.compare.lock() {
                state.last = Some(json!({ "error": e }));
            }
            warn!("Compare run didn't start after opening its panes");
        }
    }

    /// Start a run on window `window`'s split of `tabs` (`opened`: panes the
    /// run opened from its users' fixtures).
    #[allow(clippy::too_many_arguments)]
    fn compare_begin(&mut self, window: usize, tabs: Vec<usize>, jars: Vec<Option<String>>, spec: Spec, name: Option<String>, baseline: Option<String>, opened: bool) -> Result<Value, String> {
        let started_at = chrono::Local::now();
        let profile = self.profile.label();
        let base_id = store::make_run_id(&started_at, &profile, suffix());
        let (id, dir) = store::claim_run_dir(&store::runs_dir(), &base_id).map_err(|e| format!("couldn't make the run's folder: {e}"))?;
        let baseline_data = match baseline.as_ref() {
            Some(base) => {
                let (_, steps) = store::load_run(&store::runs_dir(), base).map_err(|e| format!("baseline {base}: {e}"))?;
                Some((store::runs_dir().join(base), steps))
            }
            None => None,
        };
        let window_info = self.tab_bar.as_ref().and_then(|t| t.window(window)).map(|w| {
            let scale = w.scale_factor();
            let size = w.inner_size().to_logical::<f64>(scale);
            WindowInfo { width: size.width, height: size.height, scale }
        }).unwrap_or_default();
        let panes: Vec<PaneInfo> = tabs.iter().enumerate().map(|(index, tab)| {
            let user = spec.users.get(index);
            let jar = jars.get(index).cloned().flatten();
            let label = user.map(|u| u.name.clone())
                .or_else(|| jar.clone())
                .unwrap_or_else(|| format!("Pane {}", index + 1));
            let start_url = self.tabs.lock().ok().and_then(|t| t.get_tab(*tab).map(|t| normalize::redact_url(&t.url))).unwrap_or_default();
            PaneInfo {
                index,
                label,
                role: user.and_then(|u| u.role.clone()),
                tab: *tab,
                jar,
                fixture: user.filter(|_| opened).map(|u| u.fixture.clone().unwrap_or_else(|| u.name.clone())),
                start_url,
            }
        }).collect();
        let manifest = RunManifest {
            id: id.clone(),
            name: name.unwrap_or_else(|| id.clone()),
            started: started_at.to_rfc3339(),
            finished: None,
            tinker_version: env!("CARGO_PKG_VERSION").to_string(),
            profile,
            window: window_info,
            panes,
            spec: (spec != Spec::default()).then(|| spec.clone()),
            baseline: baseline.clone(),
            mode: RunMode::Live,
            state: RunState::Running,
        };
        let (tx, rx) = mpsc::channel();
        let writer = Writer {
            dir: dir.clone(),
            manifest: manifest.clone(),
            spec: spec.clone(),
            baseline: baseline_data,
            steps: Vec::new(),
            shots: HashMap::new(),
            notify: self.tab_bar.as_ref().map(|t| t.commands()),
        };
        std::thread::Builder::new()
            .name("tinker-compare-writer".into())
            .spawn(move || writer.run(rx))
            .map_err(|e| format!("couldn't start the run's writer: {e}"))?;
        let panes = tabs.len();
        let mut machine = Machine::new(panes, spec.settle);
        // Followers replay each action up to a stagger (per pane) plus a
        // spread later than the leader.
        let (delay_ms, spread_ms) = self.settings.lock().map(|s| (s.mirror_delay_ms as u64, s.mirror_spread_ms as u64)).unwrap_or_default();
        machine.set_landing_ms(machine::LANDING_MS + delay_ms * panes as u64 + spread_ms);
        let run = Run {
            id: id.clone(),
            dir,
            window,
            tabs,
            manifest,
            machine,
            spec,
            started: Instant::now(),
            assembler: Assembler::default(),
            collector: Collector::new(panes),
            probed: HashMap::new(),
            landing: HashMap::new(),
            counted: HashSet::new(),
            writer: tx,
            wakes: BTreeSet::new(),
            timer_at: None,
            counts: VerdictCounts::default(),
            steps_done: 0,
            notes: Vec::new(),
            stopping: false,
        };
        info!("Compare run {} started with {} panes", id, panes);
        let status = run.status("running");
        if let Ok(mut state) = self.compare.lock() {
            state.run = Some(run);
            state.last = None;
        }
        // Mirroring makes the leading pane's actions reach the others; it
        // works in the focused window, which focus may have left since.
        if let Ok(mut tabs) = self.tabs.lock() {
            tabs.set_focused(window);
        }
        if let Err(e) = self.set_mirror(Some(true)) {
            warn!("Compare run {}: couldn't turn mirroring on: {:?}", id, e);
        }
        if let Some(ref tab_bar) = self.tab_bar {
            tab_bar.mirror_notice(window, "Compare run started: snapshotting every pane");
        }
        self.compare_feed(|run, now| {
            run.collector.open_all();
            run.machine.on(now, Input::Checkpoint { label: "start".into() })
        });
        Ok(status)
    }

    fn compare_checkpoint(&mut self, label: &str) -> Result<Value, String> {
        let label = normalize::truncate_chars(&normalize::collapse_whitespace(label), 80);
        let found = self.compare_feed(|run, now| {
            run.collector.open_all();
            let pending = run.assembler.flush_all(now);
            let mut fx = run.feed_batch(now, pending, &[], false);
            fx.extend(run.machine.on(now, Input::Checkpoint { label: if label.is_empty() { "checkpoint".into() } else { label.clone() } }));
            fx
        });
        if !found {
            return Err("there's no compare run going".to_string());
        }
        Ok(self.compare_status())
    }

    /// Stop the run: what's still open becomes a last step, and the run is
    /// written up once that step is in.
    fn compare_stop(&mut self) -> Value {
        let found = self.compare_feed(|run, now| {
            run.stopping = true;
            let pending = run.assembler.flush_all(now);
            let mut fx = run.feed_batch(now, pending, &[], false);
            // A step still collecting (a gesture without its end) settles now.
            if run.machine.current_seq().is_some() {
                fx.extend(run.machine.on(now, Input::Checkpoint { label: "stop".into() }));
            }
            fx
        });
        if !found {
            return json!({ "state": "idle", "error": "there's no compare run going" });
        }
        let idle = self.compare.lock().ok().and_then(|s| s.run.as_ref().map(|r| r.machine.current_seq().is_none())).unwrap_or(false);
        if idle {
            self.compare_finalize(RunState::Finished);
        }
        self.compare_status()
    }

    /// End the run (finished, or aborted because its split went away).
    pub(crate) fn compare_finalize(&self, state: RunState) {
        let Some(run) = self.compare.lock().ok().and_then(|mut s| s.run.take()) else { return };
        let mut manifest = run.manifest.clone();
        manifest.state = state.clone();
        manifest.finished = Some(chrono::Local::now().to_rfc3339());
        let _ = run.writer.send(WriterMsg::Finish { manifest });
        let mut last = run.status("idle");
        if let (Some(map), RunState::Aborted { reason }) = (last.as_object_mut(), &state) {
            map.insert("aborted".into(), json!(reason));
        }
        info!("Compare run {} ended", run.id);
        if let Ok(mut s) = self.compare.lock() {
            s.last = Some(last);
        }
    }

    /// The writer has written run `id` up (TabCommand::CompareWritten): the
    /// last steps are counted now.
    pub(crate) fn compare_written(&self, id: &str, steps: u32, counts: VerdictCounts) {
        let found = self.compare.lock().ok().and_then(|mut s| {
            let last = s.last.as_mut().filter(|l| l["id"] == id)?;
            last["steps"] = json!(steps);
            last["counts"] = json!(counts);
            last["written"] = json!(true);
            Some((last["window"].as_u64().unwrap_or(0) as usize, last["aborted"].as_str().map(str::to_string)))
        });
        let (Some((window, aborted)), Some(tab_bar)) = (found, self.tab_bar.as_ref()) else { return };
        let mut text = format!("Compare run {}: {steps} steps, {} unexpected", if aborted.is_some() { "ended" } else { "done" }, counts.unexpected + counts.error);
        if let Some(reason) = aborted {
            text = format!("{text} ({reason})");
        }
        tab_bar.mirror_notice(window, &format!("{text}: tinker ctl compare report"));
    }

    /// Run `f` on the run under its lock (with the time), then carry out the
    /// effects it returns with the lock released. False when no run is going.
    fn compare_feed(&self, f: impl FnOnce(&mut Run, u64) -> Vec<Effect>) -> bool {
        let fx = {
            let Ok(mut state) = self.compare.lock() else { return false };
            let Some(run) = state.run.as_mut() else { return false };
            let now = run.now_ms();
            f(run, now)
        };
        self.compare_apply(fx);
        true
    }

    fn compare_apply(&self, effects: Vec<Effect>) {
        for effect in effects {
            match effect {
                Effect::Probe { pane, probe } => self.compare_probe(pane, probe),
                Effect::Snap { pane, probe } => self.compare_snap(pane, probe),
                Effect::Wake { at_ms } => self.compare_wake(at_ms),
                Effect::Finished(step) => self.compare_finished(step),
            }
        }
    }

    fn compare_probe(&self, pane: usize, probe: u64) {
        let Some((tab, options)) = self.compare.lock().ok().and_then(|s| s.run.as_ref().and_then(|r| r.tabs.get(pane).map(|t| (*t, r.probe_options())))) else { return };
        let sent = self.view_for(tab).and_then(|view| {
            let view = view.lock().ok()?;
            view.evaluate_script(&format!("window.__tinkerCompare && window.__tinkerCompare.settle({probe}, {options});")).ok()
        });
        if sent.is_none() {
            self.compare_feed(|run, now| {
                run.machine.on(now, Input::Probed { pane, probe, result: json!({ "settled": false, "reasons": ["the pane has no page"] }) })
            });
            return;
        }
        if let Some(now) = self.compare.lock().ok().and_then(|s| s.run.as_ref().map(Run::now_ms)) {
            self.compare_wake(now + POLL_MS);
        }
    }

    /// Ask each probing pane whether it has settled, and come back soon while
    /// any still is.
    fn compare_poll(&self) {
        let found = self.compare.lock().ok().and_then(|s| {
            let run = s.run.as_ref()?;
            let targets: Vec<(usize, u64)> = run.machine.probing().into_iter().filter_map(|(pane, probe)| run.tabs.get(pane).map(|tab| (*tab, probe))).collect();
            Some((targets, run.now_ms()))
        });
        let Some((targets, now)) = found.filter(|(targets, _)| !targets.is_empty()) else { return };
        for (tab, probe) in targets {
            if let Some(view) = self.view_for(tab) {
                if let Ok(view) = view.lock() {
                    let _ = view.evaluate_script(&format!("window.__tinkerCompare && window.__tinkerCompare.poll({probe});"));
                }
            }
        }
        self.compare_wake(now + POLL_MS);
    }

    fn compare_snap(&self, pane: usize, probe: u64) {
        let Some((tab, seq)) = self.compare.lock().ok().and_then(|mut s| {
            let run = s.run.as_mut()?;
            run.collector.close(pane);
            Some((*run.tabs.get(pane)?, run.machine.current_seq()?))
        }) else {
            return;
        };
        let Some(view) = self.view_for(tab) else {
            self.compare_feed(|run, now| run.machine.on(now, Input::Shot { pane, probe, ok: false }));
            return;
        };
        let engine = self.clone();
        super::super::snapshot_png(&view, move |result| engine.compare_shot(pane, probe, seq, result));
    }

    fn compare_shot(&self, pane: usize, probe: u64, seq: u32, result: Result<Vec<u8>, String>) {
        self.compare_feed(|run, now| {
            if run.machine.probe_of(pane) != Some(probe) {
                return Vec::new();
            }
            let ok = match result {
                Ok(png) => {
                    let (masks, css_width) = run.probed.remove(&pane).filter(|(id, _, _)| *id == probe).map(|(_, m, w)| (m, w)).unwrap_or_default();
                    run.writer.send(WriterMsg::Shot { seq, pane, png, masks, css_width }).is_ok()
                }
                Err(e) => {
                    debug!("Compare run {}: step {} pane {} screenshot failed: {}", run.id, seq, pane + 1, e);
                    false
                }
            };
            run.machine.on(now, Input::Shot { pane, probe, ok })
        });
    }

    /// Ask for a tick at `at_ms` (since the run started): a timer thread
    /// sends it through the toolbar's command queue, which wakes the loop.
    fn compare_wake(&self, at_ms: u64) {
        let Some(commands) = self.tab_bar.as_ref().map(|t| t.commands()) else { return };
        let schedule = self.compare.lock().ok().and_then(|mut s| {
            let run = s.run.as_mut()?;
            run.wakes.insert(at_ms);
            let earliest = *run.wakes.iter().next()?;
            if run.timer_at.is_some_and(|t| t <= earliest) {
                return None;
            }
            run.timer_at = Some(earliest);
            Some((earliest, earliest.saturating_sub(run.now_ms())))
        });
        if let Some((at, delay)) = schedule {
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(delay));
                let _ = commands.send(TabCommand::CompareTick { at_ms: at });
            });
        }
    }

    /// A wake-up came (TabCommand::CompareTick).
    pub(crate) fn compare_tick(&self, at_ms: u64) {
        let mut next = None;
        self.compare_feed(|run, now| {
            if run.timer_at == Some(at_ms) {
                run.timer_at = None;
            }
            run.wakes.retain(|w| *w > now);
            let due = run.assembler.flush_due(now);
            if !due.is_empty() {
                run.collector.open_all();
            }
            let mut fx = run.feed_batch(now, due, &[], false);
            fx.extend(run.machine.on(now, Input::Tick));
            if let Some(due) = run.assembler.next_due() {
                fx.push(Effect::Wake { at_ms: due });
            }
            next = run.wakes.iter().next().copied().filter(|_| run.timer_at.is_none());
            fx
        });
        if let Some(at) = next {
            self.compare_wake(at);
        }
        self.compare_poll();
    }

    fn compare_finished(&self, step: FinishedStep) {
        let finalize = {
            let Ok(mut state) = self.compare.lock() else { return };
            let Some(run) = state.run.as_mut() else { return };
            let ctx = StepContext { panes: run.manifest.panes.clone(), leader: step.leader };
            let panes = step.panes.iter().enumerate().map(|(index, outcome)| {
                let (api, console) = run.collector.take(index);
                match outcome {
                    PaneOutcome::Probed { probe, shot } => {
                        let mut snap = machine::pane_from_probe(index, probe);
                        snap.api = api;
                        snap.console = console;
                        if index != step.leader {
                            snap.landing = run.landing.remove(&index);
                        }
                        if !shot {
                            snap.settle.reasons.push("no screenshot".to_string());
                        }
                        snap
                    }
                    PaneOutcome::Failed(why) => PaneSnapshot { pane: index, error: Some(why.clone()), api, console, ..PaneSnapshot::default() },
                }
            }).collect();
            run.landing.clear();
            run.counted.clear();
            run.probed.clear();
            let record = StepRecord {
                seq: step.seq,
                started_ms: step.started_ms,
                snapped_ms: step.snapped_ms,
                actions: step.actions,
                panes,
                findings: Vec::new(),
                verdict: Verdict::Same,
                merged: step.merged,
            };
            let _ = run.writer.send(WriterMsg::Step { record, ctx });
            run.stopping && run.machine.current_seq().is_none()
        };
        if finalize {
            self.compare_finalize(RunState::Finished);
        }
    }

    /// The writer wrote step `seq` (TabCommand::CompareStepDone).
    pub(crate) fn compare_step_done(&self, id: &str, seq: u32, verdict: Verdict, notes: Vec<String>) {
        let window = self.compare.lock().ok().and_then(|mut s| {
            let run = s.run.as_mut().filter(|r| r.id == id)?;
            run.counts.add(verdict);
            run.steps_done += 1;
            if !notes.is_empty() {
                run.notes = notes.clone();
            }
            Some(run.window)
        });
        if let (Some(window), Some(first), Some(tab_bar)) = (window, notes.first(), self.tab_bar.as_ref()) {
            tab_bar.mirror_notice(window, &format!("Step {seq}: {first}"));
        }
    }

    /// A raw mirror event the leading pane reported, with the replies owed
    /// for it by follower tab.
    pub(crate) fn compare_on_mirror(&self, tab_id: usize, evt: &Value, sent: &[(usize, u64)]) {
        self.compare_feed(|run, now| {
            let Some(pane) = run.pane_of(tab_id) else { return Vec::new() };
            let owed: Vec<(usize, u64)> = sent.iter().filter_map(|(tab, id)| run.pane_of(*tab).map(|p| (p, *id))).collect();
            if !(evt["kind"] == "pointer" && evt["phase"] == "move") {
                for (follower, id) in &owed {
                    run.landing.entry(*follower).or_default().sent += 1;
                    run.counted.insert(*id);
                }
            }
            // Actions that finish together settle once, after the last; an
            // action before a gesture's start settles nothing.
            let mut fx = Vec::new();
            let mut batch = Vec::new();
            for assembled in run.assembler.push(pane, now, evt) {
                run.collector.open_all();
                match assembled {
                    Assembled::Action(action) => batch.push(action),
                    Assembled::Busy { pane } => {
                        fx.extend(run.feed_batch(now, std::mem::take(&mut batch), &[], false));
                        fx.extend(run.machine.on(now, Input::Activity { pane }));
                    }
                }
            }
            fx.extend(run.feed_batch(now, batch, &owed, false));
            if let Some(due) = run.assembler.next_due() {
                fx.push(Effect::Wake { at_ms: due });
            }
            fx
        });
    }

    /// A follower's mirror reply for id `id`.
    pub(crate) fn compare_on_landed(&self, tab_id: usize, id: u64, reply: &Value) {
        self.compare_feed(|run, now| {
            let Some(pane) = run.pane_of(tab_id) else { return Vec::new() };
            if !run.counted.remove(&id) {
                return run.machine.on(now, Input::Landed { pane, id });
            }
            let entry = run.landing.entry(pane).or_default();
            if reply["ok"].as_bool().unwrap_or(false) {
                entry.landed += 1;
            } else if entry.missed.len() < 10 {
                entry.missed.push(normalize::truncate_chars(reply["reason"].as_str().unwrap_or("couldn't follow"), 200));
            }
            run.machine.on(now, Input::Landed { pane, id })
        });
    }

    /// The leading tab navigated from the address bar, Back, Forward or
    /// Reload (the followers go too, through mirroring).
    pub(crate) fn compare_on_navigate(&self, leader_tab: usize, kind: ActionKind, url: Option<&str>) {
        self.compare_feed(|run, now| {
            let Some(pane) = run.pane_of(leader_tab) else { return Vec::new() };
            let mut batch = run.assembler.flush_all(now);
            let target = url.map(normalize::redact_url);
            let label = match (kind, target.as_deref()) {
                (ActionKind::Navigate, Some(to)) => format!("go to {}", normalize::split_url(to).1),
                (ActionKind::Back, _) => "back".to_string(),
                (ActionKind::Forward, _) => "forward".to_string(),
                (ActionKind::Reload, _) => "reload".to_string(),
                _ => "navigate".to_string(),
            };
            run.collector.open_all();
            batch.push(Action { at_ms: now, pane, kind, label, evt: Value::Null, url: target });
            run.feed_batch(now, batch, &[], true)
        });
    }

    /// A page message from tab `tab_id` (handle_ipc_message): probe answers,
    /// API calls, console errors and page loads of the run's panes.
    pub(crate) fn compare_on_ipc(&self, tab_id: usize, data: &Value) {
        let kind = data["type"].as_str().unwrap_or("");
        if !matches!(kind, "compareProbe" | "console" | "jsError" | "netRequest" | "netResponse" | "netFailed" | "mirrorReady" | "pageLoaded") {
            return;
        }
        self.compare_feed(|run, now| {
            let Some(pane) = run.pane_of(tab_id) else { return Vec::new() };
            match kind {
                "compareProbe" => {
                    let Some(probe) = data["id"].as_u64() else { return Vec::new() };
                    if run.machine.probe_of(pane) != Some(probe) {
                        return Vec::new();
                    }
                    let result = data["result"].clone();
                    let masks = machine::masks_from_probe(&result);
                    let css_width = result["metrics"]["css_width"].as_f64().unwrap_or(0.0);
                    run.probed.insert(pane, (probe, masks, css_width));
                    run.machine.on(now, Input::Probed { pane, probe, result })
                }
                "mirrorReady" | "pageLoaded" => {
                    run.collector.page_replaced(pane);
                    run.machine.on(now, Input::PageReplaced { pane })
                }
                _ => {
                    run.collector.on_ipc(pane, now, data);
                    Vec::new()
                }
            }
        });
    }

    /// Tab `tab_id` closed: its pane is gone; a run left with one pane ends.
    pub(crate) fn compare_on_tab_closed(&self, tab_id: usize) {
        let mut abort = false;
        self.compare_feed(|run, now| {
            let Some(pane) = run.pane_of(tab_id) else { return Vec::new() };
            let fx = run.machine.on(now, Input::PaneGone { pane, why: "the tab was closed".into() });
            run.tabs[pane] = usize::MAX;
            abort = run.tabs.iter().filter(|t| **t != usize::MAX).count() < 2;
            fx
        });
        if abort {
            self.compare_finalize(RunState::Aborted { reason: "fewer than two panes are left".into() });
        }
    }

    /// Window `key`'s split may have changed: a run whose panes are no longer
    /// split together there ends.
    pub(crate) fn compare_check_split(&self, key: usize) {
        let tabs = self.compare.lock().ok().and_then(|s| s.run.as_ref().filter(|r| r.window == key).map(|r| r.tabs.clone()));
        let Some(tabs) = tabs else { return };
        let intact = self.tabs.lock().ok().is_some_and(|t| {
            t.split_in(key).is_some_and(|split| tabs.iter().filter(|id| **id != usize::MAX).all(|id| split.tabs.contains(id)))
        });
        if !intact {
            self.compare_finalize(RunState::Aborted { reason: "the split ended".into() });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net(kind: &str, id: &str, extra: Value) -> Value {
        let mut msg = json!({ "type": kind, "id": id });
        if let (Some(map), Some(more)) = (msg.as_object_mut(), extra.as_object()) {
            for (k, v) in more {
                map.insert(k.clone(), v.clone());
            }
        }
        msg
    }

    #[test]
    fn calls_belong_to_the_step_they_started_in() {
        let mut c = Collector::new(2);
        c.on_ipc(0, 0, &net("netRequest", "1", json!({ "method": "get", "url": "https://app.example.com/api/devices/42?org=7" })));
        assert!(c.take(0).0.is_empty(), "nothing before a step opens");
        c.open_all();
        c.on_ipc(0, 100, &net("netRequest", "2", json!({ "method": "get", "url": "https://app.example.com/api/devices/42?org=7" })));
        c.on_ipc(0, 160, &net("netResponse", "2", json!({ "status": 403, "size": 12 })));
        c.on_ipc(0, 170, &net("netRequest", "3", json!({ "method": "POST", "url": "https://app.example.com/api/x" })));
        c.close(0);
        c.on_ipc(0, 200, &net("netRequest", "4", json!({ "method": "GET", "url": "https://app.example.com/poll" })));
        let (calls, _) = c.take(0);
        assert_eq!(calls.len(), 2, "the poll after the snapshot isn't the step's");
        let devices = &calls[0];
        assert_eq!((devices.method.as_str(), devices.template.as_str(), devices.status), ("GET", "/api/devices/:id", Some(403)));
        assert_eq!(devices.query_keys, vec!["org".to_string()], "keys only, never values");
        assert_eq!(devices.duration_ms, Some(60));
        assert_eq!(calls[1].outcome, CallOutcome::Pending);
        assert!(c.take(0).0.is_empty(), "taking empties it");
    }

    #[test]
    fn failures_errors_and_abandoned_calls_are_kept() {
        let mut c = Collector::new(1);
        c.open_all();
        c.on_ipc(0, 0, &net("netRequest", "a", json!({ "url": "https://a.example/x" })));
        c.on_ipc(0, 5, &net("netFailed", "a", json!({ "error": "TypeError: Load failed" })));
        c.on_ipc(0, 6, &net("netRequest", "b", json!({ "url": "https://a.example/y" })));
        c.page_replaced(0);
        c.on_ipc(0, 7, &json!({ "type": "console", "level": "error", "message": "boom 42" }));
        c.on_ipc(0, 8, &json!({ "type": "console", "level": "log", "message": "chatter" }));
        c.on_ipc(0, 9, &json!({ "type": "jsError", "message": "nope", "errorType": "UnhandledRejection" }));
        let (calls, console) = c.take(0);
        assert!(matches!(&calls[0].outcome, CallOutcome::Failed { error } if error.contains("Load failed")));
        assert_eq!(calls[1].outcome, CallOutcome::Abandoned);
        assert_eq!(console.len(), 2, "errors only");
        assert_eq!(console[0].normalized, "boom <n>");
        assert_eq!(console[1].kind, "rejection");
    }

    #[test]
    fn a_pane_out_of_range_is_ignored() {
        let mut c = Collector::new(1);
        c.open_all();
        c.on_ipc(5, 0, &net("netRequest", "a", json!({ "url": "https://a.example/x" })));
        assert_eq!(c.take(5), (Vec::new(), Vec::new()));
    }
}
