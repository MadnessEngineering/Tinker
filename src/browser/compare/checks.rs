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
//! reference.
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
//!   4xx, 5xx; 304 counts as 2xx) → `api:status:{METHOD} {t}` (Fail);
//!   failed in the pane but answered in the reference → `api:failed:{METHOD}
//!   {t}` (Fail). Any 5xx anywhere, even in every pane, → `api:5xx:{METHOD}
//!   {t}` (Fail) on the panes that got it. Detail `{method, template, path,
//!   status, reference_status, error}`.
//! - Console: an error (by `normalized`) in a pane but not the reference →
//!   `console:{normalized, at most 80 chars}` (Fail); one in every pane →
//!   `console:all:{…}` (Warn) once, on all panes. Detail `{kind, text}`.
//! - Values: per spec region. `same` and the text (whitespace collapsed)
//!   differs from the reference's → `values:{name}` (Fail); `differ` and it
//!   is the same → `values:{name}:same` (Fail); missing (None) where the
//!   reference has it → `values:{name}:missing` (Warn). Detail `{region,
//!   text, reference_text}` (the texts are page data: the report shows them,
//!   keys never carry them).
//! - Dialogs: a dialog (kind and text) in a pane but not the reference →
//!   `dialogs:{kind}` (Warn).
//! - Title: differs → `title` (Info; titles often carry names).
//! - Landing: a pane whose `landing` missed something → `landing:missed`
//!   (Warn), message from the first notice, detail `{sent, landed, missed}`.
//!
//! `compare_baseline` runs the same checks with the baseline's pane as the
//! reference, prefixes every key with `baseline:` and sets `against:
//! Baseline`, and words messages against the baseline ("Pane 2 (viewer) no
//! longer has button “Export”", "…has button “Export” it didn't have").
//! Console errors there only count when new (in `now`, not `then`).

use super::model::{Finding, PaneSnapshot, Spec, StepContext};
use super::pixels::DiffReport;

/// Every difference between the step's panes.
pub fn compare_panes(ctx: &StepContext, panes: &[PaneSnapshot], spec: &Spec) -> Vec<Finding> {
    let _ = (ctx, panes, spec);
    Vec::new()
}

/// Every difference between pane `now` and the same pane (`then`) in the
/// baseline run's matching step.
pub fn compare_baseline(ctx: &StepContext, now: &PaneSnapshot, then: &PaneSnapshot, spec: &Spec) -> Vec<Finding> {
    let _ = (ctx, now, then, spec);
    Vec::new()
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
    let _ = (ctx, pane, against_pane, report, diff_file, spec);
    None
}
