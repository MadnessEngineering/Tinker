//! The checks: what differs between a step's panes, and between a pane and
//! the same pane in a baseline run. Pure functions over snapshots, so they run
//! on the writer thread and in tests. Spec allowances are applied afterwards
//! (spec::apply_allowances); these functions report every difference.
//!
//! # Reference pane
//!
//! Panes are compared with the step's leader (`ctx.leader`), not with each
//! other pairwise: each other pane gets its own findings, which is what
//! role allowances need ("viewer may lack Delete"). A pane with `error` set
//! gets one `settle:error` finding and is left out of every other check; when
//! the leader itself has an error, the first pane without one is the
//! reference. The reference gets the findings that need no counterpart
//! (settle, server errors, missed actions), and the console errors and
//! dialogs it has that another pane doesn't: the pane being driven throwing
//! is news however clean the others are.
//!
//! # Findings, per check (keys are lowercase; `{t}` is a path template,
//! `{r}:{n}` a control's role and `normalize::name_key` of its name)
//!
//! - Settle: `settle:error` (Fail) for a pane with `error`; `settle:timeout`
//!   (Warn) for one whose settle didn't settle, message listing the reasons.
//! - Route: a pane whose path template differs from the reference's:
//!   `route:{t}` (Fail), detail `{path, template, reference_path}`. A pane on
//!   another route skips the controls check (the route finding explains it).
//! - Controls: counts per `(role, name_key)`. Fewer in a pane than in the
//!   reference: `controls:lacks:{r}:{n}`; more: `controls:extra:{r}:{n}`.
//!   Fail for interactive roles (button, link, textbox, searchbox, checkbox,
//!   radio, combobox, listbox, option, menuitem, menuitemcheckbox,
//!   menuitemradio, tab, switch, slider, spinbutton), Warn for the rest
//!   (headings, landmarks, img, row, columnheader...). For a key both have,
//!   differing `state` on the first occurrence: `controls:state:{r}:{n}`
//!   (Warn). Detail `{role, name, reference_count, count, state,
//!   reference_state}` with the raw name. More than 40 control findings for
//!   one pane: the first 40, then one `controls:more` (Warn) with the count.
//! - Api: calls whose path matches `spec.ignore_requests` (substring, or
//!   `/regex/` on path or template) are left out. Per `(method, template)`:
//!   only in the reference → `api:missing:{METHOD} {t}` (Warn); only in the
//!   pane → `api:extra:{METHOD} {t}` (Warn); status class differs (2xx, 3xx,
//!   4xx, 5xx; 304 counts as 2xx) → `api:status:{METHOD} {t}` (Fail); a
//!   call failed in the pane with no answer for its path there (a retry that
//!   got one doesn't count), while the reference answered the endpoint and
//!   didn't fail that path too → `api:failed:{METHOD} {t}` (Fail), and the
//!   same on the reference for its own such failures. Any 5xx
//!   anywhere, even in every pane, → `api:5xx:{METHOD} {t}` (Fail) on the
//!   panes that got it. Detail `{method, template, path, status,
//!   reference_status, error}`.
//! - Console: an error (by `normalized`) in a pane but not the reference →
//!   `console:{normalized, at most 80 chars}` (Fail), and the same on the
//!   reference for one it has that another pane doesn't; one in every
//!   checked pane → `console:all:{…}` (Warn) once, on all of them. A
//!   normalized text that itself starts `all:` gets a space after
//!   `console:`, so it never reads as the every-pane key. Detail `{kind,
//!   text}`.
//! - Values: per spec region. `same` and the text (whitespace collapsed)
//!   differs from the reference's → `values:{name}` (Fail); `differ` and it
//!   is the same → `values:{name}:same` (Fail), unless both are blank
//!   (nothing shown, so nothing leaked); missing (None) where the reference
//!   has it → `values:{name}:missing` (Warn). Detail `{region, text,
//!   reference_text}` (the texts are page data: the report shows them, keys
//!   never carry them).
//! - Dialogs: a dialog (kind and text) in a pane but not the reference →
//!   `dialogs:{kind}` (Warn), and the same on the reference for one another
//!   pane didn't get.
//! - Title: differs → `title` (Info; titles often carry names).
//! - Landing: a pane whose `landing` missed something → `landing:missed`
//!   (Warn), message from the first notice, detail `{sent, landed, missed}`.
//!
//! `compare_baseline` runs the same checks with the baseline's pane as the
//! reference, prefixes every key with `baseline:` and sets `against:
//! Baseline`, and words messages against the baseline ("Pane 2 (viewer) no
//! longer has button “Export”", "…has button “Export” it didn't have").
//! Console errors there only count when new (in `now`, not `then`).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::hash::Hash;

use regex::Regex;
use serde_json::{json, Value};

use super::model::{
    Against, ApiCall, CallOutcome, Check, ConsoleError, Control, Dialog, Finding, Landing, PaneSnapshot, RegionExpect,
    Severity, Spec, StepContext,
};
use super::normalize;
use super::pixels::DiffReport;
use super::spec::as_regex;

/// A pane on another screen can differ in hundreds of controls; past this many
/// the rest become one count, so the step's other findings stay in view.
const MAX_CONTROL_FINDINGS: usize = 40;

/// Messages stay one line; the detail keeps the whole name.
const NAME_CHARS: usize = 60;

/// Roles people act on: one missing or extra changes what a user can do, where
/// a heading or a landmark only changes what they see.
const INTERACTIVE_ROLES: &[&str] = &[
    "button",
    "link",
    "textbox",
    "searchbox",
    "checkbox",
    "radio",
    "combobox",
    "listbox",
    "option",
    "menuitem",
    "menuitemcheckbox",
    "menuitemradio",
    "tab",
    "switch",
    "slider",
    "spinbutton",
];

/// Every difference between the step's panes.
pub fn compare_panes(ctx: &StepContext, panes: &[PaneSnapshot], spec: &Spec) -> Vec<Finding> {
    let ignores = Ignores::new(spec);
    let seen: Vec<Option<Seen>> = panes.iter().map(|snap| snap.error.is_none().then(|| Seen::new(snap, &ignores))).collect();
    let checked: Vec<&Seen> = seen.iter().flatten().collect();
    let reference = checked.iter().copied().find(|candidate| candidate.snap.pane == ctx.leader).or_else(|| checked.first().copied());
    let mut findings = Vec::new();
    for (snap, seen) in panes.iter().zip(&seen) {
        if let Some(error) = &snap.error {
            findings.push(settle_error(ctx, snap, error, Against::Panes));
            continue;
        }
        let (Some(pane), Some(reference)) = (seen, reference) else { continue };
        findings.extend(settle_timeout(ctx, snap, Against::Panes));
        if std::ptr::eq(pane, reference) {
            reference_findings(ctx, reference, &checked, &mut findings);
        } else {
            Pair { ctx, spec, pane, reference, against: Against::Panes }.compare(&mut findings);
        }
        findings.extend(landing_missed(ctx, snap, Against::Panes));
    }
    if let Some(reference) = reference {
        findings.extend(console_in_every_pane(ctx, reference, &checked, panes.len()));
    }
    findings
}

/// Every difference between pane `now` and the same pane (`then`) in the
/// baseline run's matching step.
pub fn compare_baseline(ctx: &StepContext, now: &PaneSnapshot, then: &PaneSnapshot, spec: &Spec) -> Vec<Finding> {
    if let Some(error) = &now.error {
        return vec![settle_error(ctx, now, error, Against::Baseline)];
    }
    // The baseline's own report already says its pane couldn't be checked, and
    // an error there is no fault of this run's.
    if then.error.is_some() {
        return Vec::new();
    }
    let ignores = Ignores::new(spec);
    let (pane, reference) = (Seen::new(now, &ignores), Seen::new(then, &ignores));
    let mut findings = Vec::new();
    // compare_panes reports this run's timeouts, missed actions and server
    // errors whatever the baseline did; against the baseline only new ones are news.
    if then.settle.settled {
        findings.extend(settle_timeout(ctx, now, Against::Baseline));
    }
    Pair { ctx, spec, pane: &pane, reference: &reference, against: Against::Baseline }.compare(&mut findings);
    if !then.landing.as_ref().is_some_and(missed_something) {
        findings.extend(landing_missed(ctx, now, Against::Baseline));
    }
    findings
}

/// The finding for a visual diff of pane `pane` against the reference pane
/// (`against_pane: Some(index)`) or its baseline (`None`), if any:
/// `visual` / `baseline:visual` (Fail) when the changed fraction is over
/// `spec.visual.tolerance`; `visual:not_comparable` (Info) when the images
/// couldn't be compared (sizes differ), with the reason. Detail
/// `{fraction, changed_px, total_px, boxes, diff}` where `diff` is the diff
/// image's file name if one was written.
pub fn visual_finding(
    ctx: &StepContext,
    pane: usize,
    against_pane: Option<usize>,
    report: &DiffReport,
    diff_file: Option<&str>,
    spec: &Spec,
) -> Option<Finding> {
    let (against, other) = match against_pane {
        Some(index) => (Against::Panes, ctx.pane_name(index)),
        None => (Against::Baseline, "the baseline".to_string()),
    };
    let name = ctx.pane_name(pane);
    let mut detail = json!({
        "fraction": report.fraction,
        "changed_px": report.changed_px,
        "total_px": report.total_px,
        "boxes": report.boxes,
        "diff": diff_file,
    });
    if !report.comparable {
        let reason = report
            .reason
            .as_deref()
            .map(|reason| one_line(reason, 200))
            .filter(|reason| !reason.is_empty())
            .unwrap_or_else(|| "their sizes differ".to_string());
        if let Value::Object(fields) = &mut detail {
            fields.insert("reason".to_string(), json!(report.reason));
        }
        let message = format!("{name}'s screenshot couldn't be compared with {other}'s: {reason}");
        return Some(finding(Check::Visual, Severity::Info, vec![pane], against, "visual:not_comparable", message, detail));
    }
    // Asked this way round so a NaN fraction from a broken diff is never "over".
    let over = report.fraction > spec.visual.tolerance;
    if !over {
        return None;
    }
    let message = format!(
        "{name} looks different from {other}: {} of {} pixels changed ({}, tolerance {})",
        report.changed_px,
        report.total_px,
        percent(report.fraction),
        percent(spec.visual.tolerance)
    );
    Some(finding(Check::Visual, Severity::Fail, vec![pane], against, "visual", message, detail))
}

/// A finding with its key lowercased, and against the baseline prefixed
/// `baseline:` so allowances, dedupe and run-to-run comparisons tell the two apart.
fn finding(
    check: Check,
    severity: Severity,
    panes: Vec<usize>,
    against: Against,
    key: &str,
    message: String,
    detail: Value,
) -> Finding {
    let key = key.to_lowercase();
    let key = match against {
        Against::Panes => key,
        Against::Baseline => format!("baseline:{key}"),
    };
    Finding { check, severity, panes, against, message, key, detail, allowed_by: None }
}

/// A pane and what it is held up against: the step's reference pane, or the
/// same pane in the baseline run. The findings are the pane's alone, which is
/// what role allowances match on.
struct Pair<'a> {
    ctx: &'a StepContext,
    spec: &'a Spec,
    pane: &'a Seen<'a>,
    reference: &'a Seen<'a>,
    against: Against,
}

impl Pair<'_> {
    fn compare(&self, out: &mut Vec<Finding>) {
        if self.check_route(out) {
            self.check_controls(out);
        }
        self.check_api(out);
        self.check_console(out);
        self.check_values(out);
        self.check_dialogs(out);
        self.check_title(out);
    }

    fn name(&self) -> String {
        self.ctx.pane_name(self.pane.snap.pane)
    }

    fn reference_name(&self) -> String {
        match self.against {
            Against::Panes => self.ctx.pane_name(self.reference.snap.pane),
            Against::Baseline => "the baseline".to_string(),
        }
    }

    fn finding(&self, check: Check, severity: Severity, key: &str, message: String, detail: Value) -> Finding {
        finding(check, severity, vec![self.pane.snap.pane], self.against, key, message, detail)
    }

    /// Whether the pane is on the reference's route. When it isn't, its
    /// controls are bound to differ and the route finding already says why.
    fn check_route(&self, out: &mut Vec<Finding>) -> bool {
        let (path, template) = route(&self.pane.snap.url);
        let (reference_path, reference_template) = route(&self.reference.snap.url);
        if template == reference_template {
            return true;
        }
        let (shown, reference_shown) = (shown_path(&path), shown_path(&reference_path));
        let message = match self.against {
            Against::Panes => format!("{} is on {shown}, {} on {reference_shown}", self.name(), self.reference_name()),
            Against::Baseline => format!("{} is on {shown}; in the baseline it was on {reference_shown}", self.name()),
        };
        let detail = json!({ "path": path, "template": template, "reference_path": reference_path });
        out.push(self.finding(Check::Route, Severity::Fail, &format!("route:{template}"), message, detail));
        false
    }

    fn check_controls(&self, out: &mut Vec<Finding>) {
        // Lists cut short at different points would differ in their tails.
        let (mine, theirs) = (self.pane.snap.controls_truncated, self.reference.snap.controls_truncated);
        if mine || theirs {
            let who = if mine { self.name() } else { self.reference_name() };
            let message = format!("Controls not compared: {who} has more than its snapshot lists");
            let detail = json!({ "truncated": mine, "reference_truncated": theirs });
            out.push(self.finding(Check::Controls, Severity::Info, "controls:truncated", message, detail));
            return;
        }
        let ours = &self.pane.controls;
        let theirs = &self.reference.controls;
        let mut found = Vec::new();
        for group in &theirs.groups {
            let mine = ours.get(&group.key);
            if mine.map_or(0, |mine| mine.count()) < group.count() {
                found.push(self.control_finding(Difference::Lacks, group, mine, Some(group)));
            }
            if let Some(mine) = mine.filter(|mine| !same_state(&mine.first.state, &group.first.state)) {
                found.push(self.control_finding(Difference::State, mine, Some(mine), Some(group)));
            }
        }
        for group in &ours.groups {
            let reference = theirs.get(&group.key);
            if group.count() > reference.map_or(0, |reference| reference.count()) {
                found.push(self.control_finding(Difference::Extra, group, Some(group), reference));
            }
        }
        if found.len() > MAX_CONTROL_FINDINGS {
            let total = found.len();
            let more = total - MAX_CONTROL_FINDINGS;
            found.truncate(MAX_CONTROL_FINDINGS);
            let message = format!("{} has {more} more control differences from {}", self.name(), self.reference_name());
            let detail = json!({ "count": more, "total": total });
            found.push(self.finding(Check::Controls, Severity::Warn, "controls:more", message, detail));
        }
        out.extend(found);
    }

    /// `about` is the group the finding is about: the reference's for a
    /// control the pane lacks, the pane's otherwise.
    fn control_finding(
        &self,
        difference: Difference,
        about: &ControlGroup,
        mine: Option<&ControlGroup>,
        theirs: Option<&ControlGroup>,
    ) -> Finding {
        let (role, name_key) = &about.key;
        let control = about.first;
        let count = mine.map_or(0, |mine| mine.count());
        let reference_count = theirs.map_or(0, |theirs| theirs.count());
        let (kind, severity) = match difference {
            Difference::Lacks => ("lacks", role_severity(role)),
            Difference::Extra => ("extra", role_severity(role)),
            Difference::State => ("state", Severity::Warn),
        };
        let what = control_label(control);
        let name = self.name();
        let reference = self.reference_name();
        let baseline = self.against == Against::Baseline;
        let message = match difference {
            Difference::Lacks if count == 0 && baseline => format!("{name} no longer has {what}"),
            Difference::Lacks if count == 0 => format!("{name} lacks {what}"),
            Difference::Extra if reference_count == 0 && baseline => format!("{name} has {what} it didn't have"),
            Difference::Extra if reference_count == 0 => format!("{name} has {what} that {reference} lacks"),
            Difference::Lacks | Difference::Extra if baseline => {
                format!("{name} has {what} ×{count}; the baseline had ×{reference_count}")
            }
            Difference::Lacks | Difference::Extra => format!("{name} has {what} ×{count}, {reference} ×{reference_count}"),
            Difference::State => {
                let state = state_words(mine.map_or(&[], |mine| mine.first.state.as_slice()));
                let reference_state = state_words(theirs.map_or(&[], |theirs| theirs.first.state.as_slice()));
                if baseline {
                    format!("{name} has {what} {state}; the baseline had it {reference_state}")
                } else {
                    format!("{name} has {what} {state}; {reference} has it {reference_state}")
                }
            }
        };
        let detail = json!({
            "role": control.role,
            "name": control.name,
            "reference_count": reference_count,
            "count": count,
            "state": mine.map(|mine| &mine.first.state),
            "reference_state": theirs.map(|theirs| &theirs.first.state),
        });
        self.finding(Check::Controls, severity, &format!("controls:{kind}:{role}:{name_key}"), message, detail)
    }

    fn check_api(&self, out: &mut Vec<Finding>) {
        let ours = &self.pane.api;
        let theirs = &self.reference.api;
        let (name, reference_name) = (self.name(), self.reference_name());
        for endpoint in &theirs.groups {
            if ours.get(&endpoint.key).is_some() {
                continue;
            }
            let shown = endpoint.shown();
            let message = match self.against {
                Against::Panes => format!("{name} didn't call {shown}; {reference_name} did"),
                Against::Baseline => format!("{name} no longer calls {shown}"),
            };
            let detail = api_detail(endpoint, endpoint.first.path.as_str(), None, endpoint.first_status(), None);
            out.push(self.finding(Check::Api, Severity::Warn, &format!("api:missing:{}", endpoint.label()), message, detail));
        }
        for endpoint in &ours.groups {
            let shown = endpoint.shown();
            let error = endpoint.failure().map(|(error, _)| error);
            let reference = theirs.get(&endpoint.key);
            match reference {
                None => {
                    let message = match self.against {
                        Against::Panes => format!("{name} called {shown}; {reference_name} didn't"),
                        Against::Baseline => format!("{name} now calls {shown}; the baseline didn't"),
                    };
                    let detail = api_detail(endpoint, endpoint.first.path.as_str(), endpoint.first_status(), None, error);
                    out.push(self.finding(Check::Api, Severity::Warn, &format!("api:extra:{}", endpoint.label()), message, detail));
                }
                Some(reference) => {
                    if let Some((error, call)) = endpoint.failed_where_answered(reference) {
                        let reference_status = reference.status_for(&call.path);
                        let message = format!(
                            "{name}'s {shown} failed ({}); {reference_name} got {}",
                            one_line(error, 80),
                            got(reference_status)
                        );
                        let detail = api_detail(endpoint, &call.path, None, reference_status, Some(error));
                        out.push(self.finding(Check::Api, Severity::Fail, &format!("api:failed:{}", endpoint.label()), message, detail));
                    }
                    let (classes, reference_classes) = (endpoint.classes(), reference.classes());
                    if !classes.is_empty() && !reference_classes.is_empty() && classes != reference_classes {
                        let telling = (endpoint.telling_status(&reference_classes), reference.telling_status(&classes));
                        if let (Some((status, call)), Some((reference_status, _))) = telling {
                            let message = format!("{name} got {status} for {shown}; {reference_name} got {reference_status}");
                            let detail = api_detail(endpoint, &call.path, Some(status), Some(reference_status), error);
                            out.push(self.finding(Check::Api, Severity::Fail, &format!("api:status:{}", endpoint.label()), message, detail));
                        }
                    }
                }
            }
            let new = match self.against {
                Against::Panes => true,
                Against::Baseline => reference.is_none_or(|reference| reference.server_error().is_none()),
            };
            if new {
                out.extend(server_error(self.ctx, self.pane.snap.pane, self.against, endpoint, reference));
            }
        }
    }

    fn check_console(&self, out: &mut Vec<Finding>) {
        let theirs = &self.reference.console;
        for group in self.pane.console.groups.iter().filter(|group| theirs.get(&group.key).is_none()) {
            let error = group.first;
            let (a_kind, kind) = kind_words(&error.kind);
            let text = quote(&error.text, 120);
            let message = match self.against {
                Against::Panes => format!("{} has {a_kind} {} doesn't: {text}", self.name(), self.reference_name()),
                Against::Baseline => format!("{} has a new {kind}: {text}", self.name()),
            };
            out.push(self.finding(Check::Console, Severity::Fail, &console_key(&group.key), message, console_detail(error)));
        }
    }

    fn check_values(&self, out: &mut Vec<Finding>) {
        let (name, reference_name) = (self.name(), self.reference_name());
        for region in &self.spec.regions {
            // `differ` is about users not seeing each other's data. The same user in an
            // earlier run should see the same, so against the baseline such a region
            // only counts when it went missing.
            let expect = match (region.expect, self.against) {
                (RegionExpect::Any, _) => continue,
                (RegionExpect::Differ, Against::Baseline) => None,
                (expect @ (RegionExpect::Same | RegionExpect::Differ), _) => Some(expect),
            };
            let Some(reference_text) = region_text(self.reference.snap, &region.name) else { continue };
            let text = region_text(self.pane.snap, &region.name);
            let label = one_line(&region.name, NAME_CHARS);
            let key_name = normalize::collapse_whitespace(&region.name);
            let reference_shown = quote(reference_text, NAME_CHARS);
            let (key, severity, message) = match text {
                None => {
                    let message = match self.against {
                        Against::Panes => format!("{name} shows nothing for {label}, {reference_name} shows {reference_shown}"),
                        Against::Baseline => format!("{name} shows nothing for {label}; the baseline showed {reference_shown}"),
                    };
                    (format!("values:{key_name}:missing"), Severity::Warn, message)
                }
                Some(text) => {
                    let shown_text = normalize::collapse_whitespace(text);
                    let same = shown_text == normalize::collapse_whitespace(reference_text);
                    match (expect, same) {
                        (Some(RegionExpect::Same), false) => {
                            let shown = quote(text, NAME_CHARS);
                            let message = match self.against {
                                Against::Panes => format!("{name} shows {shown} for {label}, {reference_name} shows {reference_shown}"),
                                Against::Baseline => format!("{name} shows {shown} for {label}; the baseline showed {reference_shown}"),
                            };
                            (format!("values:{key_name}"), Severity::Fail, message)
                        }
                        // An element that matched but is blank in both (a skeleton, a header
                        // not rendered yet) showed nobody's data.
                        (Some(RegionExpect::Differ), true) if !shown_text.is_empty() => {
                            let message = format!("{name} shows the same {label} as {reference_name}: {reference_shown}");
                            (format!("values:{key_name}:same"), Severity::Fail, message)
                        }
                        (Some(RegionExpect::Same), true) | (Some(RegionExpect::Differ), _) | (Some(RegionExpect::Any), _) | (None, _) => {
                            continue
                        }
                    }
                }
            };
            let detail = json!({ "region": region.name, "text": text, "reference_text": reference_text });
            out.push(self.finding(Check::Values, severity, &key, message, detail));
        }
    }

    fn check_dialogs(&self, out: &mut Vec<Finding>) {
        let theirs = &self.reference.dialogs;
        for group in self.pane.dialogs.groups.iter().filter(|group| theirs.get(&group.key).is_none()) {
            let what = dialog_words(group);
            let message = match self.against {
                Against::Panes => format!("{} got {what} that {} didn't", self.name(), self.reference_name()),
                Against::Baseline => format!("{} got {what} it didn't get in the baseline", self.name()),
            };
            out.push(self.finding(Check::Dialogs, Severity::Warn, &dialog_key(group), message, dialog_detail(group.first)));
        }
    }

    fn check_title(&self, out: &mut Vec<Finding>) {
        let title = normalize::collapse_whitespace(&self.pane.snap.title);
        let reference_title = normalize::collapse_whitespace(&self.reference.snap.title);
        if title == reference_title {
            return;
        }
        let (shown, reference_shown) = (quote(&title, 80), quote(&reference_title, 80));
        let message = match self.against {
            Against::Panes => format!("{} is titled {shown}; {} is titled {reference_shown}", self.name(), self.reference_name()),
            Against::Baseline => format!("{} is titled {shown}; it was {reference_shown} in the baseline", self.name()),
        };
        let detail = json!({ "title": self.pane.snap.title, "reference_title": self.reference.snap.title });
        out.push(self.finding(Check::Title, Severity::Info, "title", message, detail));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Difference {
    Lacks,
    Extra,
    State,
}

fn settle_error(ctx: &StepContext, snap: &PaneSnapshot, error: &str, against: Against) -> Finding {
    let name = ctx.pane_name(snap.pane);
    let why = one_line(error, 200);
    let checked = match against {
        Against::Panes => format!("{name} couldn't be checked"),
        Against::Baseline => format!("{name} couldn't be checked against the baseline"),
    };
    let message = if why.is_empty() { checked } else { format!("{checked}: {why}") };
    finding(Check::Settle, Severity::Fail, vec![snap.pane], against, "settle:error", message, json!({ "error": error }))
}

fn settle_timeout(ctx: &StepContext, snap: &PaneSnapshot, against: Against) -> Option<Finding> {
    let settle = &snap.settle;
    if settle.settled {
        return None;
    }
    let mut message = format!("{} didn't settle within {} ms", ctx.pane_name(snap.pane), settle.elapsed_ms);
    if against == Against::Baseline {
        message.push_str(" (it did in the baseline)");
    }
    if !settle.reasons.is_empty() {
        message.push_str("; still busy: ");
        message.push_str(&one_line(&settle.reasons.join(", "), 200));
    }
    if settle.hidden {
        message.push_str("; its page was hidden, so its timers ran slow");
    }
    let detail = json!({ "elapsed_ms": settle.elapsed_ms, "reasons": settle.reasons, "hidden": settle.hidden });
    Some(finding(Check::Settle, Severity::Warn, vec![snap.pane], against, "settle:timeout", message, detail))
}

fn missed_something(landing: &Landing) -> bool {
    !landing.missed.is_empty() || landing.landed < landing.sent
}

fn landing_missed(ctx: &StepContext, snap: &PaneSnapshot, against: Against) -> Option<Finding> {
    let landing = snap.landing.as_ref().filter(|landing| missed_something(landing))?;
    let what = match landing.missed.first() {
        Some(notice) => match landing.missed.len().saturating_sub(1) {
            0 => one_line(notice, 160),
            more => format!("{} (and {more} more)", one_line(notice, 160)),
        },
        None => format!("{} of {} actions landed", landing.landed, landing.sent),
    };
    let name = ctx.pane_name(snap.pane);
    let message = match against {
        Against::Panes => format!("{name} couldn't follow: {what}"),
        Against::Baseline => format!("{name} couldn't follow, though it could in the baseline: {what}"),
    };
    let detail = json!({ "sent": landing.sent, "landed": landing.landed, "missed": landing.missed });
    Some(finding(Check::Landing, Severity::Warn, vec![snap.pane], against, "landing:missed", message, detail))
}

/// The `api:5xx` finding for one of a pane's endpoints, if it got a server
/// error: a failure even when every pane gets one, so not a comparison.
fn server_error(
    ctx: &StepContext,
    pane: usize,
    against: Against,
    endpoint: &Endpoint,
    reference: Option<&Endpoint>,
) -> Option<Finding> {
    let (status, call) = endpoint.server_error()?;
    let name = ctx.pane_name(pane);
    let shown = endpoint.shown();
    let message = match against {
        Against::Panes => format!("{name} got server error {status} from {shown}"),
        Against::Baseline => format!("{name} got server error {status} from {shown}; the baseline didn't"),
    };
    let reference_status = reference.and_then(|reference| reference.first_status());
    let error = endpoint.failure().map(|(error, _)| error);
    let detail = api_detail(endpoint, &call.path, Some(status), reference_status, error);
    Some(finding(Check::Api, Severity::Fail, vec![pane], against, &format!("api:5xx:{}", endpoint.label()), message, detail))
}

/// The reference's own findings in a step: its server errors, and the console
/// errors and dialogs it has that some other checked pane doesn't (one in
/// every pane is console_in_every_pane's).
fn reference_findings(ctx: &StepContext, reference: &Seen, checked: &[&Seen], out: &mut Vec<Finding>) {
    let pane = reference.snap.pane;
    for endpoint in &reference.api.groups {
        out.extend(server_error(ctx, pane, Against::Panes, endpoint, None));
    }
    let others: Vec<&Seen> = checked.iter().copied().filter(|other| !std::ptr::eq(*other, reference)).collect();
    let name = ctx.pane_name(pane);
    // The reference's own calls that failed where other panes got an answer.
    for endpoint in &reference.api.groups {
        let answered: Vec<(usize, &Endpoint)> = others
            .iter()
            .filter_map(|other| other.api.get(&endpoint.key).map(|theirs| (other.snap.pane, theirs)))
            .filter(|(_, theirs)| endpoint.failed_where_answered(theirs).is_some())
            .collect();
        let Some(&(_, first)) = answered.first() else { continue };
        let Some((error, call)) = endpoint.failed_where_answered(first) else { continue };
        let their_status = first.status_for(&call.path);
        let who: Vec<usize> = answered.iter().map(|(other, _)| *other).collect();
        let message = format!("{name}'s {} failed ({}); {} got {}", endpoint.shown(), one_line(error, 80), pane_names(ctx, &who), got(their_status));
        let detail = api_detail(endpoint, &call.path, None, their_status, Some(error));
        out.push(finding(Check::Api, Severity::Fail, vec![pane], Against::Panes, &format!("api:failed:{}", endpoint.label()), message, detail));
    }
    for group in &reference.console.groups {
        let lacking = panes_without(&others, |other| other.console.get(&group.key).is_some());
        if lacking.is_empty() {
            continue;
        }
        let error = group.first;
        let (a_kind, _) = kind_words(&error.kind);
        let verb = if lacking.len() == 1 { "doesn't" } else { "don't" };
        let message = format!("{name} has {a_kind} {} {verb}: {}", pane_names(ctx, &lacking), quote(&error.text, 120));
        out.push(finding(Check::Console, Severity::Fail, vec![pane], Against::Panes, &console_key(&group.key), message, console_detail(error)));
    }
    for group in &reference.dialogs.groups {
        let lacking = panes_without(&others, |other| other.dialogs.get(&group.key).is_some());
        if lacking.is_empty() {
            continue;
        }
        let message = format!("{name} got {} that {} didn't", dialog_words(group), pane_names(ctx, &lacking));
        out.push(finding(Check::Dialogs, Severity::Warn, vec![pane], Against::Panes, &dialog_key(group), message, dialog_detail(group.first)));
    }
}

/// Console errors every checked pane has. They aren't a difference, but an
/// error everyone gets is still worth a look, so one warning on all of them.
/// `total` counts the panes left out for errors too, so the message never
/// says "every pane" about a step where some couldn't be checked.
fn console_in_every_pane(ctx: &StepContext, reference: &Seen, checked: &[&Seen], total: usize) -> Vec<Finding> {
    let panes: Vec<usize> = checked.iter().map(|seen| seen.snap.pane).collect();
    let who = match panes.as_slice() {
        [only] => format!("{} has", ctx.pane_name(*only)),
        _ if panes.len() == total => "Every pane has".to_string(),
        _ => format!("{} have", pane_names(ctx, &panes)),
    };
    let mut findings = Vec::new();
    for group in reference.console.groups.iter().filter(|group| checked.iter().all(|seen| seen.console.get(&group.key).is_some())) {
        let error = group.first;
        let (a_kind, _) = kind_words(&error.kind);
        let message = format!("{who} {a_kind}: {}", quote(&error.text, 120));
        let key = format!("console:all:{}", normalize::truncate_chars(&group.key, 80));
        findings.push(finding(Check::Console, Severity::Warn, panes.clone(), Against::Panes, &key, message, console_detail(error)));
    }
    findings
}

/// The indexes of the panes that haven't got what `has` looks for.
fn panes_without(panes: &[&Seen], has: impl Fn(&Seen) -> bool) -> Vec<usize> {
    panes.iter().filter(|seen| !has(seen)).map(|seen| seen.snap.pane).collect()
}

/// `Pane 2 (editor)`, `Pane 2 (editor) and Pane 3 (viewer)`, `Pane 1, Pane 2 and Pane 3`.
fn pane_names(ctx: &StepContext, panes: &[usize]) -> String {
    let names: Vec<String> = panes.iter().map(|&pane| ctx.pane_name(pane)).collect();
    match names.split_last() {
        None => String::new(),
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
    }
}

/// A pane's own console key, set apart from the every-pane `console:all:`
/// family when the page's message itself starts `all:`, so an allowance for
/// shared noise can't cover a difference.
fn console_key(normalized: &str) -> String {
    let text = normalize::truncate_chars(normalized, 80);
    if text.to_lowercase().starts_with("all:") {
        format!("console: {text}")
    } else {
        format!("console:{text}")
    }
}

fn console_detail(error: &ConsoleError) -> Value {
    json!({ "kind": error.kind, "text": error.text })
}

/// Items grouped by a comparison key, the groups in the order their first item
/// appears (document order for controls, call order for the API).
struct Grouped<'a, K, T> {
    groups: Vec<Group<'a, K, T>>,
    index: HashMap<K, usize>,
}

struct Group<'a, K, T> {
    key: K,
    /// It stands for the group in messages and details.
    first: &'a T,
    rest: Vec<&'a T>,
}

impl<'a, K: Hash + Eq + Clone, T> Grouped<'a, K, T> {
    fn new(items: impl IntoIterator<Item = (K, &'a T)>) -> Self {
        let mut grouped = Grouped { groups: Vec::new(), index: HashMap::new() };
        for (key, item) in items {
            match grouped.index.get(&key).copied() {
                Some(at) => {
                    if let Some(group) = grouped.groups.get_mut(at) {
                        group.rest.push(item);
                    }
                }
                None => {
                    grouped.index.insert(key.clone(), grouped.groups.len());
                    grouped.groups.push(Group { key, first: item, rest: Vec::new() });
                }
            }
        }
        grouped
    }

    fn get(&self, key: &K) -> Option<&Group<'a, K, T>> {
        self.index.get(key).and_then(|&at| self.groups.get(at))
    }
}

impl<'a, K, T> Group<'a, K, T> {
    fn count(&self) -> usize {
        1 + self.rest.len()
    }

    fn items(&self) -> impl Iterator<Item = &'a T> + '_ {
        std::iter::once(self.first).chain(self.rest.iter().copied())
    }
}

/// A checked pane with its items grouped the way the checks compare them,
/// built once however many comparisons the pane takes part in.
struct Seen<'a> {
    snap: &'a PaneSnapshot,
    controls: Grouped<'a, (String, String), Control>,
    api: Grouped<'a, (String, String), ApiCall>,
    console: ConsoleErrors<'a>,
    dialogs: Grouped<'a, (String, String), Dialog>,
}

impl<'a> Seen<'a> {
    fn new(snap: &'a PaneSnapshot, ignores: &Ignores) -> Self {
        Seen { snap, controls: controls(snap), api: endpoints(snap, ignores), console: console_errors(snap), dialogs: dialogs(snap) }
    }
}

/// `spec.ignore_requests` compiled once per comparison: spec::ignores_request
/// compiles each `/regex/` again for every call it looks at, which at a few
/// hundred calls a pane takes seconds a step on the writer thread.
struct Ignores(Vec<Ignore>);

enum Ignore {
    Literal(String),
    Regex(Regex),
}

impl Ignores {
    /// What spec::ignores_request decides, pattern for pattern: an empty
    /// literal and a regex that doesn't compile ignore nothing.
    fn new(spec: &Spec) -> Self {
        let patterns = spec.ignore_requests.iter().filter_map(|pattern| match as_regex(pattern) {
            Some(Ok(re)) => Some(Ignore::Regex(re)),
            Some(Err(_)) => None,
            None if pattern.is_empty() => None,
            None => Some(Ignore::Literal(pattern.clone())),
        });
        Ignores(patterns.collect())
    }

    fn ignores(&self, path: &str, template: &str) -> bool {
        self.0.iter().any(|pattern| match pattern {
            Ignore::Literal(text) => path.contains(text.as_str()) || template.contains(text.as_str()),
            Ignore::Regex(re) => re.is_match(path) || re.is_match(template),
        })
    }
}

/// Controls by role (lowercase) and `normalize::name_key`.
type ControlGroup<'a> = Group<'a, (String, String), Control>;

fn controls(snap: &PaneSnapshot) -> Grouped<'_, (String, String), Control> {
    Grouped::new(
        snap.controls.iter().map(|control| ((control.role.trim().to_lowercase(), normalize::name_key(&control.name)), control)),
    )
}

fn role_severity(role: &str) -> Severity {
    if INTERACTIVE_ROLES.contains(&role) {
        Severity::Fail
    } else {
        Severity::Warn
    }
}

fn same_state(a: &[String], b: &[String]) -> bool {
    let flags = |state: &[String]| state.iter().map(|flag| flag.trim().to_lowercase()).collect::<BTreeSet<_>>();
    flags(a) == flags(b)
}

fn state_words(state: &[String]) -> String {
    if state.is_empty() {
        "with no state flags".to_string()
    } else {
        one_line(&state.join(", "), 80)
    }
}

/// `button “Delete device”`.
fn control_label(control: &Control) -> String {
    let name = quote(&control.name, NAME_CHARS);
    match control.role.trim() {
        "" => name,
        role => format!("{} {name}", one_line(role, 40)),
    }
}

/// One endpoint's calls in a pane, keyed by method (uppercase) and path template.
type Endpoint<'a> = Group<'a, (String, String), ApiCall>;

/// A pane's calls by endpoint, without the requests the spec ignores.
fn endpoints<'a>(snap: &'a PaneSnapshot, ignores: &Ignores) -> Grouped<'a, (String, String), ApiCall> {
    Grouped::new(snap.api.iter().filter_map(|call| {
        let template =
            if call.template.trim().is_empty() { normalize::path_template(&call.path) } else { call.template.clone() };
        if ignores.ignores(&call.path, &template) {
            return None;
        }
        Some(((call.method.trim().to_ascii_uppercase(), template), call))
    }))
}

impl<'a> Endpoint<'a> {
    /// `GET /api/devices/:id`.
    fn label(&self) -> String {
        format!("{} {}", self.key.0, self.key.1)
    }

    fn shown(&self) -> String {
        one_line(&self.label(), 140)
    }

    fn statuses(&self) -> impl Iterator<Item = (u16, &'a ApiCall)> + '_ {
        self.items().filter(|call| matches!(call.outcome, CallOutcome::Done)).filter_map(|call| Some((call.status?, call)))
    }

    fn classes(&self) -> BTreeSet<u16> {
        self.statuses().map(|(status, _)| status_class(status)).collect()
    }

    /// The first status whose class `other` hasn't got (else the first), so an
    /// allowance's `status` sees the one that made the difference.
    fn telling_status(&self, other: &BTreeSet<u16>) -> Option<(u16, &'a ApiCall)> {
        self.statuses().find(|(status, _)| !other.contains(&status_class(*status))).or_else(|| self.statuses().next())
    }

    fn first_status(&self) -> Option<u16> {
        self.statuses().next().map(|(status, _)| status)
    }

    /// The status it got for `path`, else its first: when both panes made the
    /// same request, the answer to that one is the telling comparison.
    fn status_for(&self, path: &str) -> Option<u16> {
        self.statuses().find(|(_, call)| call.path == path).or_else(|| self.statuses().next()).map(|(status, _)| status)
    }

    fn answered(&self) -> bool {
        self.items().any(|call| matches!(call.outcome, CallOutcome::Done))
    }

    /// Its failed calls whose path never got an answer. A retry or an aborted
    /// duplicate that was answered still got the pane its data, while another
    /// record's call under the same template is a request of its own.
    fn unanswered_failures(&self) -> Vec<(&'a str, &'a ApiCall)> {
        let answered: HashSet<&str> =
            self.items().filter(|call| matches!(call.outcome, CallOutcome::Done)).map(|call| call.path.as_str()).collect();
        self.items()
            .filter_map(|call| match &call.outcome {
                CallOutcome::Failed { error } if !answered.contains(call.path.as_str()) => Some((error.as_str(), call)),
                CallOutcome::Failed { .. } | CallOutcome::Done | CallOutcome::Pending | CallOutcome::Abandoned => None,
            })
            .collect()
    }

    /// The first of its calls that failed for good where `reference` got an
    /// answer: the reference answered the endpoint and didn't fail that path as
    /// well (one request failing in both is no difference).
    fn failed_where_answered(&self, reference: &Endpoint) -> Option<(&'a str, &'a ApiCall)> {
        if !reference.answered() {
            return None;
        }
        let failed_there: HashSet<&str> =
            reference.unanswered_failures().into_iter().map(|(_, call)| call.path.as_str()).collect();
        self.unanswered_failures().into_iter().find(|(_, call)| !failed_there.contains(call.path.as_str()))
    }

    fn failure(&self) -> Option<(&'a str, &'a ApiCall)> {
        self.items().find_map(|call| match &call.outcome {
            CallOutcome::Failed { error } => Some((error.as_str(), call)),
            CallOutcome::Done | CallOutcome::Pending | CallOutcome::Abandoned => None,
        })
    }

    fn server_error(&self) -> Option<(u16, &'a ApiCall)> {
        self.statuses().find(|(status, _)| (500..600).contains(status))
    }
}

/// 304 Not Modified is the cache answering for a 200, so it counts as one.
fn status_class(status: u16) -> u16 {
    if status == 304 {
        2
    } else {
        status / 100
    }
}

fn api_detail(endpoint: &Endpoint, path: &str, status: Option<u16>, reference_status: Option<u16>, error: Option<&str>) -> Value {
    json!({
        "method": endpoint.key.0,
        "template": endpoint.key.1,
        "path": path,
        "status": status,
        "reference_status": reference_status,
        "error": error,
    })
}

fn got(status: Option<u16>) -> String {
    status.map_or_else(|| "an answer".to_string(), |status| status.to_string())
}

/// Console errors by normalized message.
type ConsoleErrors<'a> = Grouped<'a, String, ConsoleError>;

fn console_errors(snap: &PaneSnapshot) -> ConsoleErrors<'_> {
    Grouped::new(snap.console.iter().map(|error| {
        let key =
            if error.normalized.trim().is_empty() { normalize::normalize_message(&error.text) } else { error.normalized.clone() };
        (key, error)
    }))
}

/// The kind with and without its article: `an uncaught exception`.
fn kind_words(kind: &str) -> (&'static str, &'static str) {
    match kind {
        "exception" => ("an uncaught exception", "uncaught exception"),
        "rejection" => ("an unhandled rejection", "unhandled rejection"),
        _ => ("a console error", "console error"),
    }
}

fn region_text<'a>(snap: &'a PaneSnapshot, name: &str) -> Option<&'a str> {
    snap.regions.iter().find(|region| region.name == name)?.text.as_deref()
}

/// Dialogs by kind (lowercase) and text (whitespace collapsed).
fn dialogs(snap: &PaneSnapshot) -> Grouped<'_, (String, String), Dialog> {
    Grouped::new(snap.dialogs.iter().map(|dialog| {
        ((dialog.kind.trim().to_lowercase(), normalize::collapse_whitespace(&dialog.text)), dialog)
    }))
}

type DialogGroup<'a> = Group<'a, (String, String), Dialog>;

/// `an alert “You don't have access”`.
fn dialog_words(group: &DialogGroup) -> String {
    let (kind, _) = &group.key;
    format!("{} {}", with_article(kind), quote(&group.first.text, 80))
}

fn dialog_key(group: &DialogGroup) -> String {
    format!("dialogs:{}", group.key.0)
}

fn dialog_detail(dialog: &Dialog) -> Value {
    json!({ "kind": dialog.kind, "text": dialog.text })
}

fn with_article(noun: &str) -> String {
    let noun = one_line(noun, 20);
    match noun.chars().next() {
        None => "a dialog".to_string(),
        Some(first) if "aeiou".contains(first.to_ascii_lowercase()) => format!("an {noun}"),
        Some(_) => format!("a {noun}"),
    }
}

/// A snapshot URL's path and path template. A page without a path of its own
/// (`about:`, `data:`, a URL that didn't parse) is its own route, so a pane
/// left on a blank page shows as off-route rather than as being at `/`.
fn route(url: &str) -> (String, String) {
    let (_, path, _) = normalize::split_url(url);
    if path.is_empty() {
        let url = url.trim().to_string();
        return (url.clone(), url);
    }
    let template = normalize::path_template(&path);
    (path, template)
}

fn shown_path(path: &str) -> String {
    if path.is_empty() {
        "no page".to_string()
    } else {
        normalize::truncate_chars(path, 120)
    }
}

/// Page text for a message: one line, cut short, in curly quotes.
fn quote(text: &str, max: usize) -> String {
    format!("“{}”", one_line(text, max))
}

/// Messages are one line however much text a page puts in a name or an error.
fn one_line(text: &str, max: usize) -> String {
    normalize::truncate_chars(&normalize::collapse_whitespace(text), max)
}

/// `3.2%`, `1%`, `0.04%`.
fn percent(fraction: f64) -> String {
    let text = format!("{:.2}", fraction * 100.0);
    let text = if text.contains('.') { text.trim_end_matches('0').trim_end_matches('.') } else { text.as_str() };
    format!("{text}%")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::compare::model::{PaneInfo, RegionValue, Settle, SpecRegion, VisualSpec};
    use crate::browser::compare::spec::ignores_request;

    fn ctx(labels: &[&str]) -> StepContext {
        let panes = labels
            .iter()
            .enumerate()
            .map(|(index, label)| PaneInfo {
                index,
                label: label.to_string(),
                role: None,
                tab: index + 7,
                jar: None,
                fixture: None,
                start_url: "https://app.example.com/".into(),
            })
            .collect();
        StepContext { panes, leader: 0 }
    }

    fn duo() -> StepContext {
        ctx(&["admin", "viewer"])
    }

    fn pane(index: usize) -> PaneSnapshot {
        PaneSnapshot {
            pane: index,
            url: "https://app.example.com/devices?org".into(),
            title: "Devices".into(),
            settle: Settle { settled: true, elapsed_ms: 640, ..Settle::default() },
            ..PaneSnapshot::default()
        }
    }

    fn control(role: &str, name: &str) -> Control {
        Control { role: role.into(), name: name.into(), state: Vec::new() }
    }

    fn with_state(control: Control, state: &[&str]) -> Control {
        Control { state: state.iter().map(|flag| flag.to_string()).collect(), ..control }
    }

    fn call(method: &str, path: &str, status: u16) -> ApiCall {
        ApiCall {
            method: method.into(),
            origin: "https://app.example.com".into(),
            path: path.into(),
            template: normalize::path_template(path),
            status: Some(status),
            ..ApiCall::default()
        }
    }

    fn failed_call(method: &str, path: &str, error: &str) -> ApiCall {
        ApiCall { status: None, outcome: CallOutcome::Failed { error: error.into() }, ..call(method, path, 0) }
    }

    fn console(kind: &str, text: &str) -> ConsoleError {
        ConsoleError { kind: kind.into(), text: text.into(), normalized: normalize::normalize_message(text) }
    }

    fn dialog(kind: &str, text: &str) -> Dialog {
        Dialog { kind: kind.into(), text: text.into() }
    }

    fn region(name: &str, text: Option<&str>) -> RegionValue {
        RegionValue { name: name.into(), text: text.map(String::from) }
    }

    fn regions_spec(regions: &[(&str, RegionExpect)]) -> Spec {
        let regions = regions
            .iter()
            .map(|(name, expect)| SpecRegion { name: name.to_string(), selector: format!("[data-region='{name}']"), expect: *expect })
            .collect();
        Spec { regions, ..Spec::default() }
    }

    /// The admin (leader) and viewer panes, each changed from a plain pane on /devices.
    fn compare_two(admin: impl FnOnce(&mut PaneSnapshot), viewer: impl FnOnce(&mut PaneSnapshot), spec: &Spec) -> Vec<Finding> {
        let (mut first, mut second) = (pane(0), pane(1));
        admin(&mut first);
        viewer(&mut second);
        compare_panes(&duo(), &[first, second], spec)
    }

    /// The viewer pane now against itself in the baseline.
    fn compare_then_now(then: impl FnOnce(&mut PaneSnapshot), now: impl FnOnce(&mut PaneSnapshot), spec: &Spec) -> Vec<Finding> {
        let (mut before, mut after) = (pane(1), pane(1));
        then(&mut before);
        now(&mut after);
        compare_baseline(&duo(), &after, &before, spec)
    }

    fn keys(findings: &[Finding]) -> Vec<&str> {
        findings.iter().map(|finding| finding.key.as_str()).collect()
    }

    fn keys_and_messages(findings: &[Finding]) -> Vec<(&str, &str)> {
        findings.iter().map(|finding| (finding.key.as_str(), finding.message.as_str())).collect()
    }

    fn buttons(count: usize) -> Vec<Control> {
        (0..count)
            .map(|i| {
                let suffix: String = [b'a' + (i / 26) as u8, b'a' + (i % 26) as u8].iter().map(|&b| char::from(b)).collect();
                control("button", &format!("Action {suffix}"))
            })
            .collect()
    }

    fn diff(changed_px: u64) -> DiffReport {
        DiffReport {
            comparable: true,
            reason: None,
            changed_px,
            total_px: 1_000_000,
            fraction: changed_px as f64 / 1_000_000.0,
            boxes: vec![(10, 20, 300, 40)],
            diff_png: None,
        }
    }

    #[test]
    fn panes_that_match_have_nothing_to_report() {
        let findings = compare_two(
            |admin| {
                admin.controls = vec![control("button", "Save"), control("heading2", "Devices (12)")];
                admin.api = vec![call("GET", "/api/devices/42", 200), call("GET", "/api/me", 304)];
                admin.regions = vec![region("plan", Some("Pro"))];
            },
            |viewer| {
                viewer.url = "https://app.example.com/devices?org&page".into();
                viewer.controls = vec![control("button", " save "), control("heading2", "Devices (15)")];
                viewer.api = vec![call("get", "/api/devices/77", 201), call("GET", "/api/me", 200)];
                viewer.regions = vec![region("plan", Some("Pro"))];
            },
            &regions_spec(&[("plan", RegionExpect::Same)]),
        );
        assert!(findings.is_empty(), "{:?}", keys(&findings));
    }

    #[test]
    fn no_panes_or_empty_snapshots_have_nothing_to_report() {
        assert!(compare_panes(&ctx(&[]), &[], &Spec::default()).is_empty());
        assert!(compare_panes(&duo(), &[pane(0), pane(1)], &Spec::default()).is_empty());
        assert!(compare_baseline(&duo(), &pane(1), &pane(1), &Spec::default()).is_empty());
    }

    #[test]
    fn a_pane_gets_its_findings_in_check_order_all_against_the_panes() {
        let findings = compare_two(
            |admin| {
                admin.controls = vec![control("button", "Delete")];
                admin.api = vec![call("GET", "/api/devices", 200)];
                admin.regions = vec![region("plan", Some("Pro"))];
            },
            |viewer| {
                viewer.settle = Settle { settled: false, elapsed_ms: 10_000, ..Settle::default() };
                viewer.api = vec![call("GET", "/api/devices", 403)];
                viewer.console = vec![console("exception", "boom")];
                viewer.regions = vec![region("plan", Some("Free"))];
                viewer.dialogs = vec![dialog("alert", "No access")];
                viewer.title = "Forbidden".into();
                viewer.landing = Some(Landing { sent: 1, landed: 0, missed: vec!["no button “Delete” to click".into()] });
            },
            &regions_spec(&[("plan", RegionExpect::Same)]),
        );
        assert_eq!(
            keys(&findings),
            [
                "settle:timeout",
                "controls:lacks:button:delete",
                "api:status:get /api/devices",
                "console:boom",
                "values:plan",
                "dialogs:alert",
                "title",
                "landing:missed",
            ]
        );
        assert!(findings.iter().all(|finding| finding.against == Against::Panes && finding.panes == [1] && finding.allowed_by.is_none()));
    }

    #[test]
    fn a_lone_pane_gets_only_its_own_settle_and_landing_findings() {
        let mut lone = pane(0);
        lone.settle = Settle { settled: false, elapsed_ms: 10_000, ..Settle::default() };
        lone.landing = Some(Landing { sent: 2, landed: 1, missed: vec!["no button “Delete” to click".into()] });
        lone.controls = vec![control("button", "Save")];
        lone.api = vec![call("GET", "/api/devices", 200), failed_call("GET", "/api/me", "cors"), call("GET", "/api/admin", 403)];
        lone.regions = vec![region("org", Some("Acme"))];
        lone.dialogs = vec![dialog("alert", "Saved")];
        let findings = compare_panes(&ctx(&["admin"]), &[lone], &regions_spec(&[("org", RegionExpect::Differ)]));
        assert_eq!(keys(&findings), ["settle:timeout", "landing:missed"]);
        assert!(findings.iter().all(|finding| finding.panes == [0] && finding.against == Against::Panes));
    }

    #[test]
    fn a_lone_pane_still_reports_its_server_errors_and_console_errors() {
        let mut lone = pane(0);
        lone.api = vec![call("POST", "/api/devices", 502)];
        lone.console = vec![console("exception", "TypeError: x is undefined")];
        let findings = compare_panes(&ctx(&["admin"]), &[lone], &Spec::default());
        assert_eq!(keys(&findings), ["api:5xx:post /api/devices", "console:all:typeerror: x is undefined"]);
        assert_eq!(findings[1].message, "Pane 1 (admin) has an uncaught exception: “TypeError: x is undefined”");
        assert_eq!(findings[1].panes, [0]);
    }

    #[test]
    fn a_pane_that_could_not_be_snapshotted_gets_one_settle_error_and_nothing_else() {
        let gone = PaneSnapshot {
            pane: 1,
            url: "about:".into(),
            error: Some("the pane closed".into()),
            controls: vec![control("button", "Sign in")],
            api: vec![call("GET", "/api/devices", 500)],
            console: vec![console("console", "boom")],
            landing: Some(Landing { sent: 1, landed: 0, missed: vec!["gone".into()] }),
            ..PaneSnapshot::default()
        };
        let findings = compare_panes(&duo(), &[pane(0), gone], &Spec::default());
        assert_eq!(keys(&findings), ["settle:error"]);
        let error = &findings[0];
        assert_eq!((error.check, error.severity, error.against), (Check::Settle, Severity::Fail, Against::Panes));
        assert_eq!(error.panes, [1]);
        assert_eq!(error.message, "Pane 2 (viewer) couldn't be checked: the pane closed");
        assert_eq!(error.detail, json!({ "error": "the pane closed" }));
    }

    #[test]
    fn when_the_leader_has_an_error_the_first_pane_without_one_is_the_reference() {
        let crashed = PaneSnapshot { pane: 0, error: Some("crashed".into()), ..PaneSnapshot::default() };
        let mut editor = pane(1);
        editor.controls = vec![control("button", "Export")];
        let findings = compare_panes(&ctx(&["admin", "editor", "viewer"]), &[crashed, editor, pane(2)], &Spec::default());
        assert_eq!(keys(&findings), ["settle:error", "controls:lacks:button:export"]);
        assert_eq!(findings[0].panes, [0]);
        assert_eq!(findings[1].panes, [2]);
        assert_eq!(findings[1].message, "Pane 3 (viewer) lacks button “Export”");
    }

    #[test]
    fn panes_that_all_have_errors_get_only_their_settle_errors() {
        let broken = |pane| PaneSnapshot { pane, error: Some("timed out".into()), ..PaneSnapshot::default() };
        let findings = compare_panes(&duo(), &[broken(0), broken(1)], &Spec::default());
        assert_eq!(keys(&findings), ["settle:error", "settle:error"]);
        assert_eq!(findings.iter().map(|finding| finding.panes.clone()).collect::<Vec<_>>(), [vec![0], vec![1]]);
    }

    #[test]
    fn panes_are_compared_with_the_leader_rather_than_with_each_other() {
        let mut ctx = ctx(&["admin", "editor", "viewer"]);
        ctx.leader = 1;
        let mut admin = pane(0);
        admin.controls = vec![control("button", "Delete")];
        let findings = compare_panes(&ctx, &[admin, pane(1), pane(2)], &Spec::default());
        assert_eq!(keys(&findings), ["controls:extra:button:delete"], "the viewer matches the leader");
        assert_eq!(findings[0].panes, [0]);
        assert_eq!(findings[0].message, "Pane 1 (admin) has button “Delete” that Pane 2 (editor) lacks");
    }

    #[test]
    fn a_leader_without_a_snapshot_leaves_the_first_pane_as_the_reference() {
        let mut ctx = duo();
        ctx.leader = 5;
        let mut admin = pane(0);
        admin.controls = vec![control("link", "Billing")];
        let findings = compare_panes(&ctx, &[admin, pane(1)], &Spec::default());
        assert_eq!(keys(&findings), ["controls:lacks:link:billing"]);
        assert_eq!(findings[0].panes, [1]);
    }

    #[test]
    fn a_pane_that_never_settled_gets_a_timeout_listing_what_was_busy() {
        let findings = compare_two(
            |admin| admin.settle = Settle { settled: false, elapsed_ms: 10_000, ..Settle::default() },
            |viewer| {
                viewer.settle = Settle {
                    settled: false,
                    elapsed_ms: 10_000,
                    reasons: vec!["GET /api/stream".into(), "DOM changes".into()],
                    hidden: true,
                }
            },
            &Spec::default(),
        );
        assert_eq!(keys(&findings), ["settle:timeout", "settle:timeout"], "the leader's own timeout counts too");
        assert_eq!(findings[0].message, "Pane 1 (admin) didn't settle within 10000 ms");
        let timeout = &findings[1];
        assert_eq!((timeout.check, timeout.severity), (Check::Settle, Severity::Warn));
        assert_eq!(timeout.panes, [1]);
        assert_eq!(
            timeout.message,
            "Pane 2 (viewer) didn't settle within 10000 ms; still busy: GET /api/stream, DOM changes; its page was hidden, so its timers ran slow"
        );
        assert_eq!(timeout.detail, json!({ "elapsed_ms": 10_000, "reasons": ["GET /api/stream", "DOM changes"], "hidden": true }));
    }

    #[test]
    fn a_pane_on_another_route_gets_a_route_finding_instead_of_control_findings() {
        let findings = compare_two(
            |admin| {
                admin.controls = vec![control("button", "Delete"), control("heading1", "Devices")];
                admin.api = vec![call("GET", "/api/devices", 200)];
            },
            |viewer| {
                viewer.url = "https://app.example.com/login?next".into();
                viewer.controls = vec![control("button", "Sign in")];
            },
            &Spec::default(),
        );
        assert_eq!(keys(&findings), ["route:/login", "api:missing:get /api/devices"], "the other checks still run");
        let route = &findings[0];
        assert_eq!((route.check, route.severity), (Check::Route, Severity::Fail));
        assert_eq!(route.message, "Pane 2 (viewer) is on /login, Pane 1 (admin) on /devices");
        assert_eq!(route.detail, json!({ "path": "/login", "template": "/login", "reference_path": "/devices" }));
    }

    #[test]
    fn routes_compare_by_template_so_record_ids_do_not_count() {
        let at = |index, url: &str| PaneSnapshot { url: url.into(), ..pane(index) };
        let device = at(0, "https://app.example.com/devices/42");
        assert!(compare_panes(&duo(), &[device.clone(), at(1, "https://app.example.com/devices/77?tab")], &Spec::default()).is_empty());
        let findings = compare_panes(&duo(), &[device.clone(), at(1, "https://app.example.com/devices")], &Spec::default());
        assert_eq!(keys(&findings), ["route:/devices"]);
        assert_eq!(findings[0].detail, json!({ "path": "/devices", "template": "/devices", "reference_path": "/devices/42" }));
        let findings = compare_panes(&duo(), &[device, at(1, "about:")], &Spec::default());
        assert_eq!(keys(&findings), ["route:about:"], "a blank page isn't the site's root");
        assert_eq!(findings[0].message, "Pane 2 (viewer) is on about:, Pane 1 (admin) on /devices/42");
    }

    #[test]
    fn missing_or_extra_controls_fail_when_interactive_and_warn_otherwise() {
        let findings = compare_two(
            |admin| {
                admin.controls = vec![control("button", "Delete device"), control("heading2", "Danger zone"), control("navigation", "Main")]
            },
            |viewer| viewer.controls = vec![control("navigation", "Main"), control("link", "Request access"), control("img", "Lock")],
            &Spec::default(),
        );
        let found: Vec<(&str, Severity)> = findings.iter().map(|finding| (finding.key.as_str(), finding.severity)).collect();
        assert_eq!(
            found,
            [
                ("controls:lacks:button:delete device", Severity::Fail),
                ("controls:lacks:heading2:danger zone", Severity::Warn),
                ("controls:extra:link:request access", Severity::Fail),
                ("controls:extra:img:lock", Severity::Warn),
            ]
        );
        assert!(findings.iter().all(|finding| finding.check == Check::Controls && finding.panes == [1]));
        assert_eq!(findings[0].message, "Pane 2 (viewer) lacks button “Delete device”");
        assert_eq!(
            findings[0].detail,
            json!({ "role": "button", "name": "Delete device", "reference_count": 1, "count": 0, "state": null, "reference_state": [] })
        );
        assert_eq!(findings[2].message, "Pane 2 (viewer) has link “Request access” that Pane 1 (admin) lacks");
        assert_eq!(findings[2].detail["reference_state"], Value::Null);
    }

    #[test]
    fn every_interactive_role_fails_when_missing_and_other_roles_warn() {
        let lacking = |role: &str| {
            let mut admin = pane(0);
            admin.controls = vec![control(role, "Thing")];
            compare_panes(&duo(), &[admin, pane(1)], &Spec::default()).remove(0).severity
        };
        let interactive = [
            "button", "link", "textbox", "searchbox", "checkbox", "radio", "combobox", "listbox", "option", "menuitem",
            "menuitemcheckbox", "menuitemradio", "tab", "switch", "slider", "spinbutton",
        ];
        for role in interactive {
            assert_eq!(lacking(role), Severity::Fail, "{role}");
        }
        for role in ["heading1", "main", "navigation", "dialog", "row", "columnheader", "img", "region", "list"] {
            assert_eq!(lacking(role), Severity::Warn, "{role}");
        }
    }

    #[test]
    fn controls_are_counted_by_role_and_name_key() {
        let findings = compare_two(
            |admin| admin.controls = vec![control("button", "Remove"), control("button", "Remove"), control("row", "Sensor 12")],
            |viewer| viewer.controls = vec![control("Button", "  remove "), control("row", "Sensor 9"), control("row", "Sensor 10")],
            &Spec::default(),
        );
        assert_eq!(keys(&findings), ["controls:lacks:button:remove", "controls:extra:row:sensor #"]);
        assert_eq!(findings[0].message, "Pane 2 (viewer) has button “Remove” ×1, Pane 1 (admin) ×2");
        assert_eq!((&findings[0].detail["count"], &findings[0].detail["reference_count"]), (&json!(1), &json!(2)));
        assert_eq!(findings[1].message, "Pane 2 (viewer) has row “Sensor 9” ×2, Pane 1 (admin) ×1");
    }

    #[test]
    fn a_control_in_another_state_is_a_warning_about_its_first_occurrence() {
        let findings = compare_two(
            |admin| {
                admin.controls = vec![
                    with_state(control("checkbox", "Notify me"), &["checked"]),
                    control("checkbox", "Notify me"),
                    with_state(control("textbox", "Email"), &["required", "invalid"]),
                ]
            },
            |viewer| {
                viewer.controls = vec![
                    with_state(control("checkbox", "Notify me"), &["disabled"]),
                    with_state(control("checkbox", "Notify me"), &["checked"]),
                    with_state(control("textbox", "Email"), &["invalid", "required"]),
                ]
            },
            &Spec::default(),
        );
        assert_eq!(keys(&findings), ["controls:state:checkbox:notify me"], "the order of flags doesn't matter");
        let state = &findings[0];
        assert_eq!(state.severity, Severity::Warn);
        assert_eq!(state.message, "Pane 2 (viewer) has checkbox “Notify me” disabled; Pane 1 (admin) has it checked");
        assert_eq!(state.detail["state"], json!(["disabled"]));
        assert_eq!(state.detail["reference_state"], json!(["checked"]));
        assert_eq!((&state.detail["count"], &state.detail["reference_count"]), (&json!(2), &json!(2)));
    }

    #[test]
    fn past_forty_control_findings_the_rest_become_one_count() {
        let mut admin = pane(0);
        admin.controls = buttons(45);
        let findings = compare_panes(&duo(), &[admin.clone(), pane(1)], &Spec::default());
        assert_eq!(findings.len(), 41);
        assert!(findings[..40].iter().all(|finding| finding.key.starts_with("controls:lacks:button:action ")));
        assert_eq!(findings[39].key, "controls:lacks:button:action bn", "the first forty, in document order");
        let more = &findings[40];
        assert_eq!((more.key.as_str(), more.check, more.severity), ("controls:more", Check::Controls, Severity::Warn));
        assert_eq!(more.panes, [1]);
        assert_eq!(more.detail, json!({ "count": 5, "total": 45 }));
        assert_eq!(more.message, "Pane 2 (viewer) has 5 more control differences from Pane 1 (admin)");
        admin.controls = buttons(40);
        let findings = compare_panes(&duo(), &[admin, pane(1)], &Spec::default());
        assert_eq!(findings.len(), 40);
        assert!(findings.iter().all(|finding| finding.key != "controls:more"));
    }

    #[test]
    fn long_control_names_are_cut_in_messages_and_kept_whole_in_details() {
        let long = format!("Delete {} device", "very ".repeat(30));
        let mut admin = pane(0);
        admin.controls = vec![control("button", &long)];
        let findings = compare_panes(&duo(), &[admin, pane(1)], &Spec::default());
        let cut = normalize::truncate_chars(&normalize::collapse_whitespace(&long), 60);
        assert_eq!(cut.chars().count(), 60);
        assert!(cut.ends_with('…'));
        assert_eq!(findings[0].message, format!("Pane 2 (viewer) lacks button “{cut}”"));
        assert_eq!(findings[0].detail["name"], long.as_str());
        assert_eq!(findings[0].key, format!("controls:lacks:button:{}", normalize::name_key(&long)));
    }

    #[test]
    fn an_endpoint_only_one_side_called_is_missing_or_extra() {
        let findings = compare_two(
            |admin| admin.api = vec![call("GET", "/api/devices/42/audit", 200), call("GET", "/api/devices", 200)],
            |viewer| viewer.api = vec![call("GET", "/api/devices", 200), failed_call("POST", "/api/access-requests", "aborted")],
            &Spec::default(),
        );
        assert_eq!(keys(&findings), ["api:missing:get /api/devices/:id/audit", "api:extra:post /api/access-requests"]);
        assert!(findings.iter().all(|finding| finding.check == Check::Api && finding.severity == Severity::Warn));
        assert_eq!(findings[0].message, "Pane 2 (viewer) didn't call GET /api/devices/:id/audit; Pane 1 (admin) did");
        assert_eq!(
            findings[0].detail,
            json!({
                "method": "GET",
                "template": "/api/devices/:id/audit",
                "path": "/api/devices/42/audit",
                "status": null,
                "reference_status": 200,
                "error": null,
            })
        );
        assert_eq!(findings[1].message, "Pane 2 (viewer) called POST /api/access-requests; Pane 1 (admin) didn't");
        assert_eq!(findings[1].detail["error"], "aborted");
    }

    #[test]
    fn only_a_different_status_class_is_a_status_finding() {
        let statuses = |reference: &[u16], status: &[u16]| {
            compare_two(
                |admin| admin.api = reference.iter().map(|&code| call("GET", "/api/devices", code)).collect(),
                |viewer| viewer.api = status.iter().map(|&code| call("GET", "/api/devices", code)).collect(),
                &Spec::default(),
            )
        };
        assert!(statuses(&[200], &[201]).is_empty());
        assert!(statuses(&[200], &[304]).is_empty(), "304 counts as 2xx");
        assert!(statuses(&[404], &[403]).is_empty());
        let findings = statuses(&[200], &[403]);
        assert_eq!(keys(&findings), ["api:status:get /api/devices"]);
        assert_eq!(findings[0].severity, Severity::Fail);
        assert_eq!(findings[0].message, "Pane 2 (viewer) got 403 for GET /api/devices; Pane 1 (admin) got 200");
        assert_eq!((&findings[0].detail["status"], &findings[0].detail["reference_status"]), (&json!(403), &json!(200)));
        assert_eq!(keys(&statuses(&[302], &[200])), ["api:status:get /api/devices"]);
        let findings = statuses(&[200, 200], &[200, 404]);
        assert_eq!(keys(&findings), ["api:status:get /api/devices"]);
        assert_eq!(findings[0].detail["status"], 404, "the status that made the difference");
    }

    #[test]
    fn controls_cut_short_in_either_pane_are_not_compared_one_by_one() {
        let cut = |admin_cut: bool, viewer_cut: bool| {
            compare_two(
                |admin| {
                    admin.controls = vec![control("button", "Delete"), control("link", "Next")];
                    admin.controls_truncated = admin_cut;
                },
                |viewer| {
                    viewer.controls = vec![control("link", "Next")];
                    viewer.controls_truncated = viewer_cut;
                },
                &Spec::default(),
            )
        };
        assert_eq!(keys(&cut(false, false)), ["controls:lacks:button:delete"]);
        for (admin_cut, viewer_cut) in [(true, false), (false, true)] {
            let findings = cut(admin_cut, viewer_cut);
            assert_eq!(keys(&findings), ["controls:truncated"]);
            assert_eq!(findings[0].severity, Severity::Info);
        }
    }

    #[test]
    fn a_call_that_failed_in_a_pane_but_was_answered_in_the_reference_fails() {
        let billing = |calls: Vec<ApiCall>| {
            compare_two(|admin| admin.api = vec![call("GET", "/api/billing", 200)], |viewer| viewer.api = calls, &Spec::default())
        };
        let findings = billing(vec![failed_call("GET", "/api/billing", "cors")]);
        assert_eq!(keys(&findings), ["api:failed:get /api/billing"]);
        assert_eq!(findings[0].severity, Severity::Fail);
        assert_eq!(findings[0].message, "Pane 2 (viewer)'s GET /api/billing failed (cors); Pane 1 (admin) got 200");
        assert_eq!(
            findings[0].detail,
            json!({
                "method": "GET",
                "template": "/api/billing",
                "path": "/api/billing",
                "status": null,
                "reference_status": 200,
                "error": "cors",
            })
        );
        let retried = billing(vec![failed_call("GET", "/api/billing", "aborted"), call("GET", "/api/billing", 200)]);
        assert!(retried.is_empty(), "a retry got its answer");
        let pending = ApiCall { status: None, outcome: CallOutcome::Pending, ..call("GET", "/api/billing", 0) };
        assert!(billing(vec![pending]).is_empty(), "still waiting isn't failed");
        let reversed = compare_two(
            |admin| admin.api = vec![failed_call("GET", "/api/billing", "cors")],
            |viewer| viewer.api = vec![call("GET", "/api/billing", 200)],
            &Spec::default(),
        );
        assert_eq!(keys(&reversed), ["api:failed:get /api/billing"], "the leader's own failure counts too");
        assert_eq!(reversed[0].panes, vec![0]);
        assert_eq!(reversed[0].message, "Pane 1 (admin)'s GET /api/billing failed (cors); Pane 2 (viewer) got 200");
    }

    #[test]
    fn a_failed_call_counts_per_path_so_another_records_answer_does_not_hide_it() {
        let devices = |admin: Vec<ApiCall>, viewer: Vec<ApiCall>| compare_two(|a| a.api = admin, |v| v.api = viewer, &Spec::default());
        let findings = devices(
            vec![call("GET", "/api/devices/1", 200), call("GET", "/api/devices/2", 201)],
            vec![call("GET", "/api/devices/1", 200), failed_call("GET", "/api/devices/2", "cors")],
        );
        assert_eq!(keys(&findings), ["api:failed:get /api/devices/:id"]);
        assert_eq!(findings[0].message, "Pane 2 (viewer)'s GET /api/devices/:id failed (cors); Pane 1 (admin) got 201");
        assert_eq!(
            (&findings[0].detail["path"], &findings[0].detail["reference_status"]),
            (&json!("/api/devices/2"), &json!(201)),
            "the failed call, and what the reference got for the same one"
        );
        let retried = devices(
            vec![call("GET", "/api/devices/1", 200)],
            vec![failed_call("GET", "/api/devices/1", "aborted"), call("GET", "/api/devices/1", 200)],
        );
        assert!(retried.is_empty(), "the same path answered on a retry");
        let both = devices(
            vec![call("GET", "/api/devices/1", 200), failed_call("GET", "/api/devices/2", "aborted")],
            vec![call("GET", "/api/devices/1", 200), failed_call("GET", "/api/devices/2", "aborted")],
        );
        assert!(both.is_empty(), "a request that failed in both panes is no difference");
        let other_user = devices(vec![call("GET", "/api/devices/7", 200)], vec![failed_call("GET", "/api/devices/9", "cors")]);
        assert_eq!(keys(&other_user), ["api:failed:get /api/devices/:id"], "users' records differ; the endpoint is what matches");
        assert_eq!(other_user[0].detail["reference_status"], 200);
    }

    #[test]
    fn server_errors_are_reported_on_every_pane_that_got_one_even_when_all_did() {
        let findings = compare_two(
            |admin| admin.api = vec![call("GET", "/api/devices", 500)],
            |viewer| viewer.api = vec![call("GET", "/api/devices", 503)],
            &Spec::default(),
        );
        assert_eq!(keys(&findings), ["api:5xx:get /api/devices", "api:5xx:get /api/devices"]);
        assert!(findings.iter().all(|finding| finding.check == Check::Api && finding.severity == Severity::Fail));
        assert_eq!(findings[0].panes, [0]);
        assert_eq!(findings[0].message, "Pane 1 (admin) got server error 500 from GET /api/devices");
        assert_eq!(findings[0].detail["reference_status"], Value::Null);
        assert_eq!(findings[1].panes, [1]);
        assert_eq!(findings[1].message, "Pane 2 (viewer) got server error 503 from GET /api/devices");
        assert_eq!((&findings[1].detail["status"], &findings[1].detail["reference_status"]), (&json!(503), &json!(500)));
    }

    #[test]
    fn a_server_error_only_one_pane_got_is_a_status_difference_too() {
        let findings = compare_two(
            |admin| admin.api = vec![call("PUT", "/api/devices/9", 200)],
            |viewer| viewer.api = vec![call("PUT", "/api/devices/9", 502)],
            &Spec::default(),
        );
        assert_eq!(keys(&findings), ["api:status:put /api/devices/:id", "api:5xx:put /api/devices/:id"]);
        assert!(findings.iter().all(|finding| finding.panes == [1]));
    }

    #[test]
    fn ignored_requests_are_left_out_of_the_api_check() {
        let spec = Spec { ignore_requests: vec!["/socket.io/".into(), "/^\\/api\\/telemetry/".into()], ..Spec::default() };
        let admin = |admin: &mut PaneSnapshot| admin.api = vec![call("GET", "/socket.io/", 200), call("POST", "/api/telemetry/batch", 500)];
        let viewer = |viewer: &mut PaneSnapshot| {
            viewer.api = vec![call("POST", "/api/telemetry/batch/7", 503), call("GET", "/api/devices", 200)]
        };
        assert_eq!(
            keys(&compare_two(admin, viewer, &Spec::default())),
            [
                "api:5xx:post /api/telemetry/batch",
                "api:missing:get /socket.io",
                "api:missing:post /api/telemetry/batch",
                "api:extra:post /api/telemetry/batch/:id",
                "api:5xx:post /api/telemetry/batch/:id",
                "api:extra:get /api/devices",
            ],
            "without the spec they all count"
        );
        assert_eq!(keys(&compare_two(admin, viewer, &spec)), ["api:extra:get /api/devices"]);
    }

    #[test]
    fn compiled_ignores_decide_what_spec_ignores_request_decides() {
        let patterns = ["/socket.io/", "/^\\/api\\/telemetry/", "/(unclosed/", "", "//", "/DEVICES/", "devices", "/:id/"];
        let requests = [
            ("/socket.io/?EIO=4", "/socket.io"),
            ("/api/telemetry/batch/7", "/api/telemetry/batch/:id"),
            ("/api/devices/42", "/api/devices/:id"),
            ("/a//b", "/a/b"),
            ("", "/"),
        ];
        let one_each = patterns.iter().map(|pattern| vec![pattern.to_string()]);
        let lists = one_each.chain([patterns.iter().map(|pattern| pattern.to_string()).collect(), Vec::new()]);
        for ignore_requests in lists {
            let spec = Spec { ignore_requests, ..Spec::default() };
            let ignores = Ignores::new(&spec);
            for (path, template) in requests {
                let expected = ignores_request(&spec, path, template);
                assert_eq!(ignores.ignores(path, template), expected, "{:?} on {path}", spec.ignore_requests);
            }
        }
    }

    #[test]
    fn regex_ignores_are_compiled_once_per_comparison_not_once_per_call() {
        let spec = Spec { ignore_requests: vec!["/^\\/api\\/telemetry/".into(), "/\\/socket\\.io\\//".into()], ..Spec::default() };
        let full_log = |index| PaneSnapshot {
            api: (0..500).map(|n| call("GET", &format!("/api/devices/{n}/readings"), 200)).collect(),
            ..pane(index)
        };
        let panes: Vec<PaneSnapshot> = (0..3).map(full_log).collect();
        let ctx = ctx(&["admin", "editor", "viewer"]);
        let started = std::time::Instant::now();
        assert!(compare_panes(&ctx, &panes, &spec).is_empty());
        for snap in &panes {
            assert!(compare_baseline(&ctx, snap, snap, &spec).is_empty());
        }
        // 500 calls a pane is the engine's cap. Compiling the patterns per call takes seconds
        // at this size in a debug build, compiled once tens of milliseconds: the bound leaves
        // slow runners a wide margin.
        let elapsed = started.elapsed();
        assert!(elapsed < std::time::Duration::from_secs(2), "{elapsed:?}");
    }

    #[test]
    fn keys_are_lowercase_while_details_keep_what_the_page_sent() {
        let findings = compare_two(|admin| admin.api = vec![call("get", "/api/Reports", 200)], |_| {}, &Spec::default());
        assert_eq!(keys(&findings), ["api:missing:get /api/reports"]);
        assert_eq!(findings[0].detail["method"], "GET");
        assert_eq!(findings[0].detail["template"], "/api/Reports");
        assert_eq!(findings[0].message, "Pane 2 (viewer) didn't call GET /api/Reports; Pane 1 (admin) did");
    }

    #[test]
    fn a_console_error_only_some_panes_have_fails_those_panes() {
        let mut admin = pane(0);
        admin.console = vec![console("console", "Loaded 12 devices in 40 ms")];
        let mut editor = pane(1);
        editor.console = vec![
            console("console", "Loaded 15 devices in 38 ms"),
            console("exception", "TypeError: Cannot read properties of undefined (reading 'org')"),
        ];
        let mut viewer = pane(2);
        viewer.console = vec![console("rejection", "Forbidden: 403"), console("rejection", "Forbidden: 403")];
        let findings = compare_panes(&ctx(&["admin", "editor", "viewer"]), &[admin, editor, viewer], &Spec::default());
        assert_eq!(
            keys(&findings),
            [
                "console:loaded <n> devices in <n> ms",
                "console:typeerror: cannot read properties of undefined (reading 'org')",
                "console:forbidden: <n>"
            ]
        );
        assert!(findings.iter().all(|finding| finding.check == Check::Console && finding.severity == Severity::Fail));
        assert_eq!(findings[0].panes, [0], "the leader's own error, which the viewer hasn't got");
        assert_eq!(findings[0].message, "Pane 1 (admin) has a console error Pane 3 (viewer) doesn't: “Loaded 12 devices in 40 ms”");
        assert_eq!(findings[1].panes, [1]);
        assert_eq!(
            findings[1].message,
            "Pane 2 (editor) has an uncaught exception Pane 1 (admin) doesn't: “TypeError: Cannot read properties of undefined (reading 'org')”"
        );
        assert_eq!(
            findings[1].detail,
            json!({ "kind": "exception", "text": "TypeError: Cannot read properties of undefined (reading 'org')" })
        );
        assert_eq!(findings[2].panes, [2], "one finding for an error repeated");
        assert_eq!(findings[2].message, "Pane 3 (viewer) has an unhandled rejection Pane 1 (admin) doesn't: “Forbidden: 403”");
    }

    #[test]
    fn a_console_error_only_the_leader_has_fails_the_leader() {
        let crash = |admin: &mut PaneSnapshot| admin.console = vec![console("exception", "TypeError: admin widget crashed")];
        let findings = compare_two(crash, |_| {}, &Spec::default());
        assert_eq!(keys(&findings), ["console:typeerror: admin widget crashed"]);
        let error = &findings[0];
        assert_eq!((error.check, error.severity, error.against), (Check::Console, Severity::Fail, Against::Panes));
        assert_eq!(error.panes, [0]);
        assert_eq!(error.message, "Pane 1 (admin) has an uncaught exception Pane 2 (viewer) doesn't: “TypeError: admin widget crashed”");
        assert_eq!(error.detail, json!({ "kind": "exception", "text": "TypeError: admin widget crashed" }));

        let mut admin = pane(0);
        crash(&mut admin);
        let findings = compare_panes(&ctx(&["admin", "editor", "viewer"]), &[admin, pane(1), pane(2)], &Spec::default());
        assert_eq!(keys(&findings), ["console:typeerror: admin widget crashed"], "one finding however many panes lack it");
        assert_eq!(
            findings[0].message,
            "Pane 1 (admin) has an uncaught exception Pane 2 (editor) and Pane 3 (viewer) don't: “TypeError: admin widget crashed”"
        );
    }

    #[test]
    fn a_dialog_only_the_leader_got_is_a_warning_on_the_leader() {
        let findings = compare_two(
            |admin| admin.dialogs = vec![dialog("alert", "Something broke"), dialog("confirm", "Leave this page?")],
            |viewer| viewer.dialogs = vec![dialog("confirm", "Leave  this page?")],
            &Spec::default(),
        );
        assert_eq!(keys(&findings), ["dialogs:alert"], "a dialog both got is no difference");
        let alert = &findings[0];
        assert_eq!((alert.check, alert.severity, alert.against), (Check::Dialogs, Severity::Warn, Against::Panes));
        assert_eq!(alert.panes, [0]);
        assert_eq!(alert.message, "Pane 1 (admin) got an alert “Something broke” that Pane 2 (viewer) didn't");
        assert_eq!(alert.detail, json!({ "kind": "alert", "text": "Something broke" }));
    }

    #[test]
    fn a_message_that_starts_with_all_never_reads_as_the_every_pane_key() {
        let findings = compare_two(|_| {}, |viewer| viewer.console = vec![console("console", "All: requests blocked by policy")], &Spec::default());
        assert_eq!(keys(&findings), ["console: all: requests blocked by policy"]);
        assert_eq!(findings[0].severity, Severity::Fail);
        let everywhere = |snap: &mut PaneSnapshot| snap.console = vec![console("console", "all: requests blocked by policy")];
        let findings = compare_two(everywhere, everywhere, &Spec::default());
        assert_eq!(keys(&findings), ["console:all:all: requests blocked by policy"]);
        assert_eq!(findings[0].severity, Severity::Warn);
    }

    #[test]
    fn a_console_error_every_checked_pane_has_names_them_when_some_could_not_be_checked() {
        let closed = |index| PaneSnapshot { console: vec![console("console", "Socket closed")], ..pane(index) };
        let crashed = PaneSnapshot { pane: 2, error: Some("crashed".into()), ..PaneSnapshot::default() };
        let findings = compare_panes(&ctx(&["admin", "editor", "viewer"]), &[closed(0), closed(1), crashed], &Spec::default());
        assert_eq!(keys(&findings), ["settle:error", "console:all:socket closed"]);
        assert_eq!(findings[1].panes, [0, 1]);
        assert_eq!(findings[1].message, "Pane 1 (admin) and Pane 2 (editor) have a console error: “Socket closed”");
    }

    #[test]
    fn a_console_error_every_pane_has_is_one_warning_on_all_of_them() {
        let mut panes: Vec<PaneSnapshot> = (0..3).map(pane).collect();
        for (i, snap) in panes.iter_mut().enumerate() {
            snap.console = vec![console("console", &format!("Socket {i} closed after 3{i} s"))];
        }
        let findings = compare_panes(&ctx(&["admin", "editor", "viewer"]), &panes, &Spec::default());
        assert_eq!(keys(&findings), ["console:all:socket <n> closed after <n> s"]);
        let all = &findings[0];
        assert_eq!((all.check, all.severity, all.against), (Check::Console, Severity::Warn, Against::Panes));
        assert_eq!(all.panes, [0, 1, 2]);
        assert_eq!(all.message, "Every pane has a console error: “Socket 0 closed after 30 s”");
        assert_eq!(all.detail, json!({ "kind": "console", "text": "Socket 0 closed after 30 s" }));
    }

    #[test]
    fn console_keys_are_cut_to_eighty_characters() {
        let text = format!("Error: {}", "lorem ipsum ".repeat(20));
        let findings = compare_two(|_| {}, |viewer| viewer.console = vec![console("console", &text)], &Spec::default());
        let cut = normalize::truncate_chars(&normalize::normalize_message(&text), 80).to_lowercase();
        assert_eq!(keys(&findings), [format!("console:{cut}")]);
        assert_eq!(findings[0].key.chars().count(), "console:".len() + 80);
    }

    #[test]
    fn a_region_expected_the_same_fails_when_its_text_differs() {
        let spec = regions_spec(&[("plan", RegionExpect::Same)]);
        let plan = |admin: &str, viewer: &str| {
            compare_two(|a| a.regions = vec![region("plan", Some(admin))], |v| v.regions = vec![region("plan", Some(viewer))], &spec)
        };
        assert!(plan("Pro  plan", " Pro plan\n").is_empty(), "whitespace doesn't count");
        let findings = plan("Pro  plan", "Free plan");
        assert_eq!(keys(&findings), ["values:plan"]);
        assert_eq!((findings[0].check, findings[0].severity), (Check::Values, Severity::Fail));
        assert_eq!(findings[0].message, "Pane 2 (viewer) shows “Free plan” for plan, Pane 1 (admin) shows “Pro plan”");
        assert_eq!(findings[0].detail, json!({ "region": "plan", "text": "Free plan", "reference_text": "Pro  plan" }));
    }

    #[test]
    fn a_region_expected_to_differ_fails_when_it_matches() {
        let spec = regions_spec(&[("Org name", RegionExpect::Differ)]);
        let org = |admin: &str, viewer: &str| {
            compare_two(
                |a| a.regions = vec![region("Org name", Some(admin))],
                |v| v.regions = vec![region("Org name", Some(viewer))],
                &spec,
            )
        };
        assert!(org("Acme", "Globex").is_empty());
        let findings = org("Acme", "Acme ");
        assert_eq!(keys(&findings), ["values:org name:same"]);
        assert_eq!(findings[0].severity, Severity::Fail);
        assert_eq!(findings[0].message, "Pane 2 (viewer) shows the same Org name as Pane 1 (admin): “Acme”");
        assert_eq!(findings[0].detail["region"], "Org name");
        assert!(org("  ", "").is_empty(), "blank in both: nothing shown, so nothing leaked");
    }

    #[test]
    fn a_region_missing_where_the_reference_has_it_is_a_warning() {
        let spec = regions_spec(&[("plan", RegionExpect::Same), ("org", RegionExpect::Differ)]);
        let findings = compare_two(
            |admin| admin.regions = vec![region("plan", Some("Pro")), region("org", Some("Acme"))],
            |viewer| viewer.regions = vec![region("plan", None)],
            &spec,
        );
        assert_eq!(keys(&findings), ["values:plan:missing", "values:org:missing"], "no match and no entry both count");
        assert!(findings.iter().all(|finding| finding.severity == Severity::Warn));
        assert_eq!(findings[0].message, "Pane 2 (viewer) shows nothing for plan, Pane 1 (admin) shows “Pro”");
        assert_eq!(findings[0].detail, json!({ "region": "plan", "text": null, "reference_text": "Pro" }));
        let reversed = compare_two(
            |admin| admin.regions = vec![region("plan", None)],
            |viewer| viewer.regions = vec![region("plan", Some("Pro"))],
            &spec,
        );
        assert!(reversed.is_empty(), "nothing to compare with when the reference shows nothing");
    }

    #[test]
    fn regions_expecting_anything_are_only_recorded() {
        let spec = regions_spec(&[("clock", RegionExpect::Any)]);
        let clock = |admin: &mut PaneSnapshot| admin.regions = vec![region("clock", Some("10:15"))];
        assert!(compare_two(clock, |viewer| viewer.regions = vec![region("clock", Some("10:16"))], &spec).is_empty());
        assert!(compare_two(clock, |_| {}, &spec).is_empty());
    }

    #[test]
    fn a_dialog_only_some_panes_got_is_a_warning() {
        let findings = compare_two(
            |admin| admin.dialogs = vec![dialog("confirm", "Delete device?")],
            |viewer| {
                viewer.dialogs = vec![
                    dialog("confirm", "Delete  device?"),
                    dialog("alert", "You don't have access"),
                    dialog("alert", "You don't have access"),
                ]
            },
            &Spec::default(),
        );
        assert_eq!(keys(&findings), ["dialogs:alert"]);
        assert_eq!((findings[0].check, findings[0].severity), (Check::Dialogs, Severity::Warn));
        assert_eq!(findings[0].message, "Pane 2 (viewer) got an alert “You don't have access” that Pane 1 (admin) didn't");
        assert_eq!(findings[0].detail, json!({ "kind": "alert", "text": "You don't have access" }));
    }

    #[test]
    fn a_different_title_is_only_information() {
        let findings =
            compare_two(|admin| admin.title = "Devices · Acme".into(), |viewer| viewer.title = "Devices · Globex".into(), &Spec::default());
        assert_eq!(keys(&findings), ["title"]);
        assert_eq!((findings[0].check, findings[0].severity), (Check::Title, Severity::Info));
        assert_eq!(findings[0].message, "Pane 2 (viewer) is titled “Devices · Globex”; Pane 1 (admin) is titled “Devices · Acme”");
        assert_eq!(findings[0].detail, json!({ "title": "Devices · Globex", "reference_title": "Devices · Acme" }));
        assert!(compare_two(|_| {}, |viewer| viewer.title = " Devices ".into(), &Spec::default()).is_empty());
    }

    #[test]
    fn a_follower_that_missed_an_action_says_what_it_missed() {
        let landing = |landing: Landing| compare_two(|_| {}, |viewer| viewer.landing = Some(landing), &Spec::default());
        let findings = landing(Landing {
            sent: 3,
            landed: 1,
            missed: vec!["no button “Delete device” to click".into(), "no field “Reason”".into()],
        });
        assert_eq!(keys(&findings), ["landing:missed"]);
        assert_eq!((findings[0].check, findings[0].severity), (Check::Landing, Severity::Warn));
        assert_eq!(findings[0].message, "Pane 2 (viewer) couldn't follow: no button “Delete device” to click (and 1 more)");
        assert_eq!(
            findings[0].detail,
            json!({ "sent": 3, "landed": 1, "missed": ["no button “Delete device” to click", "no field “Reason”"] })
        );
        let findings = landing(Landing { sent: 2, landed: 1, missed: Vec::new() });
        assert_eq!(findings[0].message, "Pane 2 (viewer) couldn't follow: 1 of 2 actions landed");
        assert!(landing(Landing { sent: 3, landed: 3, missed: Vec::new() }).is_empty());
    }

    #[test]
    fn baseline_findings_are_prefixed_and_worded_against_the_baseline() {
        let findings = compare_then_now(
            |then| {
                then.controls = vec![
                    control("button", "Export"),
                    control("heading2", "Reports"),
                    control("button", "Remove"),
                    control("button", "Remove"),
                    control("checkbox", "Weekly"),
                ];
                then.api = vec![call("GET", "/api/reports", 200)];
                then.title = "Reports".into();
            },
            |now| {
                now.controls = vec![
                    control("heading2", "Reports"),
                    control("button", "Remove"),
                    with_state(control("checkbox", "Weekly"), &["checked"]),
                    control("button", "Import"),
                ];
                now.api = vec![call("GET", "/api/reports", 403)];
                now.title = "Reports (beta)".into();
            },
            &Spec::default(),
        );
        assert_eq!(
            keys_and_messages(&findings),
            [
                ("baseline:controls:lacks:button:export", "Pane 2 (viewer) no longer has button “Export”"),
                ("baseline:controls:lacks:button:remove", "Pane 2 (viewer) has button “Remove” ×1; the baseline had ×2"),
                (
                    "baseline:controls:state:checkbox:weekly",
                    "Pane 2 (viewer) has checkbox “Weekly” checked; the baseline had it with no state flags"
                ),
                ("baseline:controls:extra:button:import", "Pane 2 (viewer) has button “Import” it didn't have"),
                ("baseline:api:status:get /api/reports", "Pane 2 (viewer) got 403 for GET /api/reports; the baseline got 200"),
                ("baseline:title", "Pane 2 (viewer) is titled “Reports (beta)”; it was “Reports” in the baseline"),
            ]
        );
        assert!(findings.iter().all(|finding| finding.against == Against::Baseline && finding.panes == [1]));
    }

    #[test]
    fn baseline_wording_covers_calls_values_and_dialogs() {
        let findings = compare_then_now(
            |then| {
                then.api = vec![call("GET", "/api/devices", 200), call("GET", "/api/billing", 200)];
                then.regions = vec![region("plan", Some("Pro"))];
            },
            |now| {
                now.api = vec![failed_call("GET", "/api/billing", "cors"), call("POST", "/api/exports", 202)];
                now.regions = vec![region("plan", Some("Free"))];
                now.dialogs = vec![dialog("confirm", "Leave this page?")];
            },
            &regions_spec(&[("plan", RegionExpect::Same)]),
        );
        assert_eq!(
            keys_and_messages(&findings),
            [
                ("baseline:api:missing:get /api/devices", "Pane 2 (viewer) no longer calls GET /api/devices"),
                ("baseline:api:failed:get /api/billing", "Pane 2 (viewer)'s GET /api/billing failed (cors); the baseline got 200"),
                ("baseline:api:extra:post /api/exports", "Pane 2 (viewer) now calls POST /api/exports; the baseline didn't"),
                ("baseline:values:plan", "Pane 2 (viewer) shows “Free” for plan; the baseline showed “Pro”"),
                ("baseline:dialogs:confirm", "Pane 2 (viewer) got a confirm “Leave this page?” it didn't get in the baseline"),
            ]
        );
    }

    #[test]
    fn a_route_change_since_the_baseline_skips_the_controls_check() {
        let findings = compare_then_now(
            |then| then.controls = vec![control("button", "Delete")],
            |now| {
                now.url = "https://app.example.com/login".into();
                now.controls = vec![control("button", "Sign in")];
            },
            &Spec::default(),
        );
        assert_eq!(
            keys_and_messages(&findings),
            [("baseline:route:/login", "Pane 2 (viewer) is on /login; in the baseline it was on /devices")]
        );
    }

    #[test]
    fn only_new_console_errors_count_against_the_baseline() {
        let findings = compare_then_now(
            |then| then.console = vec![console("console", "Deprecated API used 3 times")],
            |now| {
                now.console =
                    vec![console("console", "Deprecated API used 4 times"), console("exception", "ReferenceError: chart is not defined")]
            },
            &Spec::default(),
        );
        assert_eq!(
            keys_and_messages(&findings),
            [(
                "baseline:console:referenceerror: chart is not defined",
                "Pane 2 (viewer) has a new uncaught exception: “ReferenceError: chart is not defined”"
            )]
        );
        assert_eq!(findings[0].severity, Severity::Fail);
    }

    #[test]
    fn regions_expected_to_differ_only_count_against_the_baseline_when_missing() {
        let spec = regions_spec(&[("org", RegionExpect::Differ)]);
        let acme = |then: &mut PaneSnapshot| then.regions = vec![region("org", Some("Acme"))];
        assert!(compare_then_now(acme, acme, &spec).is_empty(), "the same user still sees their own org");
        let findings = compare_then_now(acme, |now| now.regions = vec![region("org", None)], &spec);
        assert_eq!(
            keys_and_messages(&findings),
            [("baseline:values:org:missing", "Pane 2 (viewer) shows nothing for org; the baseline showed “Acme”")]
        );
        assert_eq!(findings[0].severity, Severity::Warn);
    }

    #[test]
    fn timeouts_missed_actions_and_server_errors_count_against_the_baseline_only_when_new() {
        let troubled = |snap: &mut PaneSnapshot| {
            snap.settle = Settle { settled: false, elapsed_ms: 10_000, ..Settle::default() };
            snap.landing = Some(Landing { sent: 1, landed: 0, missed: vec!["no button “Export” to click".into()] });
            snap.api = vec![call("GET", "/api/devices", 500)];
        };
        let findings = compare_then_now(|then| then.api = vec![call("GET", "/api/devices", 200)], troubled, &Spec::default());
        assert_eq!(
            keys_and_messages(&findings),
            [
                ("baseline:settle:timeout", "Pane 2 (viewer) didn't settle within 10000 ms (it did in the baseline)"),
                ("baseline:api:status:get /api/devices", "Pane 2 (viewer) got 500 for GET /api/devices; the baseline got 200"),
                ("baseline:api:5xx:get /api/devices", "Pane 2 (viewer) got server error 500 from GET /api/devices; the baseline didn't"),
                ("baseline:landing:missed", "Pane 2 (viewer) couldn't follow, though it could in the baseline: no button “Export” to click"),
            ]
        );
        assert!(compare_then_now(troubled, troubled, &Spec::default()).is_empty());
    }

    #[test]
    fn a_pane_that_errored_now_gets_only_a_baseline_settle_error() {
        let mut then = pane(1);
        then.controls = vec![control("button", "Export")];
        let now = PaneSnapshot { pane: 1, error: Some("crashed".into()), ..PaneSnapshot::default() };
        let findings = compare_baseline(&duo(), &now, &then, &Spec::default());
        assert_eq!(
            keys_and_messages(&findings),
            [("baseline:settle:error", "Pane 2 (viewer) couldn't be checked against the baseline: crashed")]
        );
        assert_eq!((findings[0].check, findings[0].severity, findings[0].against), (Check::Settle, Severity::Fail, Against::Baseline));
    }

    #[test]
    fn a_baseline_pane_that_had_an_error_leaves_nothing_to_compare() {
        let then = PaneSnapshot { pane: 1, error: Some("timed out".into()), ..PaneSnapshot::default() };
        let mut now = pane(1);
        now.controls = vec![control("button", "Export")];
        now.settle.settled = false;
        assert!(compare_baseline(&duo(), &now, &then, &Spec::default()).is_empty());
    }

    #[test]
    fn a_visual_difference_over_the_tolerance_fails() {
        let finding = visual_finding(&duo(), 1, Some(0), &diff(32_000), Some("shots/step-003-p2-diff.png"), &Spec::default())
            .expect("3.2% is over 1%");
        assert_eq!(
            (finding.key.as_str(), finding.check, finding.severity, finding.against),
            ("visual", Check::Visual, Severity::Fail, Against::Panes)
        );
        assert_eq!(finding.panes, [1]);
        assert_eq!(
            finding.message,
            "Pane 2 (viewer) looks different from Pane 1 (admin): 32000 of 1000000 pixels changed (3.2%, tolerance 1%)"
        );
        assert_eq!(
            finding.detail,
            json!({
                "fraction": 0.032,
                "changed_px": 32_000,
                "total_px": 1_000_000,
                "boxes": [[10, 20, 300, 40]],
                "diff": "shots/step-003-p2-diff.png",
            })
        );
        assert_eq!(finding.allowed_by, None);
    }

    #[test]
    fn a_visual_difference_at_or_under_the_tolerance_is_no_finding() {
        assert!(visual_finding(&duo(), 1, Some(0), &diff(10_000), None, &Spec::default()).is_none(), "exactly 1% isn't over it");
        assert!(visual_finding(&duo(), 1, Some(0), &diff(0), None, &Spec::default()).is_none());
        let lenient = Spec { visual: VisualSpec { tolerance: 0.05, ..VisualSpec::default() }, ..Spec::default() };
        assert!(visual_finding(&duo(), 1, None, &diff(32_000), None, &lenient).is_none());
        let strict = Spec { visual: VisualSpec { tolerance: 0.0, ..VisualSpec::default() }, ..Spec::default() };
        assert!(visual_finding(&duo(), 1, None, &diff(1), None, &strict).is_some());
        let broken = DiffReport { fraction: f64::NAN, ..diff(0) };
        assert!(visual_finding(&duo(), 1, None, &broken, None, &strict).is_none(), "a NaN fraction is never over");
    }

    #[test]
    fn a_visual_difference_from_the_baseline_is_prefixed() {
        let finding = visual_finding(&duo(), 1, None, &diff(32_000), None, &Spec::default()).expect("over the tolerance");
        assert_eq!((finding.key.as_str(), finding.against), ("baseline:visual", Against::Baseline));
        assert_eq!(
            finding.message,
            "Pane 2 (viewer) looks different from the baseline: 32000 of 1000000 pixels changed (3.2%, tolerance 1%)"
        );
        assert_eq!(finding.detail["diff"], Value::Null);
    }

    #[test]
    fn screenshots_that_could_not_be_compared_are_information_with_the_reason() {
        let report =
            DiffReport { comparable: false, reason: Some("sizes differ: 1000x1400 and 1000x1200".into()), ..DiffReport::default() };
        let finding = visual_finding(&duo(), 1, Some(0), &report, None, &Spec::default()).expect("a finding");
        assert_eq!((finding.key.as_str(), finding.check, finding.severity), ("visual:not_comparable", Check::Visual, Severity::Info));
        assert_eq!(
            finding.message,
            "Pane 2 (viewer)'s screenshot couldn't be compared with Pane 1 (admin)'s: sizes differ: 1000x1400 and 1000x1200"
        );
        assert_eq!(finding.detail["reason"], "sizes differ: 1000x1400 and 1000x1200");
        assert_eq!(finding.detail["changed_px"], 0);
        let baseline = visual_finding(&duo(), 1, None, &DiffReport::default(), None, &Spec::default()).expect("a finding");
        assert_eq!((baseline.key.as_str(), baseline.against), ("baseline:visual:not_comparable", Against::Baseline));
        assert_eq!(baseline.message, "Pane 2 (viewer)'s screenshot couldn't be compared with the baseline's: their sizes differ");
    }

    #[test]
    fn percentages_keep_at_most_two_decimals() {
        assert_eq!(percent(0.032), "3.2%");
        assert_eq!(percent(0.01), "1%");
        assert_eq!(percent(0.0004), "0.04%");
        assert_eq!(percent(1.0), "100%");
        assert_eq!(percent(0.0), "0%");
    }
}
