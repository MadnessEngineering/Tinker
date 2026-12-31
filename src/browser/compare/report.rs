//! A run's report: `summary.json`, a static `report.html` (it renders with
//! scripts off, as CI artifact viewers show it), and `junit.xml`.
//!
//! Everything shown comes from web pages (titles, control names, console
//! text, URLs), so every string is escaped for where it lands: HTML text and
//! attributes, JSON inside a `<script type="application/json">` data island
//! (`<`, `>`, `&`, U+2028/2029 and what HTML forbids escaped), and XML 1.0
//! (forbidden control characters dropped).

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use super::model::{
    Action, ActionKind, Against, ApiCall, CallOutcome, Check, Finding, PaneSnapshot, RunManifest, RunMode, RunState,
    RunSummary, Severity, Spec, StepContext, StepRecord, StepSummary, Verdict, VerdictCounts,
};
use super::normalize::{collapse_whitespace, split_url, truncate_chars};
use super::spec::ignores_request;
use super::store::{shot_names, valid_run_id};

/// The run's summary from its manifest and steps: one StepSummary per step
/// (label: the step's action labels joined with " → ", `start` for step 0,
/// `checkpoint` / the checkpoint's label), counts per verdict, and each
/// pane's thumbnail name (store::shot_names) when it has a screenshot.
pub fn summarize(manifest: &RunManifest, steps: &[StepRecord]) -> RunSummary {
    let mut counts = VerdictCounts::default();
    let steps = steps
        .iter()
        .map(|step| {
            counts.add(step.verdict);
            StepSummary {
                seq: step.seq,
                label: step_label(step),
                verdict: step.verdict,
                findings: step.findings.len(),
                unexpected: step.findings.iter().filter(|finding| is_unexpected(finding)).count(),
                thumbnails: step
                    .panes
                    .iter()
                    .map(|pane| pane.screenshot.as_ref().map(|_| shot_names(step.seq, pane.pane).1))
                    .collect(),
            }
        })
        .collect();
    RunSummary { manifest: manifest.clone(), steps, counts }
}

fn step_label(step: &StepRecord) -> String {
    if step.seq == 0 {
        return "start".to_string();
    }
    step.actions.iter().map(action_label).collect::<Vec<_>>().join(" → ")
}

/// An action's label, or its kind when it has none: a checkpoint nobody named
/// reads `checkpoint`.
fn action_label(action: &Action) -> &str {
    if action.label.trim().is_empty() {
        kind_name(action.kind)
    } else {
        &action.label
    }
}

/// A warn or fail finding the spec doesn't allow: what makes a step
/// Unexpected (spec::verdict).
fn is_unexpected(finding: &Finding) -> bool {
    finding.allowed_by.is_none() && matches!(finding.severity, Severity::Warn | Severity::Fail)
}

fn kind_name(kind: ActionKind) -> &'static str {
    match kind {
        ActionKind::Click => "click",
        ActionKind::Drag => "drag",
        ActionKind::Value => "value",
        ActionKind::Key => "key",
        ActionKind::Wheel => "wheel",
        ActionKind::Scroll => "scroll",
        ActionKind::Navigate => "navigate",
        ActionKind::Back => "back",
        ActionKind::Forward => "forward",
        ActionKind::Reload => "reload",
        ActionKind::Checkpoint => "checkpoint",
    }
}

fn verdict_name(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Same => "same",
        Verdict::Expected => "expected",
        Verdict::Unexpected => "unexpected",
        Verdict::Error => "error",
    }
}

fn severity_name(severity: Severity) -> &'static str {
    match severity {
        Severity::Info => "info",
        Severity::Warn => "warn",
        Severity::Fail => "fail",
    }
}

fn check_name(check: Check) -> &'static str {
    match check {
        Check::Route => "route",
        Check::Controls => "controls",
        Check::Api => "api",
        Check::Console => "console",
        Check::Values => "values",
        Check::Dialogs => "dialogs",
        Check::Settle => "settle",
        Check::Visual => "visual",
        Check::Landing => "landing",
        Check::Title => "title",
    }
}

fn run_title(manifest: &RunManifest) -> String {
    let name = manifest.name.trim();
    if !name.is_empty() {
        name.to_string()
    } else if !manifest.id.is_empty() {
        manifest.id.clone()
    } else {
        "compare run".to_string()
    }
}

const CSP: &str = "default-src 'none'; img-src 'self'; style-src 'unsafe-inline'";

/// Thumbnails' width in the report, CSS px (matches `.pane` in STYLE).
const THUMB_WIDTH: u64 = 160;

const STYLE: &str = r#"
:root{color-scheme:light dark;--bg:#fff;--fg:#1f2328;--muted:#59636e;--line:#d1d9e0;--card:#f6f8fa;
--same:#1a7f37;--expected:#0969da;--unexpected:#cf222e;--error:#9a6700}
@media (prefers-color-scheme: dark){:root{--bg:#0d1117;--fg:#e6edf3;--muted:#9198a1;--line:#3d444d;--card:#151b23;
--same:#3fb950;--expected:#4493f8;--unexpected:#f85149;--error:#d29922}}
*{box-sizing:border-box}
body{margin:0;padding:16px 20px 32px;background:var(--bg);color:var(--fg);font:14px/1.45 system-ui,-apple-system,"Segoe UI",Roboto,sans-serif}
h1{font-size:20px;margin:0 0 4px}
code{font:12px/1.4 ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;overflow-wrap:anywhere}
a{color:var(--expected)}
.meta{color:var(--muted);margin:0 0 8px}
.counts{margin:0}
.bad{color:var(--unexpected)}
.chip{display:inline-block;padding:0 8px;border:1px solid currentColor;border-radius:999px;font-size:12px;font-weight:600;white-space:nowrap}
.chip.same{color:var(--same)}.chip.expected{color:var(--expected)}.chip.unexpected{color:var(--unexpected)}.chip.error{color:var(--error)}
.chip.zero{opacity:.45}
table.panes{border-collapse:collapse;margin:12px 0;font-size:13px}
table.panes th,table.panes td{padding:2px 14px 2px 0;border-bottom:1px solid var(--line);text-align:left;vertical-align:top}
details.step{margin:8px 0;border:1px solid var(--line);border-left:4px solid var(--same);border-radius:6px;background:var(--card)}
details.step.expected{border-left-color:var(--expected)}
details.step.unexpected{border-left-color:var(--unexpected)}
details.step.error{border-left-color:var(--error)}
summary{display:flex;flex-wrap:wrap;align-items:baseline;gap:4px 10px;padding:8px 10px;cursor:pointer;list-style:none}
summary::-webkit-details-marker{display:none}
summary::before{content:"\25B8";color:var(--muted)}
details[open]>summary::before{content:"\25BE"}
.seq{font-weight:700;min-width:2ch}
.label{font-weight:600}
.nf,.n,.tag{color:var(--muted);font-size:12px}
.n.zero{opacity:.55}
.shots{display:flex;flex-wrap:wrap;gap:12px;flex-basis:100%}
.pane{display:flex;flex-direction:column;gap:1px;width:160px;font-size:12px}
.pane img{display:block;width:100%;height:auto;max-height:180px;object-fit:cover;object-position:top;border:1px solid var(--line);border-radius:4px;background:#fff}
ol.findings{margin:0;padding:2px 12px 10px 34px}
ol.findings li{margin:3px 0}
.sev{font-size:11px;font-weight:700;text-transform:uppercase}
.sev.fail{color:var(--unexpected)}.sev.warn{color:var(--error)}.sev.info{color:var(--muted)}
li.allowed .msg,li.info .msg{color:var(--muted)}
.fm,.key{color:var(--muted);font-size:12px}
.key{font-size:11px}
.ok{color:var(--expected)}
.none{color:var(--muted);margin:0;padding:2px 12px 10px}
"#;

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
    let title = esc(&run_title(&summary.manifest));
    let mut out = String::with_capacity(8192 + steps.len() * 2048);
    let _ = write!(
        out,
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta http-equiv=\"Content-Security-Policy\" content=\"{CSP}\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta name=\"referrer\" content=\"no-referrer\">\n\
         <title>{title} · Tinker compare</title>\n<style>{STYLE}</style>\n</head>\n<body>\n"
    );
    render_header(&mut out, summary, &title);
    render_panes(&mut out, &summary.manifest);
    render_steps(&mut out, summary, steps);
    let data = serde_json::to_value(summary).unwrap_or_default();
    let _ = write!(
        out,
        "<script type=\"application/json\" id=\"tinker-summary\">{}</script>\n</body>\n</html>\n",
        json_for_script(&data)
    );
    out
}

fn render_header(out: &mut String, summary: &RunSummary, title: &str) {
    let manifest = &summary.manifest;
    let mut meta = vec![
        when(manifest),
        format!("profile <b>{}</b>", esc(&manifest.profile)),
        match manifest.mode {
            RunMode::Live => "live".to_string(),
            RunMode::Replay => "replay".to_string(),
        },
        match &manifest.state {
            RunState::Running => "running".to_string(),
            RunState::Finished => "finished".to_string(),
            RunState::Aborted { reason } => format!("<span class=\"bad\">aborted: {}</span>", esc(reason)),
        },
    ];
    if let Some(baseline) = &manifest.baseline {
        // Runs sit side by side, so a baseline's report is a sibling folder
        // away; anything that isn't a run id stays plain text.
        meta.push(if valid_run_id(baseline) {
            format!("baseline <a href=\"../{0}/report.html\"><code>{0}</code></a>", esc(baseline))
        } else {
            format!("baseline <code>{}</code>", esc(baseline))
        });
    }
    if manifest.id != manifest.name {
        meta.push(format!("run <code>{}</code>", esc(&manifest.id)));
    }
    meta.push(format!("Tinker {}", esc(&manifest.tinker_version)));
    let counts = &summary.counts;
    let chips: Vec<String> = [
        (Verdict::Same, counts.same),
        (Verdict::Expected, counts.expected),
        (Verdict::Unexpected, counts.unexpected),
        (Verdict::Error, counts.error),
    ]
    .into_iter()
    .map(|(verdict, count)| {
        let name = verdict_name(verdict);
        let zero = if count == 0 { " zero" } else { "" };
        format!("<span class=\"chip {name}{zero}\">{count} {name}</span>")
    })
    .collect();
    let _ = write!(
        out,
        "<header>\n<h1>{title}</h1>\n<p class=\"meta\">{}</p>\n<p class=\"counts\">{}</p>\n</header>\n",
        meta.join(" · "),
        chips.join(" ")
    );
}

/// When the run started, and how long it took once it finished.
fn when(manifest: &RunManifest) -> String {
    let Ok(started) = chrono::DateTime::parse_from_rfc3339(&manifest.started) else {
        return esc(&manifest.started);
    };
    let shown = started.format("%Y-%m-%d %H:%M:%S").to_string();
    let took = manifest
        .finished
        .as_deref()
        .and_then(|finished| chrono::DateTime::parse_from_rfc3339(finished).ok())
        .map(|finished| finished.signed_duration_since(started).num_seconds());
    match took {
        Some(seconds) if seconds >= 0 => format!("{shown} · took {}", duration(seconds)),
        _ => shown,
    }
}

fn duration(seconds: i64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m {:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h {:02}m", seconds / 3600, seconds % 3600 / 60)
    }
}

fn render_panes(out: &mut String, manifest: &RunManifest) {
    if manifest.panes.is_empty() {
        return;
    }
    out.push_str(
        "<table class=\"panes\">\n<thead><tr><th>Pane</th><th>Label</th><th>Role</th><th>Jar</th><th>Started at</th></tr></thead>\n<tbody>\n",
    );
    for pane in &manifest.panes {
        let _ = writeln!(
            out,
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td><code>{}</code></td></tr>",
            pane.index.saturating_add(1),
            esc(&pane.label),
            esc(pane.role.as_deref().unwrap_or("—")),
            esc(pane.jar.as_deref().unwrap_or("—")),
            esc(&pane.start_url),
        );
    }
    out.push_str("</tbody>\n</table>\n");
}

/// spec::ignores_request's answers for one render, by path and template: it
/// compiles the spec's regexes on every call, and each rewrite of the report
/// goes over every step's calls again.
struct IgnoredCalls<'a> {
    spec: Option<&'a Spec>,
    known: HashMap<(&'a str, &'a str), bool>,
}

impl<'a> IgnoredCalls<'a> {
    fn ignores(&mut self, call: &'a ApiCall) -> bool {
        let Some(spec) = self.spec else {
            return false;
        };
        *self
            .known
            .entry((call.path.as_str(), call.template.as_str()))
            .or_insert_with(|| ignores_request(spec, &call.path, &call.template))
    }
}

fn render_steps(out: &mut String, summary: &RunSummary, steps: &[StepRecord]) {
    let digests: HashMap<u32, &StepSummary> = summary.steps.iter().map(|digest| (digest.seq, digest)).collect();
    let ctx = StepContext { panes: summary.manifest.panes.clone(), leader: 0 };
    let mut ignored = IgnoredCalls { spec: summary.manifest.spec.as_ref(), known: HashMap::new() };
    let mut anchored = HashSet::new();
    out.push_str("<main>\n");
    if steps.is_empty() {
        out.push_str("<p class=\"none\">No steps yet.</p>\n");
    }
    for step in steps {
        let digest = digests.get(&step.seq).copied();
        let label = digest.map_or_else(|| step_label(step), |digest| digest.label.clone());
        let verdict = verdict_name(step.verdict);
        // A repeated seq (a hand-edited file) mustn't repeat an id.
        let anchor = if anchored.insert(step.seq) { format!(" id=\"step-{}\"", step.seq) } else { String::new() };
        let open = if step.verdict == Verdict::Unexpected { " open" } else { "" };
        let unexpected = step.findings.iter().filter(|finding| is_unexpected(finding)).count();
        let _ = write!(
            out,
            "<details class=\"step {verdict}\"{anchor}{open}>\n<summary><span class=\"seq\">{}</span> \
             <span class=\"label\">{}</span> <span class=\"chip {verdict}\">{verdict}</span> <span class=\"nf\">{}</span>",
            step.seq,
            esc(&label),
            finding_counts(step.findings.len(), unexpected)
        );
        if step.merged {
            out.push_str(" <span class=\"tag\" title=\"More actions arrived while the panes were settling\">merged</span>");
        }
        out.push_str("<span class=\"shots\">");
        for (position, pane) in step.panes.iter().enumerate() {
            let thumbnail = match digest {
                Some(digest) => digest.thumbnails.get(position).cloned().flatten(),
                None => pane.screenshot.as_ref().map(|_| shot_names(step.seq, pane.pane).1),
            };
            render_pane(out, step, pane, thumbnail.as_deref(), &ctx, &mut ignored);
        }
        out.push_str("</span></summary>\n");
        render_findings(out, step, &ctx);
        out.push_str("</details>\n");
    }
    out.push_str("</main>\n");
}

fn finding_counts(findings: usize, unexpected: usize) -> String {
    match (findings, unexpected) {
        (0, _) => "no differences".to_string(),
        (findings, 0) => plural(findings, "finding", "findings"),
        (findings, unexpected) => format!("{}, {unexpected} unexpected", plural(findings, "finding", "findings")),
    }
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

fn render_pane<'a>(
    out: &mut String,
    step: &StepRecord,
    pane: &'a PaneSnapshot,
    thumbnail: Option<&str>,
    ctx: &StepContext,
    ignored: &mut IgnoredCalls<'a>,
) {
    let name = ctx.pane_name(pane.pane);
    let full = pane.screenshot.as_deref().filter(|path| safe_relative(path));
    let image = thumbnail.filter(|path| safe_relative(path)).map(|thumbnail| {
        format!(
            "<img src=\"{}\" alt=\"{}\"{} loading=\"lazy\">",
            esc(thumbnail),
            esc(&format!("Step {}, {name}", step.seq)),
            thumbnail_size(pane)
        )
    });
    out.push_str("<span class=\"pane\">");
    match (full, image) {
        (Some(full), Some(image)) => {
            let _ = write!(out, "<a href=\"{}\" title=\"{}\">{image}</a>", esc(full), esc(&pane.title));
        }
        (Some(full), None) => {
            let _ = write!(out, "<a href=\"{}\" title=\"{}\">screenshot</a>", esc(full), esc(&pane.title));
        }
        (None, Some(image)) => out.push_str(&image),
        (None, None) => out.push_str("<span class=\"n\">no screenshot</span>"),
    }
    let console = pane.console.len();
    let failed = pane.api.iter().filter(|&call| call_failed(call) && !ignored.ignores(call)).count();
    let zero = |count: usize| if count == 0 { " zero" } else { "" };
    let _ = write!(
        out,
        "<b>{}</b><code title=\"{}\">{}</code><span class=\"n{}\">{}</span><span class=\"n{}\">{}</span>",
        esc(&name),
        esc(&pane.url),
        esc(&pane_path(&pane.url)),
        zero(console),
        plural(console, "console error", "console errors"),
        zero(failed),
        plural(failed, "failed call", "failed calls"),
    );
    for (diff, against) in diffs(step, pane.pane) {
        let text = match against {
            Against::Panes => "diff",
            Against::Baseline => "baseline diff",
        };
        let _ = write!(out, "<a class=\"diff\" href=\"{}\">{text}</a>", esc(diff));
    }
    if let Some(error) = &pane.error {
        let _ = write!(out, "<span class=\"bad\">{}</span>", esc(error));
    }
    out.push_str("</span>");
}

/// The thumbnail's shape from its screenshot's, so lazy images keep their
/// place before they load.
fn thumbnail_size(pane: &PaneSnapshot) -> String {
    let (width, height) = (u64::from(pane.metrics.png_width), u64::from(pane.metrics.png_height));
    if width == 0 || height == 0 {
        return String::new();
    }
    format!(" width=\"{THUMB_WIDTH}\" height=\"{}\"", (THUMB_WIDTH * height / width).max(1))
}

/// The part of a pane's (redacted) URL that tells panes apart: its path, or
/// the whole URL when it has none (`about:`).
fn pane_path(url: &str) -> String {
    let (_, path, _) = split_url(url);
    if !path.is_empty() {
        path
    } else if !url.is_empty() {
        url.to_string()
    } else {
        "—".to_string()
    }
}

/// No response, or an HTTP error status.
fn call_failed(call: &ApiCall) -> bool {
    matches!(call.outcome, CallOutcome::Failed { .. }) || call.status.is_some_and(|status| status >= 400)
}

/// The diff images drawn for pane `pane` this step, named by its visual
/// findings' detail.
fn diffs(step: &StepRecord, pane: usize) -> Vec<(&str, Against)> {
    let mut found: Vec<(&str, Against)> = Vec::new();
    for finding in &step.findings {
        if finding.check != Check::Visual || !finding.panes.contains(&pane) {
            continue;
        }
        let Some(diff) = finding.detail.get("diff").and_then(|diff| diff.as_str()) else {
            continue;
        };
        if safe_relative(diff) && !found.iter().any(|(seen, _)| *seen == diff) {
            found.push((diff, finding.against));
        }
    }
    found
}

/// A path under the run folder made of plain names only, so a link to it
/// can't leave the run or carry a scheme (`javascript:`).
fn safe_relative(path: &str) -> bool {
    path.len() <= 200
        && path.split('/').all(|segment| {
            !segment.is_empty()
                && !segment.starts_with('.')
                && segment.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        })
}

fn render_findings(out: &mut String, step: &StepRecord, ctx: &StepContext) {
    if step.findings.is_empty() {
        out.push_str("<p class=\"none\">Nothing differs.</p>\n");
        return;
    }
    let mut findings: Vec<&Finding> = step.findings.iter().collect();
    findings.sort_by_key(|finding| !is_unexpected(finding));
    out.push_str("<ol class=\"findings\">\n");
    for finding in findings {
        let class = match (is_unexpected(finding), &finding.allowed_by) {
            (true, _) => "unexpected",
            (false, Some(_)) => "allowed",
            (false, None) => "info",
        };
        let severity = severity_name(finding.severity);
        let _ = write!(
            out,
            "<li class=\"{class}\"><span class=\"sev {severity}\">{severity}</span> <span class=\"msg\">{}</span> <span class=\"fm\">{}",
            esc(&finding.message),
            check_name(finding.check)
        );
        let panes: Vec<String> = finding.panes.iter().map(|&pane| ctx.pane_name(pane)).collect();
        if !panes.is_empty() {
            let _ = write!(out, " · {}", esc(&panes.join(", ")));
        }
        if finding.against == Against::Baseline {
            out.push_str(" · vs baseline");
        }
        if let Some(allowance) = &finding.allowed_by {
            let _ = write!(out, " · <span class=\"ok\">expected: {}</span>", esc(allowance));
        }
        out.push_str("</span>");
        if finding.check == Check::Values {
            region_texts(out, &finding.detail);
        }
        let _ = writeln!(out, " <code class=\"key\">{}</code></li>", esc(&finding.key));
    }
    out.push_str("</ol>\n");
}

/// A values finding's texts: page data its key never carries, so this is the
/// one place they're shown.
fn region_texts(out: &mut String, detail: &serde_json::Value) {
    if detail.get("text").is_none() && detail.get("reference_text").is_none() {
        return;
    }
    let quoted = |key: &str| match detail.get(key) {
        Some(serde_json::Value::String(text)) => format!("“{}”", esc(&truncate_chars(text, 160))),
        _ => "nothing".to_string(),
    };
    let _ = write!(out, " <span class=\"fm\">{} here, {} in the reference</span>", quoted("text"), quoted("reference_text"));
}

/// JUnit XML: one `<testsuite name="<run name>">` with one `<testcase>` per
/// step (`name="Step 3: click button “Save”"`, `classname="tinker.compare"`,
/// time in seconds from the step's start to its snapshot). An Unexpected step
/// gets a `<failure message="…">` listing its unexpected findings; an Error
/// step an `<error>`; Expected steps pass with their allowed findings in
/// `<system-out>`.
pub fn render_junit(summary: &RunSummary, steps: &[StepRecord]) -> String {
    let manifest = &summary.manifest;
    let labels: HashMap<u32, &str> = summary.steps.iter().map(|digest| (digest.seq, digest.label.as_str())).collect();
    let failures = steps.iter().filter(|step| step.verdict == Verdict::Unexpected).count();
    let errors = steps.iter().filter(|step| step.verdict == Verdict::Error).count();
    let total_ms = steps.iter().map(step_ms).fold(0, u64::saturating_add);
    let mut out = String::with_capacity(1024 + steps.len() * 512);
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    let _ = writeln!(
        out,
        "<testsuite name=\"{}\" tests=\"{}\" failures=\"{failures}\" errors=\"{errors}\" skipped=\"0\" time=\"{}\">",
        attr(&run_title(manifest)),
        steps.len(),
        seconds(total_ms)
    );
    out.push_str("  <properties>\n");
    let _ = writeln!(out, "    <property name=\"run\" value=\"{}\"/>", attr(&manifest.id));
    let _ = writeln!(out, "    <property name=\"profile\" value=\"{}\"/>", attr(&manifest.profile));
    if let Some(baseline) = &manifest.baseline {
        let _ = writeln!(out, "    <property name=\"baseline\" value=\"{}\"/>", attr(baseline));
    }
    out.push_str("  </properties>\n");
    for step in steps {
        let label = labels.get(&step.seq).map_or_else(|| step_label(step), |label| label.to_string());
        let name = if label.trim().is_empty() { format!("Step {}", step.seq) } else { format!("Step {}: {label}", step.seq) };
        let _ = write!(
            out,
            "  <testcase name=\"{}\" classname=\"tinker.compare\" time=\"{}\"",
            attr(&name),
            seconds(step_ms(step))
        );
        let (unexpected, others): (Vec<&Finding>, Vec<&Finding>) =
            step.findings.iter().partition(|finding| is_unexpected(finding));
        let problem = match step.verdict {
            Verdict::Unexpected => {
                Some(("failure", "unexpected", messages(&unexpected).unwrap_or_else(|| "unexpected differences".into())))
            }
            Verdict::Error => {
                let errors: Vec<&Finding> = unexpected.iter().copied().filter(|finding| is_settle_error(finding)).collect();
                let message = messages(&errors)
                    .or_else(|| messages(&unexpected))
                    .unwrap_or_else(|| "a pane couldn't be checked".into());
                Some(("error", "error", message))
            }
            Verdict::Same | Verdict::Expected => None,
        };
        // A passing step shows everything it found, so nothing is lost when
        // its verdict and findings disagree.
        let passed: Vec<&Finding> = match problem {
            Some(_) => others,
            None => step.findings.iter().collect(),
        };
        if problem.is_none() && passed.is_empty() {
            out.push_str("/>\n");
            continue;
        }
        out.push_str(">\n");
        if let Some((element, kind, message)) = problem {
            let _ = writeln!(
                out,
                "    <{element} message=\"{}\" type=\"{kind}\">{}</{element}>",
                attr(&message),
                xml_escape(&finding_lines(&unexpected))
            );
        }
        if !passed.is_empty() {
            let _ = writeln!(out, "    <system-out>{}</system-out>", xml_escape(&finding_lines(&passed)));
        }
        out.push_str("  </testcase>\n");
    }
    out.push_str("</testsuite>\n");
    out
}

fn step_ms(step: &StepRecord) -> u64 {
    step.snapped_ms.saturating_sub(step.started_ms)
}

fn seconds(ms: u64) -> String {
    format!("{}.{:03}", ms / 1000, ms % 1000)
}

fn is_settle_error(finding: &Finding) -> bool {
    matches!(finding.key.as_str(), "settle:error" | "baseline:settle:error")
}

fn messages(findings: &[&Finding]) -> Option<String> {
    (!findings.is_empty())
        .then(|| findings.iter().map(|finding| collapse_whitespace(&finding.message)).collect::<Vec<_>>().join("; "))
}

fn finding_lines(findings: &[&Finding]) -> String {
    findings
        .iter()
        .map(|finding| {
            let allowed = finding.allowed_by.as_ref().map(|allowance| format!(" — expected: {allowance}")).unwrap_or_default();
            format!(
                "[{}] {}: {}{allowed} ({})",
                severity_name(finding.severity),
                check_name(finding.check),
                finding.message,
                finding.key
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// An XML attribute value on one line: parsers fold newlines in attributes
/// to spaces anyway.
fn attr(s: &str) -> String {
    xml_escape(&collapse_whitespace(s))
}

/// `s` escaped for HTML text and attribute values (`& < > " '`).
pub fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// html_escape for page data, which can carry characters an HTML document
/// may not contain (NUL, other controls, noncharacters): they're dropped so
/// the report stays valid.
fn esc(s: &str) -> String {
    if s.chars().any(forbidden_in_html) {
        html_escape(&s.chars().filter(|&c| !forbidden_in_html(c)).collect::<String>())
    } else {
        html_escape(s)
    }
}

fn forbidden_in_html(c: char) -> bool {
    let code = u32::from(c);
    (c.is_control() && !matches!(c, '\t' | '\n' | '\x0C' | '\r'))
        || (0xFDD0..=0xFDEF).contains(&code)
        || code & 0xFFFE == 0xFFFE
}

/// `s` escaped for XML 1.0 text and attributes, with characters XML forbids
/// (controls other than tab, newline, carriage return) dropped.
pub fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(c),
            // Outside XML 1.0's Char production: C0 controls, U+FFFE, U+FFFF.
            c if c < ' ' || c == '\u{FFFE}' || c == '\u{FFFF}' => {}
            c => out.push(c),
        }
    }
    out
}

/// JSON safe to put inside `<script type="application/json">`: `<`, `>` and
/// `&` as \u003c \u003e \u0026, with U+2028/U+2029 and the characters an
/// HTML document may not contain (DEL, C1 controls, noncharacters) escaped
/// too.
pub fn json_for_script(value: &serde_json::Value) -> String {
    let json = value.to_string();
    let mut out = String::with_capacity(json.len());
    // These characters only ever appear inside JSON strings, where a \u
    // escape means the same thing.
    for c in json.chars() {
        if matches!(c, '<' | '>' | '&' | '\u{2028}' | '\u{2029}') || forbidden_in_html(c) {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units).iter() {
                let _ = write!(out, "\\u{unit:04x}");
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::compare::model::{Metrics, PaneInfo, WindowInfo};
    use serde_json::json;

    const HTML_VOID: &[&str] = &["meta", "img", "br", "hr", "link", "input", "wbr"];

    /// Every element closed, in order (void elements and `/>` excepted);
    /// script and style content skipped as raw text. A stray `<` in text
    /// shows up as a tag that never closes.
    fn assert_well_formed(doc: &str, void: &[&str]) {
        let mut open: Vec<String> = Vec::new();
        let mut rest = doc;
        while let Some(start) = rest.find('<') {
            rest = &rest[start..];
            let end = rest.find('>').unwrap_or_else(|| panic!("unterminated tag at {:?}", &rest[..rest.len().min(40)]));
            let tag = &rest[1..end];
            rest = &rest[end + 1..];
            if tag.starts_with('!') || tag.starts_with('?') {
                continue;
            }
            if let Some(name) = tag.strip_prefix('/') {
                let last = open.pop().unwrap_or_else(|| panic!("</{name}> closes nothing"));
                assert_eq!(last, name, "</{name}> closes <{last}>");
                continue;
            }
            let name: String = tag.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
            assert!(!name.is_empty(), "a stray < before {tag:?}");
            if tag.ends_with('/') || void.contains(&name.as_str()) {
                continue;
            }
            if name == "script" || name == "style" {
                let close = format!("</{name}>");
                let end = rest.find(&close).unwrap_or_else(|| panic!("<{name}> never closes"));
                rest = &rest[end + close.len()..];
                continue;
            }
            open.push(name);
        }
        assert!(open.is_empty(), "never closed: {open:?}");
    }

    /// The text after `start`, up to the next `end`.
    fn section<'a>(text: &'a str, start: &str, end: &str) -> &'a str {
        let from = text.find(start).unwrap_or_else(|| panic!("{start:?} isn't there")) + start.len();
        let to = text[from..].find(end).map_or(text.len(), |to| from + to);
        &text[from..to]
    }

    fn pane_info(index: usize, label: &str) -> PaneInfo {
        PaneInfo {
            index,
            label: label.into(),
            role: Some(label.into()),
            tab: index + 7,
            jar: Some(format!("jar-{label}")),
            fixture: None,
            start_url: "https://app.example.com/devices".into(),
        }
    }

    fn manifest() -> RunManifest {
        RunManifest {
            id: "20261231-101500-default-1a2b".into(),
            name: "Device list".into(),
            started: "2026-12-31T10:15:00-05:00".into(),
            finished: Some("2026-12-31T10:17:05-05:00".into()),
            tinker_version: "0.3.0".into(),
            profile: "default".into(),
            window: WindowInfo { width: 1280.0, height: 800.0, scale: 2.0 },
            panes: vec![pane_info(0, "admin"), pane_info(1, "viewer")],
            spec: None,
            baseline: Some("20261230-090000-default-0001".into()),
            mode: RunMode::Live,
            state: RunState::Finished,
        }
    }

    fn action(kind: ActionKind, label: &str) -> Action {
        Action { at_ms: 0, pane: 0, kind, label: label.into(), evt: serde_json::Value::Null, url: None }
    }

    fn snapshot(seq: u32, pane: usize) -> PaneSnapshot {
        PaneSnapshot {
            pane,
            url: "https://app.example.com/devices/42?org".into(),
            title: "Devices".into(),
            screenshot: Some(shot_names(seq, pane).0),
            ..PaneSnapshot::default()
        }
    }

    fn finding(check: Check, severity: Severity, message: &str, key: &str, allowed_by: Option<&str>) -> Finding {
        Finding {
            check,
            severity,
            panes: vec![1],
            against: Against::Panes,
            message: message.into(),
            key: key.into(),
            detail: serde_json::Value::Null,
            allowed_by: allowed_by.map(Into::into),
        }
    }

    fn step(seq: u32, actions: Vec<Action>, findings: Vec<Finding>, verdict: Verdict) -> StepRecord {
        let started_ms = 1000 * u64::from(seq);
        StepRecord {
            seq,
            started_ms,
            snapped_ms: started_ms + 250,
            actions,
            panes: vec![snapshot(seq, 0), snapshot(seq, 1)],
            findings,
            verdict,
            merged: false,
        }
    }

    /// One step of each verdict.
    fn steps() -> Vec<StepRecord> {
        let delete = "Pane 2 (viewer) lacks button “Delete”";
        vec![
            step(0, vec![], vec![], Verdict::Same),
            step(
                1,
                vec![action(ActionKind::Click, "click button “Save”")],
                vec![
                    finding(Check::Controls, Severity::Fail, delete, "controls:lacks:button:delete", Some("viewer-no-delete")),
                    finding(Check::Controls, Severity::Fail, "Pane 2 (viewer) lacks heading “Audit”", "controls:lacks:heading2:audit", None),
                    finding(Check::Api, Severity::Warn, "Pane 2 (viewer) didn't call GET /api/audit", "api:missing:GET /api/audit", None),
                    finding(Check::Title, Severity::Info, "Titles differ", "title", None),
                ],
                Verdict::Unexpected,
            ),
            step(
                2,
                vec![action(ActionKind::Navigate, "go to /settings")],
                vec![finding(Check::Settle, Severity::Fail, "Pane 2 (viewer) couldn't be snapshotted: gone", "settle:error", None)],
                Verdict::Error,
            ),
            step(
                3,
                vec![action(ActionKind::Checkpoint, "after login")],
                vec![finding(Check::Controls, Severity::Fail, delete, "controls:lacks:button:delete", Some("viewer-no-delete"))],
                Verdict::Expected,
            ),
        ]
    }

    #[test]
    fn summaries_label_steps_count_verdicts_and_name_thumbnails() {
        let mut steps = steps();
        steps.push(step(4, vec![action(ActionKind::Checkpoint, " ")], vec![], Verdict::Same));
        steps.push(step(
            5,
            vec![action(ActionKind::Click, "click link “Next”"), action(ActionKind::Value, "type into input[name=q]")],
            vec![],
            Verdict::Same,
        ));
        steps[1].panes[1].screenshot = None;
        let summary = summarize(&manifest(), &steps);

        assert_eq!(summary.manifest, manifest());
        let labels: Vec<&str> = summary.steps.iter().map(|digest| digest.label.as_str()).collect();
        assert_eq!(
            labels,
            ["start", "click button “Save”", "go to /settings", "after login", "checkpoint", "click link “Next” → type into input[name=q]"]
        );
        assert_eq!(summary.counts, VerdictCounts { same: 3, expected: 1, unexpected: 1, error: 1 });
        let one = &summary.steps[1];
        assert_eq!((one.seq, one.verdict, one.findings, one.unexpected), (1, Verdict::Unexpected, 4, 2));
        assert_eq!(one.thumbnails, [Some("shots/step-001-p1-thumb.png".to_string()), None]);
        assert_eq!(summary.steps[2].unexpected, 1, "an error finding is unexpected too");
        assert_eq!(summary.steps[3].unexpected, 0, "allowed findings aren't");
        assert_eq!(summary.steps[5].thumbnails[1].as_deref(), Some("shots/step-005-p2-thumb.png"));
    }

    #[test]
    fn html_escaping_covers_markup_and_both_quotes() {
        assert_eq!(
            html_escape(r#"<a href="x" title='y'>&amp;</a>"#),
            "&lt;a href=&quot;x&quot; title=&#39;y&#39;&gt;&amp;amp;&lt;/a&gt;"
        );
        assert_eq!(html_escape("plain “text” \u{2028}"), "plain “text” \u{2028}");
        assert_eq!(esc("a\u{0}b\u{1b}[0m\u{7f}c\u{FFFF}\td\n"), "ab[0mc\td\n", "the report drops what HTML forbids");
    }

    #[test]
    fn xml_escaping_drops_the_characters_xml_forbids() {
        assert_eq!(xml_escape("a\u{0}b\u{1b}[31mc\u{7}\td\ne\rf\u{FFFE}\u{FFFF}g"), "ab[31mc\td\ne\rfg");
        assert_eq!(xml_escape(r#"<x a="1" b='2'>&</x>"#), "&lt;x a=&quot;1&quot; b=&apos;2&apos;&gt;&amp;&lt;/x&gt;");
        assert_eq!(xml_escape("é “q” \u{85}\u{1F600}"), "é “q” \u{85}\u{1F600}", "XML 1.0 allows the rest");
    }

    #[test]
    fn script_json_cannot_end_its_script_or_open_a_comment() {
        let forbidden = ['\u{7f}', '\u{85}', '\u{9b}', '\u{FFFE}', '\u{FDD0}', '\u{1FFFE}'];
        let value = json!({
            "title": "</script><script>alert(1)</script><!-- x -->",
            "amp": "a&b",
            "separators": "\u{2028}\u{2029}",
            "forbidden in html": forbidden.iter().collect::<String>(),
            "<key>": 1,
        });
        let out = json_for_script(&value);
        for raw in ['<', '>', '&', '\u{2028}', '\u{2029}'].iter().chain(&forbidden) {
            assert!(!out.contains(*raw), "{raw:?} in {out}");
        }
        assert!(out.contains(r"\u003c/script\u003e"), "{out}");
        assert!(out.contains(r"\u003c!--"), "{out}");
        assert!(out.contains(r"\u2028\u2029"), "{out}");
        assert!(out.contains(r"\u007f\u0085\u009b\ufffe\ufdd0\ud83f\udffe"), "{out}");
        assert_eq!(serde_json::from_str::<serde_json::Value>(&out).unwrap(), value);
    }

    #[test]
    fn the_report_is_a_static_page_with_a_csp_and_both_colour_schemes() {
        let steps = steps();
        let html = render_html(&summarize(&manifest(), &steps), &steps);
        assert!(html.starts_with("<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">"));
        assert!(html.contains(
            r#"<meta http-equiv="Content-Security-Policy" content="default-src 'none'; img-src 'self'; style-src 'unsafe-inline'">"#
        ));
        assert!(html.contains("@media (prefers-color-scheme: dark)"));
        assert_eq!(html.matches("<script").count(), 1, "the data island is the only script");
        assert!(html.contains("<script type=\"application/json\" id=\"tinker-summary\">"));
        assert_well_formed(&html, HTML_VOID);
    }

    #[test]
    fn the_header_shows_the_run_its_panes_and_verdict_chips() {
        let steps = steps();
        let html = render_html(&summarize(&manifest(), &steps), &steps);
        let header = section(&html, "<header>", "</header>");
        assert!(header.contains("<h1>Device list</h1>"));
        assert!(header.contains("2026-12-31 10:15:00 · took 2m 05s"));
        assert!(header.contains("profile <b>default</b> · live · finished"));
        assert!(header.contains("baseline <a href=\"../20261230-090000-default-0001/report.html\">"));
        assert!(header.contains("run <code>20261231-101500-default-1a2b</code>"));
        assert!(header.contains("<span class=\"chip same\">1 same</span>"));
        assert!(header.contains("<span class=\"chip unexpected\">1 unexpected</span>"));
        assert!(header.contains("<span class=\"chip error\">1 error</span>"));
        let panes = section(&html, "<table class=\"panes\">", "</table>");
        assert!(panes.contains("<tr><td>2</td><td>viewer</td><td>viewer</td><td>jar-viewer</td>"));
    }

    #[test]
    fn unexpected_steps_start_open_with_unexpected_findings_first() {
        let steps = steps();
        let html = render_html(&summarize(&manifest(), &steps), &steps);
        assert!(html.contains("<details class=\"step same\" id=\"step-0\">"));
        assert!(html.contains("<details class=\"step unexpected\" id=\"step-1\" open>"));
        assert!(html.contains("<details class=\"step error\" id=\"step-2\">"));
        assert!(html.contains("<details class=\"step expected\" id=\"step-3\">"));
        assert_eq!(html.matches(" open>").count(), 1);

        let findings = section(&html, "id=\"step-1\"", "</details>");
        let at = |text: &str| findings.find(text).unwrap_or_else(|| panic!("{text:?} isn't in step 1"));
        let order = [at("lacks heading “Audit”"), at("didn&#39;t call GET /api/audit"), at("lacks button “Delete”"), at("Titles differ")];
        assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "unexpected first, the rest as found: {order:?}");
        assert!(findings.contains("<span class=\"ok\">expected: viewer-no-delete</span>"));
        assert!(findings.contains("<span class=\"sev warn\">warn</span>"));
        assert!(findings.contains("<code class=\"key\">controls:lacks:heading2:audit</code>"));
        assert!(findings.contains("2 unexpected"));
    }

    #[test]
    fn thumbnails_link_to_full_screenshots_and_diffs_and_nowhere_else() {
        let mut steps = steps();
        let mut visual = finding(Check::Visual, Severity::Fail, "Pane 2 (viewer) looks different", "visual", None);
        visual.detail = json!({"fraction": 0.2, "diff": "shots/step-001-p2-diff.png"});
        let mut hostile = finding(Check::Visual, Severity::Fail, "odd diff", "baseline:visual", None);
        hostile.panes = vec![0];
        hostile.against = Against::Baseline;
        hostile.detail = json!({"diff": "javascript:alert(1)"});
        steps[1].findings.extend([visual, hostile]);
        steps[1].panes[0].screenshot = Some("../../outside.png".into());
        steps[1].panes[1].metrics = Metrics { png_width: 1000, png_height: 1400, ..Metrics::default() };
        steps[1].panes[1].console.push(Default::default());
        let html = render_html(&summarize(&manifest(), &steps), &steps);

        let row = section(&html, "id=\"step-1\"", "</summary>");
        assert!(row.contains(
            "<a href=\"shots/step-001-p2.png\" title=\"Devices\"><img src=\"shots/step-001-p2-thumb.png\" \
             alt=\"Step 1, Pane 2 (viewer)\" width=\"160\" height=\"224\" loading=\"lazy\"></a>"
        ));
        assert!(row.contains("<a class=\"diff\" href=\"shots/step-001-p2-diff.png\">diff</a>"));
        assert!(row.contains("<code title=\"https://app.example.com/devices/42?org\">/devices/42</code>"));
        assert!(row.contains("<span class=\"n\">1 console error</span><span class=\"n zero\">0 failed calls</span>"));
        assert!(row.contains("<img src=\"shots/step-001-p1-thumb.png\""), "a thumbnail without its unsafe link");
        assert!(!html.contains("javascript:"));
        assert!(!html.contains("outside.png"));
    }

    #[test]
    fn failed_calls_count_errors_but_not_ignored_requests() {
        let mut steps = steps();
        let call = |path: &str, status: Option<u16>, outcome: CallOutcome| ApiCall {
            method: "GET".into(),
            path: path.into(),
            template: path.into(),
            status,
            outcome,
            ..ApiCall::default()
        };
        let polled = || call("/api/poll", Some(504), CallOutcome::Done);
        steps[0].panes[0].api = vec![
            call("/api/a", Some(200), CallOutcome::Done),
            call("/api/b", Some(403), CallOutcome::Done),
            call("/api/c", None, CallOutcome::Failed { error: "cors".into() }),
            call("/api/telemetry", None, CallOutcome::Failed { error: "blocked".into() }),
            call("/api/d", None, CallOutcome::Pending),
            polled(),
        ];
        steps[0].panes[1].api = vec![polled(), call("/api/b", Some(500), CallOutcome::Done)];
        steps[1].panes[0].api = vec![polled(), polled()];
        let mut manifest = manifest();
        manifest.spec = Some(Spec { ignore_requests: vec!["/telemetry".into(), "/^\\/api\\/poll$/".into()], ..Spec::default() });
        let html = render_html(&summarize(&manifest, &steps), &steps);
        let start = section(&html, "id=\"step-0\"", "</summary>");
        assert!(start.contains("2 failed calls<"), "{start}");
        assert!(start.contains("1 failed call<"), "{start}");
        assert!(section(&html, "id=\"step-1\"", "</summary>").contains("0 failed calls"));
    }

    #[test]
    fn page_strings_are_escaped_wherever_they_land() {
        let mut steps = steps();
        let mut manifest = manifest();
        manifest.name = "<script>alert('name')</script>".into();
        manifest.panes[1].label = "vi\"ewer' onmouseover='alert(1)".into();
        steps[1].panes[1].title = "Devices\" onclick=\"alert(2)".into();
        steps[1].panes[1].error = Some("<img src=x onerror=alert(3)>".into());
        steps[1].findings[1].message = "lacks “</script><!--” \u{2028}".into();
        steps[1].findings[1].key = "controls:lacks:heading2:</script><!--".into();
        steps[1].actions[0].label = "click <b>bold</b> & \u{0}null\u{7f}\u{85}\u{9b}\u{FFFE}\u{FDD0}\u{1FFFE}".into();
        let mut values = finding(Check::Values, Severity::Fail, "Org name differs", "values:org", None);
        values.detail = json!({"region": "org", "text": "<i>Acme</i>", "reference_text": null});
        steps[1].findings.push(values);
        let summary = summarize(&manifest, &steps);
        let html = render_html(&summary, &steps);
        let island_start = "<script type=\"application/json\" id=\"tinker-summary\">";
        let (page, island) = html.split_once(island_start).unwrap();

        assert!(!html.contains("<script>alert"));
        assert!(page.contains("<h1>&lt;script&gt;alert(&#39;name&#39;)&lt;/script&gt;</h1>"));
        assert!(!page.contains("onmouseover='"), "quotes in JSON strings are inert; in the page they're escaped");
        assert!(page.contains("vi&quot;ewer&#39; onmouseover=&#39;alert(1)"));
        assert!(!page.contains("\" onclick=\""));
        assert!(!html.contains("<img src=x"));
        assert!(!html.contains("<b>bold</b>"));
        assert!(page.contains("click &lt;b&gt;bold&lt;/b&gt; &amp; null</span>"));
        assert!(page.contains("“&lt;i&gt;Acme&lt;/i&gt;” here, nothing in the reference"));
        for forbidden in ['\u{0}', '\u{7f}', '\u{85}', '\u{9b}', '\u{FFFE}', '\u{FDD0}', '\u{1FFFE}'] {
            assert!(!html.contains(forbidden), "{forbidden:?} in the page or its data island");
        }
        assert_eq!(html.matches("</script>").count(), 1, "only the data island's own end tag");
        assert!(!html.contains("<!--"));

        let island = section(island, "", "</script>");
        assert!(!island.contains('\u{2028}'));
        assert_eq!(serde_json::from_str::<serde_json::Value>(island).unwrap(), serde_json::to_value(&summary).unwrap());
        assert_well_formed(&html, HTML_VOID);
    }

    #[test]
    fn a_run_without_steps_or_their_summaries_still_renders() {
        let html = render_html(&summarize(&manifest(), &[]), &[]);
        assert!(html.contains("No steps yet."));
        assert_well_formed(&html, HTML_VOID);

        let steps = steps();
        let html = render_html(&summarize(&manifest(), &[]), &steps);
        assert!(html.contains("<span class=\"label\">click button “Save”</span>"), "labels from the steps themselves");
        assert!(html.contains("<img src=\"shots/step-001-p1-thumb.png\""));
        assert_well_formed(&html, HTML_VOID);

        let xml = render_junit(&summarize(&manifest(), &[]), &[]);
        assert!(xml.contains("tests=\"0\" failures=\"0\" errors=\"0\""));
        assert_well_formed(&xml, &[]);
    }

    #[test]
    fn junit_fails_unexpected_steps_errors_error_steps_and_passes_the_rest() {
        let steps = steps();
        let xml = render_junit(&summarize(&manifest(), &steps), &steps);
        assert!(xml.starts_with(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuite name=\"Device list\" tests=\"4\" failures=\"1\" \
             errors=\"1\" skipped=\"0\" time=\"1.000\">"
        ));
        assert!(xml.contains("<property name=\"run\" value=\"20261231-101500-default-1a2b\"/>"));
        assert!(xml.contains("<testcase name=\"Step 0: start\" classname=\"tinker.compare\" time=\"0.250\"/>"));

        let failing = section(&xml, "<testcase name=\"Step 1: click button “Save”\" classname=\"tinker.compare\" time=\"0.250\">", "</testcase>");
        assert!(failing.contains(
            "<failure message=\"Pane 2 (viewer) lacks heading “Audit”; Pane 2 (viewer) didn&apos;t call GET /api/audit\" type=\"unexpected\">"
        ));
        let failure = section(failing, "<failure", "</failure>");
        assert!(failure.contains("[fail] controls: Pane 2 (viewer) lacks heading “Audit” (controls:lacks:heading2:audit)"));
        assert!(failure.contains("[warn] api: "));
        assert!(!failure.contains("Delete"), "allowed findings aren't failures");
        let out = section(failing, "<system-out>", "</system-out>");
        assert!(out.contains("lacks button “Delete” — expected: viewer-no-delete"));
        assert!(out.contains("[info] title: Titles differ"));

        let erroring = section(&xml, "<testcase name=\"Step 2: go to /settings\"", "</testcase>");
        assert!(erroring.contains("<error message=\"Pane 2 (viewer) couldn&apos;t be snapshotted: gone\" type=\"error\">"));
        assert!(!erroring.contains("<failure"));

        let passing = section(&xml, "<testcase name=\"Step 3: after login\"", "</testcase>");
        assert!(!passing.contains("<failure") && !passing.contains("<error"));
        assert!(passing.contains("<system-out>[fail] controls: Pane 2 (viewer) lacks button “Delete” — expected: viewer-no-delete"));

        assert_eq!(xml.matches("<failure ").count(), 1);
        assert_eq!(xml.matches("<error ").count(), 1);
        assert_well_formed(&xml, &[]);
    }

    #[test]
    fn junit_escapes_names_and_messages_and_drops_forbidden_characters() {
        let mut steps = steps();
        let mut manifest = manifest();
        manifest.name = "Run <&> \"q\" 'a'\u{1}".into();
        steps[1].findings[1].message = "bad \u{0}\u{1b}[31mred & <b>\nline".into();
        steps[1].actions[0].label = "click “Save”\u{FFFE}".into();
        let xml = render_junit(&summarize(&manifest, &steps), &steps);
        assert!(xml.contains("<testsuite name=\"Run &lt;&amp;&gt; &quot;q&quot; &apos;a&apos;\""));
        assert!(xml.contains("<testcase name=\"Step 1: click “Save”\""));
        assert!(xml.contains("<failure message=\"bad [31mred &amp; &lt;b&gt; line; "), "one line in an attribute");
        assert!(xml.contains("bad [31mred &amp; &lt;b&gt;\nline (controls"), "lines kept in the body");
        for forbidden in ['\u{0}', '\u{1}', '\u{1b}', '\u{FFFE}'] {
            assert!(!xml.contains(forbidden), "{forbidden:?}");
        }
        assert_well_formed(&xml, &[]);
    }
}
