//! The compare run's clockwork, kept free of WebViews so it can be tested:
//! turning the leader's raw mirror events into actions (a press, its drags
//! and its release become one click or drag; a burst of typing one value),
//! and deciding when each pane settles, is snapshotted, and when a step is
//! complete. The engine (engine.rs) feeds it inputs with the time and carries
//! out the effects it asks for; it never waits itself.
//!
//! A step is everything done since the last snapshot. Its panes are
//! snapshotted once they are quiet, each on its own clock: the leader at
//! once, a follower when the step's actions have landed in it, every pane
//! after a navigation only once its new page has started. Anything done
//! while the panes are still settling joins the step and starts the settle
//! over (`merged`), because what the panes would have shown is gone.

use std::collections::{BTreeSet, HashSet};

use serde_json::Value;

use super::model::{Action, ActionKind, Control, Dialog, MaskRect, Metrics, PaneSnapshot, RegionValue, Settle, SettleSpec};
use super::normalize::{collapse_whitespace, redact_url, truncate_chars};

/// Typing that pauses this long counts as one value.
pub const VALUE_IDLE_MS: u64 = 800;
/// The wheel or a scroll that stops this long counts as one action.
pub const WHEEL_IDLE_MS: u64 = 300;
/// How long followers get to land a step's actions before they settle anyway.
pub const LANDING_MS: u64 = 4_000;
/// How long a pane may take to start its new page after a navigation.
pub const LOAD_START_MS: u64 = 5_000;
/// Slack over the page's own settle deadline before a pane counts as not
/// answering.
pub const ANSWER_SLACK_MS: u64 = 3_000;
/// A step still waiting for its actions this long settles anyway (a release
/// lost outside the window, a page that navigated mid-gesture).
pub const COLLECT_MAX_MS: u64 = 8_000;
/// The most controls kept per pane (a page with more is truncated, noted in
/// its settle reasons).
pub const MAX_CONTROLS: usize = 2_000;

// ---------------------------------------------------------------------------
// Assembling actions from raw mirror events
// ---------------------------------------------------------------------------

/// What a raw event amounts to so far.
#[derive(Debug, Clone, PartialEq)]
pub enum Assembled {
    /// A gesture or burst began: the panes will change again soon.
    Busy { pane: usize },
    /// A finished action.
    Action(Action),
}

#[derive(Debug, Clone)]
struct Gesture {
    pane: usize,
    started_ms: u64,
    /// (milliseconds since the gesture started, the raw event).
    events: Vec<(u64, Value)>,
    moved: bool,
}

#[derive(Debug, Clone)]
struct Burst {
    pane: usize,
    started_ms: u64,
    last_ms: u64,
    events: Vec<(u64, Value)>,
    /// What the burst is aimed at, to tell one field's typing from the next.
    target: String,
}

/// Turns raw mirror events (mirror.js `{type:'mirror', evt}`) into actions.
#[derive(Debug, Default)]
pub struct Assembler {
    /// The last hover before a press, kept so replay can hover first (menus
    /// that open on hover).
    last_move: Option<(usize, Value)>,
    gesture: Option<Gesture>,
    value: Option<Burst>,
    /// The last typing burst's field and value: the field's change (sent
    /// on leaving it) with that value again isn't another step.
    last_value: Option<(String, Value)>,
    wheel: Option<Burst>,
    scroll: Option<Burst>,
}

impl Assembler {
    /// A raw event from pane `pane` at `now_ms` (since the run started).
    pub fn push(&mut self, pane: usize, now_ms: u64, evt: &Value) -> Vec<Assembled> {
        let mut out = Vec::new();
        match evt["kind"].as_str().unwrap_or("") {
            "pointer" => match evt["phase"].as_str().unwrap_or("") {
                "move" => self.last_move = Some((pane, evt.clone())),
                "down" => {
                    out.extend(self.close_gesture(now_ms).map(Assembled::Action));
                    out.extend(self.flush_bursts().into_iter().map(Assembled::Action));
                    let mut events = Vec::new();
                    if let Some((hover_pane, hover)) = self.last_move.take() {
                        if hover_pane == pane {
                            events.push((0, hover));
                        }
                    }
                    events.push((0, evt.clone()));
                    self.gesture = Some(Gesture { pane, started_ms: now_ms, events, moved: false });
                    out.push(Assembled::Busy { pane });
                }
                "drag" => {
                    if let Some(gesture) = self.gesture.as_mut() {
                        gesture.events.push((now_ms.saturating_sub(gesture.started_ms), evt.clone()));
                        gesture.moved = true;
                    }
                }
                "up" => {
                    if let Some(gesture) = self.gesture.as_mut() {
                        gesture.events.push((now_ms.saturating_sub(gesture.started_ms), evt.clone()));
                    }
                    out.extend(self.close_gesture(now_ms).map(Assembled::Action));
                }
                _ => {}
            },
            "value" => {
                let target = target_key(&evt["target"]);
                if self.value.is_none() && self.last_value.as_ref().is_some_and(|(field, value)| *field == target && *value == evt["value"]) {
                    return out;
                }
                if self.value.as_ref().is_some_and(|burst| burst.target != target || burst.pane != pane) {
                    out.extend(self.take_value().map(Assembled::Action));
                }
                match self.value.as_mut() {
                    Some(burst) => {
                        burst.last_ms = now_ms;
                        burst.events = vec![(now_ms.saturating_sub(burst.started_ms), evt.clone())];
                    }
                    None => {
                        self.value = Some(Burst { pane, started_ms: now_ms, last_ms: now_ms, events: vec![(0, evt.clone())], target });
                        out.push(Assembled::Busy { pane });
                    }
                }
            }
            "key" => {
                out.extend(self.take_value().map(Assembled::Action));
                out.push(Assembled::Action(Action {
                    at_ms: now_ms,
                    pane,
                    kind: ActionKind::Key,
                    label: format!("press {}", evt["key"].as_str().unwrap_or("a key")),
                    evt: redact_evt(evt),
                    url: None,
                }));
            }
            kind @ ("wheel" | "scroll") => {
                let slot = if kind == "wheel" { &mut self.wheel } else { &mut self.scroll };
                let target = target_key(if kind == "wheel" { &evt["anchor"] } else { &evt["target"] });
                if slot.as_ref().is_some_and(|burst| burst.pane != pane || burst.target != target) {
                    let done = slot.take().map(|burst| burst_action(kind, &burst));
                    out.extend(done.map(Assembled::Action));
                }
                let slot = if kind == "wheel" { &mut self.wheel } else { &mut self.scroll };
                match slot.as_mut() {
                    Some(burst) => {
                        burst.last_ms = now_ms;
                        let dt = now_ms.saturating_sub(burst.started_ms);
                        if kind == "wheel" {
                            burst.events.push((dt, evt.clone()));
                        } else {
                            // Only where a scroll ends matters.
                            burst.events = vec![(dt, evt.clone())];
                        }
                    }
                    None => {
                        *slot = Some(Burst { pane, started_ms: now_ms, last_ms: now_ms, events: vec![(0, evt.clone())], target });
                        out.push(Assembled::Busy { pane });
                    }
                }
            }
            _ => {}
        }
        out
    }

    /// Bursts that went quiet by `now_ms`, as actions.
    pub fn flush_due(&mut self, now_ms: u64) -> Vec<Action> {
        let mut out = Vec::new();
        if self.value.as_ref().is_some_and(|burst| now_ms >= burst.last_ms + VALUE_IDLE_MS) {
            out.extend(self.take_value());
        }
        if self.wheel.as_ref().is_some_and(|burst| now_ms >= burst.last_ms + WHEEL_IDLE_MS) {
            out.extend(self.wheel.take().map(|burst| burst_action("wheel", &burst)));
        }
        if self.scroll.as_ref().is_some_and(|burst| now_ms >= burst.last_ms + WHEEL_IDLE_MS) {
            out.extend(self.scroll.take().map(|burst| burst_action("scroll", &burst)));
        }
        out.sort_by_key(|action| action.at_ms);
        out
    }

    /// When flush_due next has something to do.
    pub fn next_due(&self) -> Option<u64> {
        [
            self.value.as_ref().map(|b| b.last_ms + VALUE_IDLE_MS),
            self.wheel.as_ref().map(|b| b.last_ms + WHEEL_IDLE_MS),
            self.scroll.as_ref().map(|b| b.last_ms + WHEEL_IDLE_MS),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Everything still open, as actions (a checkpoint or the run's end).
    pub fn flush_all(&mut self, now_ms: u64) -> Vec<Action> {
        let mut out: Vec<Action> = self.close_gesture(now_ms).into_iter().collect();
        out.extend(self.flush_bursts());
        out
    }

    /// The open typing burst as an action, remembering its field and value.
    fn take_value(&mut self) -> Option<Action> {
        let burst = self.value.take()?;
        let last = burst.events.last().map(|(_, e)| e["value"].clone()).unwrap_or(Value::Null);
        self.last_value = Some((burst.target.clone(), last));
        Some(value_action(&burst))
    }

    fn flush_bursts(&mut self) -> Vec<Action> {
        let mut out = Vec::new();
        out.extend(self.take_value());
        out.extend(self.wheel.take().map(|burst| burst_action("wheel", &burst)));
        out.extend(self.scroll.take().map(|burst| burst_action("scroll", &burst)));
        out.sort_by_key(|action| action.at_ms);
        out
    }

    fn close_gesture(&mut self, now_ms: u64) -> Option<Action> {
        let gesture = self.gesture.take()?;
        let press = gesture.events.iter().map(|(_, e)| e).find(|e| e["phase"] == "down").cloned().unwrap_or(Value::Null);
        let target = label_of(&press["anchor"]);
        let clicks = press["clicks"].as_u64().unwrap_or(1);
        let (kind, verb) = match (gesture.moved, clicks) {
            (true, _) => (ActionKind::Drag, "drag on".to_string()),
            (false, 2) => (ActionKind::Click, "double-click".to_string()),
            (false, n) if n > 2 => (ActionKind::Click, format!("click ×{n}")),
            _ => (ActionKind::Click, "click".to_string()),
        };
        let _ = now_ms;
        Some(Action {
            at_ms: gesture.started_ms,
            pane: gesture.pane,
            kind,
            label: format!("{verb} {target}"),
            evt: serde_json::json!({ "events": gesture.events.iter().map(|(dt, e)| serde_json::json!({ "dt": dt, "evt": redact_evt(e) })).collect::<Vec<_>>() }),
            url: None,
        })
    }
}

fn value_action(burst: &Burst) -> Action {
    let evt = burst.events.last().map(|(_, e)| e.clone()).unwrap_or(Value::Null);
    let secret = evt["secret"].as_bool().unwrap_or(false);
    let target = label_of(&evt["target"]);
    Action {
        at_ms: burst.started_ms,
        pane: burst.pane,
        kind: ActionKind::Value,
        label: if secret { format!("type a secret into {target}") } else { format!("type into {target}") },
        evt: redact_evt(&evt),
        url: None,
    }
}

fn burst_action(kind: &str, burst: &Burst) -> Action {
    let first = burst.events.first().map(|(_, e)| e.clone()).unwrap_or(Value::Null);
    let (action_kind, label) = if kind == "wheel" {
        (ActionKind::Wheel, format!("wheel over {}", label_of(&first["anchor"])))
    } else if first["target"].is_null() {
        (ActionKind::Scroll, "scroll the page".to_string())
    } else {
        (ActionKind::Scroll, format!("scroll {}", label_of(&first["target"])))
    };
    Action {
        at_ms: burst.started_ms,
        pane: burst.pane,
        kind: action_kind,
        label,
        evt: serde_json::json!({ "events": burst.events.iter().map(|(dt, e)| serde_json::json!({ "dt": dt, "evt": redact_evt(e) })).collect::<Vec<_>>() }),
        url: None,
    }
}

/// A mirror event as a run may keep it: a value typed into a secret field
/// (password, one-time code, card) is dropped, marked `secret: true`.
pub fn redact_evt(evt: &Value) -> Value {
    let mut evt = evt.clone();
    if evt["secret"].as_bool().unwrap_or(false) {
        if let Some(map) = evt.as_object_mut() {
            map.insert("value".to_string(), Value::String(String::new()));
        }
    }
    evt
}

/// One element description (mirror.js describe()) as a stable key.
fn target_key(desc: &Value) -> String {
    if desc.is_null() {
        return "page".to_string();
    }
    format!("{}|{}|{}|{}", desc["tag"].as_str().unwrap_or(""), desc["path"].as_str().unwrap_or(""), desc["id"].as_str().unwrap_or(""), desc["name"].as_str().unwrap_or(""))
}

/// A short label for an element description, as mirror.js's label() words
/// it: button “Save”, input[name=email], div#app, canvas.
pub fn label_of(desc: &Value) -> String {
    if desc.is_null() {
        return "the page".to_string();
    }
    let tag = desc["tag"].as_str().unwrap_or("element");
    let quote = |s: &str| format!("{tag} \u{201c}{}\u{201d}", truncate_chars(&collapse_whitespace(s), 40));
    if let Some(text) = desc["text"].as_str().filter(|s| !s.is_empty()) {
        return quote(text);
    }
    if let Some(aria) = desc["aria"].as_str().filter(|s| !s.is_empty()) {
        return quote(aria);
    }
    if let (Some(attr), Some(value)) = (desc["test"][0].as_str(), desc["test"][1].as_str()) {
        return format!("{tag}[{attr}={}]", truncate_chars(value, 40));
    }
    if let Some(name) = desc["name"].as_str().filter(|s| !s.is_empty()) {
        return format!("{tag}[name={}]", truncate_chars(name, 40));
    }
    if let Some(id) = desc["id"].as_str().filter(|s| !s.is_empty()) {
        return format!("{tag}#{}", truncate_chars(id, 40));
    }
    tag.to_string()
}

// ---------------------------------------------------------------------------
// Steps: when panes settle and are snapshotted
// ---------------------------------------------------------------------------

/// Something the engine tells the machine, with the time it happened
/// (milliseconds since the run started).
#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    /// A gesture or burst began (Assembled::Busy).
    Activity { pane: usize },
    /// A finished action. `sent` names the mirror replies owed for it, by
    /// pane (the followers live; every pane in a replay); `expect_load` means
    /// every pane is going to a new page (address bar, back, forward,
    /// reload).
    Action { action: Action, sent: Vec<(usize, u64)>, expect_load: bool },
    /// An action finished together with the next Action (a value flushed by
    /// a key): kept in the step, which settles after the last of them.
    Also { action: Action },
    /// `tinker ctl compare checkpoint`, or the run's start (`start`).
    Checkpoint { label: String },
    /// A follower's mirror reply arrived.
    Landed { pane: usize, id: u64 },
    /// A pane's document was replaced (a new page loaded).
    PageReplaced { pane: usize },
    /// A pane answered a settle probe.
    Probed { pane: usize, probe: u64, result: Value },
    /// A pane's screenshot came back (or failed).
    Shot { pane: usize, probe: u64, ok: bool },
    /// A pane is gone for good (closed, crashed).
    PaneGone { pane: usize, why: String },
    /// A wake-up the machine asked for (or any time).
    Tick,
}

/// Something the machine wants done.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Ask pane `pane` to settle and describe itself (compare.js), answering
    /// with probe id `probe`.
    Probe { pane: usize, probe: u64 },
    /// Screenshot pane `pane` now, for probe `probe`.
    Snap { pane: usize, probe: u64 },
    /// Call `Tick` at this time (since the run started).
    Wake { at_ms: u64 },
    /// A step is complete.
    Finished(FinishedStep),
}

/// A complete step, for the engine to turn into a StepRecord.
#[derive(Debug, Clone, PartialEq)]
pub struct FinishedStep {
    pub seq: u32,
    pub started_ms: u64,
    pub snapped_ms: u64,
    pub actions: Vec<Action>,
    pub merged: bool,
    pub leader: usize,
    pub panes: Vec<PaneOutcome>,
}

/// How one pane's part of a step ended.
#[derive(Debug, Clone, PartialEq)]
pub enum PaneOutcome {
    /// It settled (or timed out settling) and answered: its probe, and
    /// whether its screenshot came.
    Probed { probe: Value, shot: bool },
    /// It never answered.
    Failed(String),
}

#[derive(Debug, Clone, PartialEq)]
enum PaneState {
    /// Waiting for these mirror replies (until the deadline).
    Landing { outstanding: HashSet<u64>, until_ms: u64 },
    /// Waiting for a new page to start (until the deadline).
    AwaitLoad { until_ms: u64 },
    Probing { probe: u64 },
    Shooting { probe: u64, result: Value },
    Done(PaneOutcome),
}

#[derive(Debug, Clone)]
struct Step {
    seq: u32,
    started_ms: u64,
    actions: Vec<Action>,
    merged: bool,
    leader: usize,
    /// None while actions are still coming (Collecting).
    panes: Option<Vec<PaneState>>,
    deadline_ms: u64,
    /// When collecting began (or began again after a merge).
    collecting_since: u64,
}

/// Decides when a run's panes settle and are snapshotted.
#[derive(Debug)]
pub struct Machine {
    panes: usize,
    settle: SettleSpec,
    /// How long followers may take to replay an action: LANDING_MS, plus
    /// mirroring's stagger and spread.
    landing_ms: u64,
    next_seq: u32,
    next_probe: u64,
    step: Option<Step>,
    gone: BTreeSet<usize>,
}

impl Machine {
    /// A machine for `panes` panes. The run's first step is its start
    /// checkpoint (seq 0).
    pub fn new(panes: usize, settle: SettleSpec) -> Self {
        Machine { panes, settle, landing_ms: LANDING_MS, next_seq: 0, next_probe: 1, step: None, gone: BTreeSet::new() }
    }

    /// Give followers longer to replay an action (never less than
    /// LANDING_MS): mirroring may stagger them.
    pub fn set_landing_ms(&mut self, ms: u64) {
        self.landing_ms = ms.max(LANDING_MS);
    }

    /// The step being built or settled, if any.
    pub fn current_seq(&self) -> Option<u32> {
        self.step.as_ref().map(|s| s.seq)
    }

    /// Is a step being settled or snapshotted right now?
    pub fn settling(&self) -> bool {
        self.step.as_ref().is_some_and(|s| s.panes.is_some())
    }

    /// The panes waiting on their probe's answer, with its id.
    pub fn probing(&self) -> Vec<(usize, u64)> {
        let Some(panes) = self.step.as_ref().and_then(|s| s.panes.as_ref()) else { return Vec::new() };
        panes.iter().enumerate().filter_map(|(pane, state)| match state {
            PaneState::Probing { probe } => Some((pane, *probe)),
            _ => None,
        }).collect()
    }

    /// The probe pane `pane` currently owes, if any (to route a reply).
    pub fn probe_of(&self, pane: usize) -> Option<u64> {
        let panes = self.step.as_ref()?.panes.as_ref()?;
        match panes.get(pane)? {
            PaneState::Probing { probe } | PaneState::Shooting { probe, .. } => Some(*probe),
            _ => None,
        }
    }

    pub fn on(&mut self, now_ms: u64, input: Input) -> Vec<Effect> {
        let mut fx = Vec::new();
        match input {
            Input::Activity { pane } => {
                match self.step.as_mut() {
                    None => {
                        self.step = Some(self.open(now_ms, pane));
                        fx.push(Effect::Wake { at_ms: now_ms + COLLECT_MAX_MS });
                    }
                    Some(step) if step.panes.is_some() => {
                        // What the panes were settling towards is gone.
                        step.merged = true;
                        step.panes = None;
                        step.collecting_since = now_ms;
                        fx.push(Effect::Wake { at_ms: now_ms + COLLECT_MAX_MS });
                    }
                    Some(_) => {}
                }
            }
            Input::Also { action } => {
                let step = self.step.get_or_insert_with(|| Step {
                    seq: self.next_seq,
                    started_ms: action.at_ms.min(now_ms),
                    actions: Vec::new(),
                    merged: false,
                    leader: action.pane,
                    panes: None,
                    deadline_ms: 0,
                    collecting_since: now_ms,
                });
                step.leader = action.pane;
                step.actions.push(action);
            }
            Input::Action { action, sent, expect_load } => {
                let pane = action.pane;
                let step = self.step.get_or_insert_with(|| Step {
                    seq: self.next_seq,
                    started_ms: action.at_ms.min(now_ms),
                    actions: Vec::new(),
                    merged: false,
                    leader: pane,
                    panes: None,
                    deadline_ms: 0,
                    collecting_since: now_ms,
                });
                if step.panes.is_some() {
                    step.merged = true;
                }
                step.leader = pane;
                step.actions.push(action);
                self.begin_settle(now_ms, &sent, expect_load, &mut fx);
            }
            Input::Checkpoint { label } => {
                let leader = self.step.as_ref().map(|s| s.leader).unwrap_or(0);
                let action = Action { at_ms: now_ms, pane: leader, kind: ActionKind::Checkpoint, label, evt: Value::Null, url: None };
                let step = self.step.get_or_insert_with(|| Step {
                    seq: self.next_seq,
                    started_ms: now_ms,
                    actions: Vec::new(),
                    merged: false,
                    leader,
                    panes: None,
                    deadline_ms: 0,
                    collecting_since: now_ms,
                });
                step.actions.push(action);
                if step.panes.is_none() {
                    self.begin_settle(now_ms, &[], false, &mut fx);
                }
            }
            Input::Landed { pane, id } => {
                let mut start = false;
                if let Some(PaneState::Landing { outstanding, .. }) = self.pane_mut(pane) {
                    outstanding.remove(&id);
                    start = outstanding.is_empty();
                }
                if start {
                    self.start_probe(pane, &mut fx);
                }
            }
            Input::PageReplaced { pane } => {
                if matches!(self.pane_mut(pane), Some(PaneState::AwaitLoad { .. }) | Some(PaneState::Probing { .. })) {
                    // The old page's probe died with it: ask the new one.
                    self.start_probe(pane, &mut fx);
                }
            }
            Input::Probed { pane, probe, result } => {
                if let Some(state) = self.pane_mut(pane) {
                    if *state == (PaneState::Probing { probe }) {
                        *state = PaneState::Shooting { probe, result };
                        fx.push(Effect::Snap { pane, probe });
                    }
                }
            }
            Input::Shot { pane, probe, ok } => {
                if let Some(state) = self.pane_mut(pane) {
                    if let PaneState::Shooting { probe: owed, result } = state {
                        if *owed == probe {
                            let result = std::mem::take(result);
                            *state = PaneState::Done(PaneOutcome::Probed { probe: result, shot: ok });
                        }
                    }
                }
            }
            Input::PaneGone { pane, why } => {
                self.gone.insert(pane);
                if let Some(state) = self.pane_mut(pane) {
                    if !matches!(state, PaneState::Done(_)) {
                        *state = PaneState::Done(PaneOutcome::Failed(why));
                    }
                }
            }
            Input::Tick => self.tick(now_ms, &mut fx),
        }
        self.finish_if_done(now_ms, &mut fx);
        fx
    }

    fn open(&self, now_ms: u64, leader: usize) -> Step {
        Step { seq: self.next_seq, started_ms: now_ms, actions: Vec::new(), merged: false, leader, panes: None, deadline_ms: 0, collecting_since: now_ms }
    }

    fn pane_mut(&mut self, pane: usize) -> Option<&mut PaneState> {
        self.step.as_mut()?.panes.as_mut()?.get_mut(pane)
    }

    fn begin_settle(&mut self, now_ms: u64, sent: &[(usize, u64)], expect_load: bool, fx: &mut Vec<Effect>) {
        let Some(step) = self.step.as_mut() else { return };
        let mut panes = Vec::with_capacity(self.panes);
        let mut probes = Vec::new();
        let mut wake = Vec::new();
        for index in 0..self.panes {
            let owed: HashSet<u64> = sent.iter().filter(|(p, _)| *p == index).map(|(_, id)| *id).collect();
            let state = if self.gone.contains(&index) {
                PaneState::Done(PaneOutcome::Failed("the pane is gone".to_string()))
            } else if !owed.is_empty() {
                wake.push(now_ms + self.landing_ms);
                PaneState::Landing { outstanding: owed, until_ms: now_ms + self.landing_ms }
            } else if expect_load {
                wake.push(now_ms + LOAD_START_MS);
                PaneState::AwaitLoad { until_ms: now_ms + LOAD_START_MS }
            } else {
                probes.push(index);
                PaneState::Probing { probe: 0 }
            };
            panes.push(state);
        }
        step.deadline_ms = now_ms + self.landing_ms.max(LOAD_START_MS) + self.settle.timeout_ms + ANSWER_SLACK_MS;
        wake.push(step.deadline_ms);
        step.panes = Some(panes);
        for pane in probes {
            self.start_probe(pane, fx);
        }
        for at_ms in wake {
            fx.push(Effect::Wake { at_ms });
        }
    }

    fn start_probe(&mut self, pane: usize, fx: &mut Vec<Effect>) {
        let probe = self.next_probe;
        if let Some(state) = self.pane_mut(pane) {
            *state = PaneState::Probing { probe };
            self.next_probe += 1;
            fx.push(Effect::Probe { pane, probe });
        }
    }

    fn tick(&mut self, now_ms: u64, fx: &mut Vec<Effect>) {
        let Some(step) = self.step.as_ref() else { return };
        let Some(panes) = step.panes.as_ref() else {
            if now_ms >= step.collecting_since + COLLECT_MAX_MS {
                self.begin_settle(now_ms, &[], false, fx);
            }
            return;
        };
        let deadline = step.deadline_ms;
        let mut start = Vec::new();
        let mut fail = Vec::new();
        for (index, state) in panes.iter().enumerate() {
            match state {
                PaneState::Landing { until_ms, .. } | PaneState::AwaitLoad { until_ms } if now_ms >= *until_ms => start.push(index),
                PaneState::Probing { .. } | PaneState::Shooting { .. } if now_ms >= deadline => fail.push(index),
                _ => {}
            }
        }
        for index in start {
            self.start_probe(index, fx);
        }
        let seconds = self.settle.timeout_ms / 1000 + (ANSWER_SLACK_MS + self.landing_ms.max(LOAD_START_MS)) / 1000;
        for index in fail {
            if let Some(state) = self.pane_mut(index) {
                *state = PaneState::Done(PaneOutcome::Failed(format!("no answer within {seconds} s")));
            }
        }
    }

    fn finish_if_done(&mut self, now_ms: u64, fx: &mut Vec<Effect>) {
        let done = self.step.as_ref().and_then(|s| s.panes.as_ref()).is_some_and(|panes| panes.iter().all(|p| matches!(p, PaneState::Done(_))));
        if !done {
            return;
        }
        let Some(step) = self.step.take() else { return };
        self.next_seq = step.seq + 1;
        let panes = step.panes.unwrap_or_default().into_iter().map(|p| match p {
            PaneState::Done(outcome) => outcome,
            _ => PaneOutcome::Failed("unfinished".to_string()),
        }).collect();
        fx.push(Effect::Finished(FinishedStep {
            seq: step.seq,
            started_ms: step.started_ms,
            snapped_ms: now_ms,
            actions: step.actions,
            merged: step.merged,
            leader: step.leader,
            panes,
        }));
    }
}

// ---------------------------------------------------------------------------
// A pane's probe (compare.js) as a snapshot
// ---------------------------------------------------------------------------

/// What compare.js reported for a pane, as the run keeps it: URL redacted,
/// names and texts trimmed and bounded, everything optional tolerated.
pub fn pane_from_probe(pane: usize, probe: &Value) -> PaneSnapshot {
    let text = |v: &Value, max: usize| truncate_chars(&collapse_whitespace(v.as_str().unwrap_or("")), max);
    let mut reasons: Vec<String> = probe["reasons"].as_array().into_iter().flatten().filter_map(|r| r.as_str().map(|s| truncate_chars(s, 120))).take(10).collect();
    if probe["hidden"].as_bool() == Some(true) {
        reasons.push("the window was hidden: its pages' timers were throttled".to_string());
    }
    let all_controls = probe["controls"].as_array().cloned().unwrap_or_default();
    let controls_truncated = probe["controls_truncated"].as_bool() == Some(true) || all_controls.len() > MAX_CONTROLS;
    if controls_truncated {
        reasons.push(format!("more controls than the {} listed: they aren't compared one by one", all_controls.len().min(MAX_CONTROLS)));
    }
    let controls = all_controls.iter().take(MAX_CONTROLS).filter_map(|c| {
        let role = c["role"].as_str()?.trim().to_lowercase();
        if role.is_empty() {
            return None;
        }
        let mut state: Vec<String> = c["state"].as_array().into_iter().flatten().filter_map(|s| s.as_str().map(|s| s.to_lowercase())).take(12).collect();
        state.sort();
        state.dedup();
        Some(Control { role: truncate_chars(&role, 40), name: text(&c["name"], 120), state })
    }).collect();
    let regions = probe["regions"].as_array().into_iter().flatten().take(50).map(|r| RegionValue {
        name: text(&r["name"], 80),
        text: r["text"].as_str().map(|t| truncate_chars(&collapse_whitespace(t), 500)),
    }).collect();
    let dialogs = probe["dialogs"].as_array().into_iter().flatten().take(20).map(|d| Dialog { kind: text(&d["kind"], 20), text: text(&d["text"], 200) }).collect();
    let m = &probe["metrics"];
    let num = |v: &Value| v.as_f64().filter(|n| n.is_finite()).unwrap_or(0.0);
    PaneSnapshot {
        pane,
        url: redact_url(probe["url"].as_str().unwrap_or("")),
        title: text(&probe["title"], 200),
        settle: Settle {
            settled: probe["settled"].as_bool().unwrap_or(false),
            elapsed_ms: probe["elapsed_ms"].as_u64().unwrap_or(0),
            reasons,
            hidden: probe["hidden"].as_bool().unwrap_or(false),
        },
        controls,
        regions,
        api: Vec::new(),
        console: Vec::new(),
        dialogs,
        screenshot: None,
        metrics: Metrics {
            css_width: num(&m["css_width"]),
            css_height: num(&m["css_height"]),
            dpr: num(&m["dpr"]),
            scroll_x: num(&m["scroll_x"]),
            scroll_y: num(&m["scroll_y"]),
            png_width: 0,
            png_height: 0,
        },
        landing: None,
        error: None,
        controls_truncated,
    }
}

/// The probe's mask rectangles (CSS px), at most 200, nonsense dropped.
pub fn masks_from_probe(probe: &Value) -> Vec<MaskRect> {
    probe["masks"].as_array().into_iter().flatten().take(200).filter_map(|m| {
        let num = |v: &Value| v.as_f64().filter(|n| n.is_finite());
        let rect = MaskRect { x: num(&m["x"])?, y: num(&m["y"])?, width: num(&m["width"])?, height: num(&m["height"])? };
        (rect.width > 0.0 && rect.height > 0.0).then_some(rect)
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn desc(tag: &str, text: &str) -> Value {
        json!({ "tag": tag, "path": format!("body>{tag}"), "text": text })
    }

    fn pointer(phase: &str, anchor: Value) -> Value {
        json!({ "kind": "pointer", "phase": phase, "anchor": anchor, "clicks": 1 })
    }

    fn actions(out: Vec<Assembled>) -> Vec<Action> {
        out.into_iter().filter_map(|a| match a { Assembled::Action(a) => Some(a), Assembled::Busy { .. } => None }).collect()
    }

    #[test]
    fn a_press_and_release_is_one_click_with_the_hover_before_it() {
        let mut a = Assembler::default();
        let save = desc("button", "Save");
        assert!(a.push(0, 10, &pointer("move", save.clone())).is_empty());
        let down = a.push(0, 20, &pointer("down", save.clone()));
        assert_eq!(down, vec![Assembled::Busy { pane: 0 }]);
        let up = actions(a.push(0, 90, &pointer("up", save)));
        assert_eq!(up.len(), 1);
        assert_eq!(up[0].kind, ActionKind::Click);
        assert_eq!(up[0].label, "click button \u{201c}Save\u{201d}");
        assert_eq!(up[0].at_ms, 20);
        let events = up[0].evt["events"].as_array().unwrap();
        assert_eq!(events.len(), 3, "hover, press, release");
        assert_eq!(events[2]["dt"], 70);
    }

    #[test]
    fn a_press_that_moves_is_a_drag() {
        let mut a = Assembler::default();
        let canvas = json!({ "tag": "canvas", "path": "body>canvas", "id": "unity-canvas" });
        a.push(1, 0, &pointer("down", canvas.clone()));
        a.push(1, 16, &pointer("drag", canvas.clone()));
        a.push(1, 32, &pointer("drag", canvas.clone()));
        let up = actions(a.push(1, 48, &pointer("up", canvas)));
        assert_eq!(up[0].kind, ActionKind::Drag);
        assert_eq!(up[0].label, "drag on canvas#unity-canvas");
        assert_eq!(up[0].evt["events"].as_array().unwrap().len(), 4);
    }

    #[test]
    fn double_clicks_are_named() {
        let mut a = Assembler::default();
        let mut press = pointer("down", desc("td", "Row"));
        press["clicks"] = json!(2);
        a.push(0, 0, &press);
        let up = actions(a.push(0, 40, &pointer("up", desc("td", "Row"))));
        assert_eq!(up[0].label, "double-click td \u{201c}Row\u{201d}");
    }

    #[test]
    fn typing_is_one_value_once_it_pauses_and_secrets_are_dropped() {
        let mut a = Assembler::default();
        let field = json!({ "tag": "input", "path": "form>input", "name": "password" });
        let typed = |v: &str| json!({ "kind": "value", "target": field, "value": v, "secret": true });
        assert_eq!(a.push(0, 0, &typed("h")), vec![Assembled::Busy { pane: 0 }]);
        assert!(a.push(0, 100, &typed("hu")).is_empty());
        assert!(a.push(0, 200, &typed("hun")).is_empty());
        assert!(a.flush_due(900).is_empty(), "not quiet long enough");
        assert_eq!(a.next_due(), Some(1000));
        let done = a.flush_due(1000);
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].kind, ActionKind::Value);
        assert_eq!(done[0].evt["value"], "", "the secret value is gone");
        assert_eq!(done[0].evt["secret"], true);
        assert_eq!(done[0].label, "type a secret into input[name=password]");
    }

    #[test]
    fn a_key_ends_typing_first() {
        let mut a = Assembler::default();
        let search = json!({ "tag": "input", "path": "form>input", "name": "q" });
        a.push(0, 0, &json!({ "kind": "value", "target": search, "value": "fridge" }));
        let out = actions(a.push(0, 300, &json!({ "kind": "key", "key": "Enter", "target": search })));
        assert_eq!(out.iter().map(|a| a.kind).collect::<Vec<_>>(), vec![ActionKind::Value, ActionKind::Key]);
        assert_eq!(out[0].evt["value"], "fridge", "an ordinary value is kept for replay");
        assert_eq!(out[1].label, "press Enter");
    }

    #[test]
    fn typing_into_another_field_closes_the_first() {
        let mut a = Assembler::default();
        let field = |name: &str| json!({ "tag": "input", "path": format!("form>{name}"), "name": name });
        a.push(0, 0, &json!({ "kind": "value", "target": field("a"), "value": "1" }));
        let out = a.push(0, 50, &json!({ "kind": "value", "target": field("b"), "value": "2" }));
        assert_eq!(actions(out.clone()).len(), 1);
        assert!(out.contains(&Assembled::Busy { pane: 0 }));
    }

    #[test]
    fn wheel_turns_gather_into_one_action_and_scrolls_keep_their_end() {
        let mut a = Assembler::default();
        let canvas = json!({ "tag": "canvas", "path": "body>canvas" });
        a.push(0, 0, &json!({ "kind": "wheel", "anchor": canvas, "dy": 40 }));
        a.push(0, 50, &json!({ "kind": "wheel", "anchor": canvas, "dy": 40 }));
        a.push(0, 60, &json!({ "kind": "scroll", "target": null, "ry": 0.1 }));
        a.push(0, 120, &json!({ "kind": "scroll", "target": null, "ry": 0.4 }));
        let done = a.flush_due(1000);
        assert_eq!(done.len(), 2);
        let wheel = done.iter().find(|a| a.kind == ActionKind::Wheel).unwrap();
        assert_eq!(wheel.evt["events"].as_array().unwrap().len(), 2);
        let scroll = done.iter().find(|a| a.kind == ActionKind::Scroll).unwrap();
        let events = scroll.evt["events"].as_array().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["evt"]["ry"], 0.4);
        assert_eq!(scroll.label, "scroll the page");
    }

    #[test]
    fn a_new_press_closes_a_release_that_never_came() {
        let mut a = Assembler::default();
        a.push(0, 0, &pointer("down", desc("button", "A")));
        let out = actions(a.push(0, 500, &pointer("down", desc("button", "B"))));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].label, "click button \u{201c}A\u{201d}");
        assert_eq!(a.flush_all(600).len(), 1, "B is still open");
    }

    #[test]
    fn leaving_a_field_with_what_was_typed_is_not_another_step() {
        let field = json!({ "tag": "input", "name": "name" });
        let typed = |v: &str| json!({ "kind": "value", "target": field, "value": v });
        let mut a = Assembler::default();
        a.push(0, 0, &typed("Bolt 9"));
        assert_eq!(a.flush_due(VALUE_IDLE_MS).len(), 1, "the typing");
        let mut commit = typed("Bolt 9");
        commit["commit"] = json!(true);
        assert!(a.push(0, 2000, &commit).is_empty(), "the field's change, same value: nothing new");
        assert!(a.flush_all(5000).is_empty());
        let mut edited = typed("Bolt 10");
        edited["commit"] = json!(true);
        assert_eq!(a.push(0, 6000, &edited), vec![Assembled::Busy { pane: 0 }], "a new value is a new step");
        assert_eq!(a.flush_all(6000)[0].kind, ActionKind::Value);
    }

    // ----- the machine -----

    fn click(pane: usize, at: u64) -> Action {
        Action { at_ms: at, pane, kind: ActionKind::Click, label: "click".into(), evt: Value::Null, url: None }
    }

    fn probes(fx: &[Effect]) -> Vec<(usize, u64)> {
        fx.iter().filter_map(|e| match e { Effect::Probe { pane, probe } => Some((*pane, *probe)), _ => None }).collect()
    }

    #[test]
    fn a_batch_settles_once_after_its_last_action() {
        let mut m = Machine::new(2, SettleSpec::default());
        assert!(m.on(0, Input::Also { action: click(0, 0) }).is_empty(), "nothing settles yet");
        assert!(!m.settling());
        let asked = probes(&m.on(0, Input::Action { action: click(0, 0), sent: vec![], expect_load: false }));
        assert_eq!(asked.len(), 2);
        answer(&mut m, 10, 0, asked[0].1);
        let step = finished(&answer(&mut m, 10, 1, asked[1].1)).expect("both answered");
        assert_eq!(step.actions.len(), 2);
        assert!(!step.merged, "one batch, not activity during a settle");
    }

    #[test]
    fn a_staggered_follower_gets_longer_to_land() {
        let mut m = Machine::new(2, SettleSpec::default());
        m.set_landing_ms(LANDING_MS + 6000);
        m.on(0, Input::Action { action: click(0, 0), sent: vec![(1, 5)], expect_load: false });
        assert!(probes(&m.on(LANDING_MS, Input::Tick)).is_empty(), "still landing");
        assert_eq!(probes(&m.on(LANDING_MS + 6000, Input::Tick)).len(), 1);
        m.set_landing_ms(10);
        assert_eq!(m.landing_ms, LANDING_MS, "never shorter than LANDING_MS");
    }

    fn finished(fx: &[Effect]) -> Option<FinishedStep> {
        fx.iter().find_map(|e| match e { Effect::Finished(s) => Some(s.clone()), _ => None })
    }

    fn answer(m: &mut Machine, now: u64, pane: usize, probe: u64) -> Vec<Effect> {
        let fx = m.on(now, Input::Probed { pane, probe, result: json!({ "url": "https://a.example/" }) });
        assert!(fx.contains(&Effect::Snap { pane, probe }));
        m.on(now, Input::Shot { pane, probe, ok: true })
    }

    #[test]
    fn the_start_checkpoint_settles_every_pane_and_finishes_step_zero() {
        let mut m = Machine::new(3, SettleSpec::default());
        let fx = m.on(0, Input::Checkpoint { label: "start".into() });
        let asked = probes(&fx);
        assert_eq!(asked.iter().map(|(p, _)| *p).collect::<Vec<_>>(), vec![0, 1, 2]);
        assert!(fx.iter().any(|e| matches!(e, Effect::Wake { .. })));
        answer(&mut m, 100, 0, asked[0].1);
        answer(&mut m, 120, 1, asked[1].1);
        let fx = answer(&mut m, 150, 2, asked[2].1);
        let step = finished(&fx).expect("all three answered");
        assert_eq!(step.seq, 0);
        assert_eq!(step.snapped_ms, 150);
        assert_eq!(step.actions[0].kind, ActionKind::Checkpoint);
        assert!(step.panes.iter().all(|p| matches!(p, PaneOutcome::Probed { shot: true, .. })));
        assert_eq!(m.current_seq(), None);
    }

    #[test]
    fn followers_settle_only_once_their_actions_land() {
        let mut m = Machine::new(2, SettleSpec::default());
        m.on(0, Input::Activity { pane: 0 });
        let fx = m.on(80, Input::Action { action: click(0, 0), sent: vec![(1, 77)], expect_load: false });
        assert_eq!(probes(&fx).iter().map(|(p, _)| *p).collect::<Vec<_>>(), vec![0], "the leader at once");
        let fx = m.on(120, Input::Landed { pane: 1, id: 77 });
        assert_eq!(probes(&fx).iter().map(|(p, _)| *p).collect::<Vec<_>>(), vec![1], "the follower once landed");
    }

    #[test]
    fn a_follower_that_never_lands_settles_at_the_landing_deadline() {
        let mut m = Machine::new(2, SettleSpec::default());
        m.on(0, Input::Action { action: click(0, 0), sent: vec![(1, 5)], expect_load: false });
        assert!(probes(&m.on(LANDING_MS - 1, Input::Tick)).is_empty());
        assert_eq!(probes(&m.on(LANDING_MS, Input::Tick)).len(), 1);
    }

    #[test]
    fn activity_while_settling_merges_and_starts_over() {
        let mut m = Machine::new(2, SettleSpec::default());
        let fx = m.on(0, Input::Action { action: click(0, 0), sent: vec![], expect_load: false });
        let first = probes(&fx);
        m.on(100, Input::Activity { pane: 0 });
        assert!(!m.settling());
        // The old probes' answers are stale now.
        assert!(m.on(150, Input::Probed { pane: 0, probe: first[0].1, result: Value::Null }).is_empty());
        let fx = m.on(200, Input::Action { action: click(0, 190), sent: vec![], expect_load: false });
        let second = probes(&fx);
        assert_eq!(second.len(), 2);
        assert!(second.iter().all(|(_, id)| !first.iter().any(|(_, old)| old == id)));
        answer(&mut m, 300, 0, second[0].1);
        let step = finished(&answer(&mut m, 310, 1, second[1].1)).unwrap();
        assert!(step.merged);
        assert_eq!(step.actions.len(), 2);
        assert_eq!(step.seq, 0);
    }

    #[test]
    fn navigation_waits_for_each_new_page() {
        let mut m = Machine::new(2, SettleSpec::default());
        let nav = Action { at_ms: 0, pane: 0, kind: ActionKind::Navigate, label: "go".into(), evt: Value::Null, url: Some("https://a.example/x".into()) };
        let fx = m.on(0, Input::Action { action: nav, sent: vec![], expect_load: true });
        assert!(probes(&fx).is_empty(), "nobody probes the page being left");
        assert_eq!(probes(&m.on(400, Input::PageReplaced { pane: 1 })).iter().map(|(p, _)| *p).collect::<Vec<_>>(), vec![1]);
        assert_eq!(probes(&m.on(LOAD_START_MS, Input::Tick)).iter().map(|(p, _)| *p).collect::<Vec<_>>(), vec![0], "the slow one starts at the deadline");
    }

    #[test]
    fn a_page_replaced_mid_probe_is_probed_again() {
        let mut m = Machine::new(1, SettleSpec::default());
        let first = probes(&m.on(0, Input::Action { action: click(0, 0), sent: vec![], expect_load: false }));
        let again = probes(&m.on(50, Input::PageReplaced { pane: 0 }));
        assert_eq!(again.len(), 1);
        assert_ne!(again[0].1, first[0].1);
        assert_eq!(m.probe_of(0), Some(again[0].1));
    }

    #[test]
    fn a_silent_pane_fails_at_the_deadline_and_a_gone_one_at_once() {
        let mut m = Machine::new(3, SettleSpec { quiet_ms: 500, timeout_ms: 2000 });
        m.on(0, Input::PaneGone { pane: 2, why: "closed".into() });
        let asked = probes(&m.on(0, Input::Checkpoint { label: "start".into() }));
        assert_eq!(asked.len(), 2, "the gone pane isn't asked");
        answer(&mut m, 100, 0, asked[0].1);
        let deadline = LANDING_MS.max(LOAD_START_MS) + 2000 + ANSWER_SLACK_MS;
        assert!(finished(&m.on(deadline - 1, Input::Tick)).is_none());
        let step = finished(&m.on(deadline, Input::Tick)).expect("the silent pane gave up");
        assert!(matches!(&step.panes[1], PaneOutcome::Failed(why) if why.contains("no answer")));
        assert_eq!(step.panes[2], PaneOutcome::Failed("the pane is gone".into()));
    }

    #[test]
    fn stale_and_foreign_answers_are_ignored() {
        let mut m = Machine::new(2, SettleSpec::default());
        let asked = probes(&m.on(0, Input::Checkpoint { label: "start".into() }));
        assert!(m.on(10, Input::Probed { pane: 1, probe: asked[0].1, result: Value::Null }).is_empty(), "pane 0's probe id from pane 1");
        assert!(m.on(10, Input::Shot { pane: 0, probe: asked[0].1, ok: true }).is_empty(), "a shot before its probe");
        assert!(m.on(10, Input::Landed { pane: 0, id: 99 }).is_empty());
    }

    #[test]
    fn a_gesture_that_never_ends_still_gets_its_snapshot() {
        let mut m = Machine::new(2, SettleSpec::default());
        let fx = m.on(0, Input::Activity { pane: 0 });
        assert!(fx.contains(&Effect::Wake { at_ms: COLLECT_MAX_MS }));
        assert!(probes(&m.on(COLLECT_MAX_MS - 1, Input::Tick)).is_empty());
        assert_eq!(probes(&m.on(COLLECT_MAX_MS, Input::Tick)).len(), 2);
    }

    #[test]
    fn steps_count_up() {
        let mut m = Machine::new(1, SettleSpec::default());
        let a = probes(&m.on(0, Input::Checkpoint { label: "start".into() }));
        assert_eq!(finished(&answer(&mut m, 10, 0, a[0].1)).unwrap().seq, 0);
        let b = probes(&m.on(20, Input::Action { action: click(0, 20), sent: vec![], expect_load: false }));
        assert_eq!(finished(&answer(&mut m, 30, 0, b[0].1)).unwrap().seq, 1);
    }

    #[test]
    fn probes_become_snapshots_with_secrets_and_sizes_bounded() {
        let probe = json!({
            "url": "https://app.example.com/devices/9?token=abc#x",
            "title": "  Devices \n list ",
            "settled": true, "elapsed_ms": 640, "hidden": false,
            "reasons": [],
            "controls": [
                { "role": "Button", "name": "  Delete\n device ", "state": ["disabled", "Disabled"] },
                { "role": "", "name": "no role" },
                { "name": "missing role" }
            ],
            "regions": [{ "name": "count", "text": " 12 \n devices " }, { "name": "gone", "text": null }],
            "dialogs": [{ "kind": "confirm", "text": "Delete?" }],
            "metrics": { "css_width": 499, "css_height": 700, "dpr": 2, "scroll_x": 0, "scroll_y": 120.5 }
        });
        let snap = pane_from_probe(1, &probe);
        assert_eq!(snap.url, "https://app.example.com/devices/9?token");
        assert_eq!(snap.title, "Devices list");
        assert_eq!(snap.controls, vec![Control { role: "button".into(), name: "Delete device".into(), state: vec!["disabled".into()] }]);
        assert_eq!(snap.regions[0].text.as_deref(), Some("12 devices"));
        assert_eq!(snap.regions[1].text, None);
        assert_eq!(snap.dialogs[0].kind, "confirm");
        assert!(snap.settle.settled);
        assert_eq!(snap.metrics.scroll_y, 120.5);
    }

    #[test]
    fn a_garbage_probe_is_an_empty_snapshot_not_a_panic() {
        let snap = pane_from_probe(0, &json!("nonsense"));
        assert_eq!(snap.url, "");
        assert!(snap.controls.is_empty());
        assert!(!snap.settle.settled);
        let many: Vec<Value> = (0..(MAX_CONTROLS + 5)).map(|i| json!({ "role": "link", "name": format!("l{i}") })).collect();
        let snap = pane_from_probe(0, &json!({ "controls": many }));
        assert_eq!(snap.controls.len(), MAX_CONTROLS);
        assert!(snap.controls_truncated);
        assert!(snap.settle.reasons.iter().any(|r| r.contains("aren't compared one by one")));
        let cut = pane_from_probe(0, &json!({ "controls": [{ "role": "link", "name": "a" }], "controls_truncated": true }));
        assert!(cut.controls_truncated, "the page says it stopped short");
        assert!(!pane_from_probe(0, &json!({ "controls": [] })).controls_truncated);
    }

    #[test]
    fn masks_keep_only_real_rectangles() {
        let masks = masks_from_probe(&json!({ "masks": [
            { "x": 1, "y": 2, "width": 30, "height": 4 },
            { "x": 1, "y": 2, "width": 0, "height": 4 },
            { "x": "a", "y": 2, "width": 3, "height": 4 },
            { "x": 1, "y": 2, "width": 3 }
        ]}));
        assert_eq!(masks, vec![MaskRect { x: 1.0, y: 2.0, width: 30.0, height: 4.0 }]);
    }

    #[test]
    fn labels_follow_mirrors_wording() {
        assert_eq!(label_of(&json!({ "tag": "button", "text": "Save" })), "button \u{201c}Save\u{201d}");
        assert_eq!(label_of(&json!({ "tag": "button", "aria": "Close" })), "button \u{201c}Close\u{201d}");
        assert_eq!(label_of(&json!({ "tag": "div", "test": ["data-testid", "chart"] })), "div[data-testid=chart]");
        assert_eq!(label_of(&json!({ "tag": "input", "name": "email" })), "input[name=email]");
        assert_eq!(label_of(&json!({ "tag": "div", "id": "app" })), "div#app");
        assert_eq!(label_of(&json!({ "tag": "span" })), "span");
        assert_eq!(label_of(&Value::Null), "the page");
    }
}
