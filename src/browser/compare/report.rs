//! A run's report: `summary.json`, a static `report.html` (it renders with
//! scripts off, as CI artifact viewers show it), and `junit.xml`.
//!
//! Everything shown comes from web pages (titles, control names, console
//! text, URLs), so every string is escaped for where it lands: HTML text and
//! attributes, JSON inside a `<script type="application/json">` data island
//! (`<`, `>`, `&` and U+2028/2029 escaped), and XML 1.0 (forbidden control
//! characters dropped).

use super::model::{RunManifest, RunSummary, StepRecord};

/// The run's summary from its manifest and steps: one StepSummary per step
/// (label: the step's action labels joined with " → ", `start` for step 0,
/// `checkpoint` / the checkpoint's label), counts per verdict, and each
/// pane's thumbnail name (store::shot_names) when it has a screenshot.
pub fn summarize(manifest: &RunManifest, steps: &[StepRecord]) -> RunSummary {
    let _ = steps;
    RunSummary { manifest: manifest.clone(), steps: Vec::new(), counts: Default::default() }
}

/// The report page, self-contained apart from the screenshots it links
/// (relative `shots/…` paths), with a CSP meta tag (`default-src 'none';
/// img-src 'self'; style-src 'unsafe-inline'`).
///
/// Layout: a header (run name, when, profile, state, baseline, and counts
/// per verdict as coloured chips), the panes (label, role, jar), then one
/// row per step: seq, label, verdict chip, and per pane a thumbnail linking
/// to the full screenshot (and to the diff when there is one), the pane's
/// path, and counts of its console errors and failed calls; under the row,
/// the step's findings (message, check, severity, `expected: <allowance>`
/// when allowed), unexpected first. Steps with an unexpected verdict start
/// open (`<details open>`), others closed. Light and dark colour schemes
/// via prefers-color-scheme.
pub fn render_html(summary: &RunSummary, steps: &[StepRecord]) -> String {
    let _ = (summary, steps);
    String::new()
}

/// JUnit XML: one `<testsuite name="<run name>">` with one `<testcase>` per
/// step (`name="Step 3: click button “Save”"`, `classname="tinker.compare"`,
/// time in seconds from the step's start to its snapshot). An Unexpected step
/// gets a `<failure message="…">` listing its unexpected findings; an Error
/// step an `<error>`; Expected steps pass with their allowed findings in
/// `<system-out>`.
pub fn render_junit(summary: &RunSummary, steps: &[StepRecord]) -> String {
    let _ = (summary, steps);
    String::new()
}

/// `s` escaped for HTML text and attribute values (`& < > " '`).
pub fn html_escape(s: &str) -> String {
    s.to_string()
}

/// `s` escaped for XML 1.0 text and attributes, with characters XML forbids
/// (controls other than tab, newline, carriage return) dropped.
pub fn xml_escape(s: &str) -> String {
    s.to_string()
}

/// JSON safe to put inside `<script type="application/json">`: `<`, `>` and
/// `&` as \u003c \u003e \u0026, and U+2028/U+2029 escaped.
pub fn json_for_script(value: &serde_json::Value) -> String {
    value.to_string()
}
