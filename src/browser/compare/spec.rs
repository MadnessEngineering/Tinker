//! Reading a run's spec and judging findings against it: which differences
//! are expected, and what a step's verdict is.
//!
//! # Patterns
//!
//! - Controls (`lacks`, `extra`): `role:name`, `role:/regex/`, or `*` as the
//!   role for any role. An exact name compares by `normalize::name_key`
//!   (case-insensitive, whitespace collapsed, digits as `#`); a `/regex/`
//!   runs case-insensitively on the raw name.
//! - API (`api`): `METHOD /path`, METHOD case-insensitive or `*`; the path is
//!   compared with the call's template (normalize::path_template of the
//!   pattern too, so `/devices/42` matches `/devices/:id`), or is `/regex/`
//!   tried on the path and on the template. A bare path means any method.
//! - Routes (`route`): a path (compared as templates) or `/regex/`.
//! - Keys (`key`): `/regex/` or an exact key.
//!
//! A `/regex/` is written between slashes; anything else is literal. In
//! `api` and `route`, text between slashes is a regex only when it holds a
//! regex character (`^ $ * + ? ( ) [ ] { } | \`), so a path with a trailing
//! slash (`/api/devices/`, as Django serves them) stays that path instead of
//! allowing every path that contains `api/devices`. Regexes compile when the
//! spec is parsed, so a bad one is an error then, never a silent non-match
//! later.
//!
//! # Matching
//!
//! An allowance covers a finding when every field it sets matches:
//! - `role` / `user`: the finding's panes are all panes whose spec user has
//!   that role / name (case-insensitive). Pane `i` is `spec.users[i]`; with
//!   no users in the spec, `ctx.panes[i].role` and `.label`. Neither covers
//!   a finding with no panes.
//! - `check`: the finding's check.
//! - `lacks`: the finding key starts `controls:lacks:` or
//!   `baseline:controls:lacks:` and the pattern matches its detail's `role`
//!   and `name`. `extra` the same with `controls:extra:`.
//! - `api` (with optional `status`): the finding's check is Api, its detail's
//!   `method` and `template` match, and when `status` is set the detail's
//!   `status` is one of them. `status` without `api` covers any Api finding
//!   with one of those statuses.
//! - `region`: the finding's check is Values and its detail's `region` is it
//!   (case-insensitive).
//! - `route`: the finding's check is Route and the pattern matches its
//!   detail's `path` or `template`.
//! - `key`: matches the finding's key.
//!
//! `settle:error` (and `baseline:settle:error`) findings can't be allowed: a
//! pane that couldn't be checked is never "expected".

use std::collections::hash_map::Entry;
use std::collections::HashMap;

use regex::Regex;

use super::model::{Allowance, Check, Finding, Severity, Spec, StepContext, Verdict};
use super::normalize::{collapse_whitespace, name_key, path_template, split_url};

/// Parse and validate a spec file's JSON. Errors say what's wrong and where
/// (`allow[2].lacks: bad regex …`).
///
/// Checked: the JSON parses (unknown fields are errors, as is an array where
/// an object belongs); at most 3 users, each with a non-empty unique name;
/// region names non-empty and unique, selectors non-empty; masks non-empty;
/// every `/regex/` compiles; `visual.tolerance` and `visual.threshold`
/// within 0-1; `settle.quiet_ms` within 100-10000 and `settle.timeout_ms`
/// within 1000-120000 and above `quiet_ms`; an allowance sets at least one
/// field besides `id` and `why`, and none it sets is empty or of a shape
/// that could never match: a control pattern without a role, an API pattern
/// without a path or with a method that isn't letters, a literal path that
/// is a URL or holds a space, a brace or a `*`. Names are unique ignoring
/// case, as allowances select users and regions that way and finding keys
/// lowercase region names. Every problem found is reported, joined by `; `.
pub fn parse_spec(json: &str) -> Result<Spec, String> {
    // Windows PowerShell 5.1 saves UTF-8 with a byte order mark.
    let json = json.strip_prefix('\u{FEFF}').unwrap_or(json);
    let value: serde_json::Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let arrays = arrays_for_objects(&value);
    if !arrays.is_empty() {
        return Err(arrays.join("; "));
    }
    // Parsed again as text, not from `value`, so type errors keep their line and column.
    let spec: Spec = serde_json::from_str(json).map_err(|e| e.to_string())?;
    validate(&spec)?;
    Ok(spec)
}

/// The checks parse_spec runs, for a spec built in code.
pub fn validate(spec: &Spec) -> Result<(), String> {
    let mut errors = Vec::new();
    if spec.users.len() > 3 {
        errors.push(format!("users: at most 3, got {}", spec.users.len()));
    }
    check_names(&mut errors, "users", spec.users.iter().map(|user| user.name.as_str()));
    check_names(&mut errors, "regions", spec.regions.iter().map(|region| region.name.as_str()));
    for (index, region) in spec.regions.iter().enumerate() {
        if region.selector.trim().is_empty() {
            errors.push(format!("regions[{index}].selector: empty"));
        }
    }
    for (index, mask) in spec.masks.iter().enumerate() {
        if mask.trim().is_empty() {
            errors.push(format!("masks[{index}]: empty"));
        }
    }
    for (index, pattern) in spec.ignore_requests.iter().enumerate() {
        if let Some(Err(err)) = as_regex(pattern) {
            errors.push(format!("ignore_requests[{index}]: {}", bad_regex(pattern, &err)));
        }
    }
    check_fraction(&mut errors, "visual.tolerance", spec.visual.tolerance);
    check_fraction(&mut errors, "visual.threshold", spec.visual.threshold);
    let (quiet, timeout) = (spec.settle.quiet_ms, spec.settle.timeout_ms);
    let quiet_in_range = check_range(&mut errors, "settle.quiet_ms", quiet, 100, 10_000);
    let timeout_in_range = check_range(&mut errors, "settle.timeout_ms", timeout, 1_000, 120_000);
    if quiet_in_range && timeout_in_range && timeout <= quiet {
        errors.push(format!("settle.timeout_ms: {timeout} must be above settle.quiet_ms ({quiet})"));
    }
    for (index, allowance) in spec.allow.iter().enumerate() {
        if let Err(problems) = Rule::compile(index, allowance) {
            errors.extend(problems);
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Mark the findings the spec's allowances cover: `allowed_by` gets the first
/// matching allowance's `id`, else its `why`, else `allow[N]`. The rest get
/// None, so findings judged again under an edited spec keep no stale label.
pub fn apply_allowances(findings: &mut [Finding], ctx: &StepContext, spec: &Spec) {
    // An allowance validate would refuse is left out rather than half-applied:
    // one that sets nothing would otherwise cover every finding.
    let rules: Vec<Rule> =
        spec.allow.iter().enumerate().filter_map(|(index, allowance)| Rule::compile(index, allowance).ok()).collect();
    for finding in findings.iter_mut() {
        finding.allowed_by = if is_settle_error(&finding.key) {
            None
        } else {
            rules.iter().find(|rule| rule.covers(finding, ctx, spec)).map(Rule::label)
        };
    }
}

/// A step's verdict from its findings (allowances already applied):
/// Error when any finding's key is `settle:error` or `baseline:settle:error`;
/// else Unexpected when any Warn or Fail finding isn't allowed; else Expected
/// when there are findings (allowed, or Info); else Same.
pub fn verdict(findings: &[Finding]) -> Verdict {
    if findings.iter().any(|finding| is_settle_error(&finding.key)) {
        return Verdict::Error;
    }
    let unexpected = findings.iter().any(|finding| match finding.severity {
        Severity::Info => false,
        Severity::Warn | Severity::Fail => finding.allowed_by.is_none(),
    });
    if unexpected {
        Verdict::Unexpected
    } else if findings.is_empty() {
        Verdict::Same
    } else {
        Verdict::Expected
    }
}

/// Does a controls pattern (`role:name`, `role:/regex/`, `*:…`) match a
/// control's role and raw name? A malformed pattern matches nothing.
pub fn control_pattern_matches(pattern: &str, role: &str, name: &str) -> bool {
    ControlPattern::parse(pattern).is_ok_and(|pattern| pattern.matches(role, name))
}

/// Does an API pattern (`METHOD /path`, `* /regex/`, `/path`) match a call?
pub fn api_pattern_matches(pattern: &str, method: &str, path: &str, template: &str) -> bool {
    ApiPattern::parse(pattern).is_ok_and(|pattern| pattern.matches(method, path, template))
}

/// Does a path pattern (a path compared as templates, or `/regex/`) match a
/// path or its template?
pub fn path_pattern_matches(pattern: &str, path: &str, template: &str) -> bool {
    PathPattern::parse(pattern).is_ok_and(|pattern| pattern.matches(path, template))
}

/// Is a request path to be left out (`spec.ignore_requests`: substrings, or
/// `/regex/` on the path or template)? A regex that doesn't compile ignores
/// nothing (parse_spec refuses such a spec in the first place).
pub fn ignores_request(spec: &Spec, path: &str, template: &str) -> bool {
    spec.ignore_requests.iter().any(|pattern| match as_regex(pattern) {
        Some(Ok(re)) => re.is_match(path) || re.is_match(template),
        Some(Err(_)) => false,
        None => !pattern.is_empty() && (path.contains(pattern.as_str()) || template.contains(pattern.as_str())),
    })
}

/// A `/regex/` pattern compiled (case-insensitive), or None for a literal.
pub(crate) fn as_regex(pattern: &str) -> Option<Result<regex::Regex, regex::Error>> {
    let inner = pattern.strip_prefix('/')?.strip_suffix('/')?;
    if inner.is_empty() {
        return None;
    }
    Some(regex::RegexBuilder::new(inner).case_insensitive(true).build())
}

/// serde fills a struct from a JSON array by position, past
/// `deny_unknown_fields`: `[]` would pass as an empty spec, and
/// `{"visual": [0.5]}` would quietly set whichever field comes first.
fn arrays_for_objects(spec: &serde_json::Value) -> Vec<String> {
    const PROBLEM: &str = "expected an object, got an array";
    if spec.is_array() {
        return vec![PROBLEM.to_string()];
    }
    let mut places: Vec<String> = ["visual", "settle"]
        .into_iter()
        .filter(|field| spec.get(field).is_some_and(serde_json::Value::is_array))
        .map(String::from)
        .collect();
    for list in ["users", "regions", "allow"] {
        let items = spec.get(list).and_then(serde_json::Value::as_array).map_or(&[][..], Vec::as_slice);
        let arrays = items.iter().enumerate().filter(|(_, item)| item.is_array());
        places.extend(arrays.map(|(index, _)| format!("{list}[{index}]")));
    }
    places.into_iter().map(|place| format!("{place}: {PROBLEM}")).collect()
}

/// Names compared ignoring case: allowances select users and regions that
/// way, and finding keys carry region names lowercased.
fn check_names<'n>(errors: &mut Vec<String>, list: &str, names: impl Iterator<Item = &'n str>) {
    let mut first_seen: HashMap<String, usize> = HashMap::new();
    for (index, name) in names.enumerate() {
        let name = name.trim();
        if name.is_empty() {
            errors.push(format!("{list}[{index}].name: empty"));
            continue;
        }
        match first_seen.entry(name.to_lowercase()) {
            Entry::Occupied(first) => {
                errors.push(format!("{list}[{index}].name: {name:?} repeats {list}[{}].name", first.get()))
            }
            Entry::Vacant(slot) => {
                slot.insert(index);
            }
        }
    }
}

fn check_fraction(errors: &mut Vec<String>, field: &str, value: f64) {
    if !(0.0..=1.0).contains(&value) {
        errors.push(format!("{field}: {value} is outside 0-1"));
    }
}

fn check_range(errors: &mut Vec<String>, field: &str, value: u64, min: u64, max: u64) -> bool {
    let in_range = (min..=max).contains(&value);
    if !in_range {
        errors.push(format!("{field}: {value} is outside {min}-{max}"));
    }
    in_range
}

/// `bad regex /(x/: unclosed group`. The regex crate's message spans several
/// lines around a caret diagram, which a one-line error can't show, so only
/// its closing `error:` line is kept.
fn bad_regex(pattern: &str, err: &regex::Error) -> String {
    let text = err.to_string();
    let problem = text
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix("error: "))
        .map_or_else(|| collapse_whitespace(&text), str::to_string);
    format!("bad regex {pattern}: {problem}")
}

fn is_settle_error(key: &str) -> bool {
    matches!(key, "settle:error" | "baseline:settle:error")
}

/// Text as a spec pattern gives it: `/regex/`, or a literal kept in the form
/// its candidates are compared in.
enum TextPattern {
    Literal { want: String, normalize: fn(&str) -> String },
    Regex(Regex),
}

impl TextPattern {
    fn parse(pattern: &str, normalize: fn(&str) -> String) -> Result<TextPattern, String> {
        match as_regex(pattern) {
            Some(Ok(re)) => Ok(TextPattern::Regex(re)),
            Some(Err(err)) => Err(bad_regex(pattern, &err)),
            None => Ok(TextPattern::literal(pattern, normalize)),
        }
    }

    fn literal(pattern: &str, normalize: fn(&str) -> String) -> TextPattern {
        TextPattern::Literal { want: normalize(pattern), normalize }
    }

    /// A regex searches the raw text; a literal compares it normalized.
    fn matches(&self, text: &str) -> bool {
        match self {
            TextPattern::Literal { want, normalize } => normalize(text) == *want,
            TextPattern::Regex(re) => re.is_match(text),
        }
    }
}

const CONTROL_FORMAT: &str = "expected role:name, role:/regex/ or *:name";
const API_FORMAT: &str = "expected METHOD /path, * /path or /path";

struct ControlPattern {
    /// None for `*`.
    role: Option<String>,
    name: TextPattern,
}

impl ControlPattern {
    fn parse(pattern: &str) -> Result<ControlPattern, String> {
        let (role, name) = pattern.trim().split_once(':').ok_or(CONTROL_FORMAT)?;
        let role = role.trim();
        if role.is_empty() {
            return Err(CONTROL_FORMAT.to_string());
        }
        // `button:` is an unnamed button, so an empty name is kept.
        let name = TextPattern::parse(name.trim(), name_key)?;
        Ok(ControlPattern { role: (role != "*").then(|| role.to_string()), name })
    }

    fn matches(&self, role: &str, name: &str) -> bool {
        self.role.as_deref().is_none_or(|want| want.eq_ignore_ascii_case(role.trim())) && self.name.matches(name)
    }
}

struct ApiPattern {
    /// None for `*` or a bare path.
    method: Option<String>,
    path: PathPattern,
}

impl ApiPattern {
    fn parse(pattern: &str) -> Result<ApiPattern, String> {
        let pattern = pattern.trim();
        let (method, path) = if pattern.starts_with('/') {
            ("*", pattern)
        } else {
            match pattern.split_once(char::is_whitespace) {
                Some((method, path)) if !path.trim().is_empty() => (method, path),
                _ => return Err(API_FORMAT.to_string()),
            }
        };
        if method != "*" && !method.chars().all(|c| c.is_ascii_alphabetic()) {
            return Err(format!("{method} is not a method; {API_FORMAT}"));
        }
        Ok(ApiPattern { method: (method != "*").then(|| method.to_string()), path: PathPattern::parse(path)? })
    }

    fn matches(&self, method: &str, path: &str, template: &str) -> bool {
        self.method.as_deref().is_none_or(|want| want.eq_ignore_ascii_case(method.trim()))
            && self.path.matches(path, template)
    }
}

/// What makes text between slashes a regex in a path pattern. Not `.`: paths
/// are full of dots (`/socket.io/`, `/v1.2/`).
const REGEX_CHARS: &[char] = &['^', '$', '*', '+', '?', '(', ')', '[', ']', '{', '}', '|', '\\'];

struct PathPattern(TextPattern);

impl PathPattern {
    fn parse(pattern: &str) -> Result<PathPattern, String> {
        let pattern = pattern.trim();
        if pattern.is_empty() {
            // path_template("") is `/`: an empty pattern would quietly mean the root.
            return Err("empty".to_string());
        }
        if pattern.contains(REGEX_CHARS) {
            if let Some(regex) = as_regex(pattern) {
                return regex.map(|re| PathPattern(TextPattern::Regex(re))).map_err(|err| bad_regex(pattern, &err));
            }
        }
        check_literal_path(pattern)?;
        Ok(PathPattern(TextPattern::literal(pattern, path_template)))
    }

    /// An empty candidate is a detail that wasn't recorded, not the root.
    fn matches(&self, path: &str, template: &str) -> bool {
        [path, template].into_iter().filter(|candidate| !candidate.is_empty()).any(|candidate| self.0.matches(candidate))
    }
}

/// Recorded paths come from parsed URLs, so they never start with an origin
/// or hold a space or a brace (URL parsing percent-encodes both), and
/// templates know `:id` but not globs: a literal path with any of those could
/// never match. The URL itself isn't repeated back, as its query may carry a
/// token.
fn check_literal_path(path: &str) -> Result<(), String> {
    if path.split_once("://").is_some_and(|(scheme, _)| is_scheme(scheme)) {
        let (_, url_path, _) = split_url(path);
        return Err(if url_path.is_empty() {
            "a URL; give its path".to_string()
        } else {
            format!("a URL; give its path ({url_path})")
        });
    }
    if path.contains(char::is_whitespace) {
        return Err(format!("{path:?}: a path has no spaces"));
    }
    if path.contains(['{', '}']) {
        return Err(format!("{path}: an id is written :id, not in braces"));
    }
    if path.contains('*') {
        return Err(format!("{path}: * is no wildcard here; use :id for an id, or a /regex/"));
    }
    Ok(())
}

fn is_scheme(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_alphabetic())
        && text.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

fn parse_key(pattern: &str) -> Result<TextPattern, String> {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return Err("empty".to_string());
    }
    TextPattern::parse(pattern, str::to_owned)
}

/// An allowance with its patterns parsed, so a step compiles each regex once.
struct Rule<'a> {
    index: usize,
    allowance: &'a Allowance,
    lacks: Option<ControlPattern>,
    extra: Option<ControlPattern>,
    api: Option<ApiPattern>,
    route: Option<PathPattern>,
    key: Option<TextPattern>,
}

impl<'a> Rule<'a> {
    /// The allowance ready to match, or every problem with it, each prefixed
    /// with where it is (`allow[2].lacks: …`).
    fn compile(index: usize, allowance: &'a Allowance) -> Result<Rule<'a>, Vec<String>> {
        // Destructured in full so a field added to Allowance can't be missed here.
        let Allowance { id: _, why: _, role, user, check, lacks, extra, api, status, region, route, key } = allowance;
        let mut problems = Vec::new();
        let sets_something = role.is_some()
            || user.is_some()
            || check.is_some()
            || lacks.is_some()
            || extra.is_some()
            || api.is_some()
            || status.is_some()
            || region.is_some()
            || route.is_some()
            || key.is_some();
        if !sets_something {
            problems.push(format!("allow[{index}]: sets nothing besides id and why"));
        }
        for (field, value) in [("role", role), ("user", user), ("region", region)] {
            if value.as_deref().is_some_and(|value| value.trim().is_empty()) {
                problems.push(format!("allow[{index}].{field}: empty"));
            }
        }
        if status.as_ref().is_some_and(Vec::is_empty) {
            problems.push(format!("allow[{index}].status: empty"));
        }
        let lacks = parse_field(&mut problems, index, "lacks", lacks.as_deref(), ControlPattern::parse);
        let extra = parse_field(&mut problems, index, "extra", extra.as_deref(), ControlPattern::parse);
        let api = parse_field(&mut problems, index, "api", api.as_deref(), ApiPattern::parse);
        let route = parse_field(&mut problems, index, "route", route.as_deref(), PathPattern::parse);
        let key = parse_field(&mut problems, index, "key", key.as_deref(), parse_key);
        if problems.is_empty() {
            Ok(Rule { index, allowance, lacks, extra, api, route, key })
        } else {
            Err(problems)
        }
    }

    fn covers(&self, finding: &Finding, ctx: &StepContext, spec: &Spec) -> bool {
        let allowance = self.allowance;
        allowance.check.is_none_or(|check| check == finding.check)
            && self.covers_panes(&finding.panes, ctx, spec)
            && self.lacks.as_ref().is_none_or(|pattern| controls_finding_matches(finding, "controls:lacks:", pattern))
            && self.extra.as_ref().is_none_or(|pattern| controls_finding_matches(finding, "controls:extra:", pattern))
            && self.api.as_ref().is_none_or(|pattern| api_finding_matches(finding, pattern))
            && allowance.status.as_deref().is_none_or(|statuses| status_is_one_of(finding, statuses))
            && allowance.region.as_deref().is_none_or(|region| region_is(finding, region))
            && self.route.as_ref().is_none_or(|pattern| route_finding_matches(finding, pattern))
            && self.key.as_ref().is_none_or(|pattern| pattern.matches(&finding.key))
    }

    /// A finding without panes can't be pinned on anyone, so `role` and
    /// `user` never cover it.
    fn covers_panes(&self, panes: &[usize], ctx: &StepContext, spec: &Spec) -> bool {
        let role = self.allowance.role.as_deref();
        let user = self.allowance.user.as_deref();
        if role.is_none() && user.is_none() {
            return true;
        }
        !panes.is_empty()
            && panes.iter().all(|&pane| {
                pane_identity(pane, ctx, spec).is_some_and(|(pane_role, pane_name)| {
                    role.is_none_or(|want| pane_role.is_some_and(|have| same_text(have, want)))
                        && user.is_none_or(|want| same_text(pane_name, want))
                })
            })
    }

    fn label(&self) -> String {
        [self.allowance.id.as_deref(), self.allowance.why.as_deref()]
            .into_iter()
            .flatten()
            .find(|text| !text.trim().is_empty())
            .map_or_else(|| format!("allow[{}]", self.index), str::to_string)
    }
}

/// One pattern field of `allow[index]`, or None when unset or unusable (the
/// problem noted).
fn parse_field<T>(
    problems: &mut Vec<String>,
    index: usize,
    field: &str,
    value: Option<&str>,
    parse: fn(&str) -> Result<T, String>,
) -> Option<T> {
    let value = value?;
    let parsed = if value.trim().is_empty() { Err("empty".to_string()) } else { parse(value) };
    match parsed {
        Ok(pattern) => Some(pattern),
        Err(problem) => {
            problems.push(format!("allow[{index}].{field}: {problem}"));
            None
        }
    }
}

/// Pane `index`'s role and name, for `role` / `user`.
fn pane_identity<'s>(index: usize, ctx: &'s StepContext, spec: &'s Spec) -> Option<(Option<&'s str>, &'s str)> {
    if spec.users.is_empty() {
        ctx.panes.get(index).map(|pane| (pane.role.as_deref(), pane.label.as_str()))
    } else {
        spec.users.get(index).map(|user| (user.role.as_deref(), user.name.as_str()))
    }
}

fn same_text(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

fn detail_str<'f>(finding: &'f Finding, field: &str) -> Option<&'f str> {
    finding.detail.get(field).and_then(serde_json::Value::as_str)
}

fn controls_finding_matches(finding: &Finding, prefix: &str, pattern: &ControlPattern) -> bool {
    let key = finding.key.strip_prefix("baseline:").unwrap_or(finding.key.as_str());
    key.starts_with(prefix)
        && match (detail_str(finding, "role"), detail_str(finding, "name")) {
            (Some(role), Some(name)) => pattern.matches(role, name),
            _ => false,
        }
}

fn api_finding_matches(finding: &Finding, pattern: &ApiPattern) -> bool {
    finding.check == Check::Api
        && match (detail_str(finding, "method"), detail_str(finding, "template")) {
            (Some(method), Some(template)) => {
                pattern.matches(method, detail_str(finding, "path").unwrap_or_default(), template)
            }
            _ => false,
        }
}

/// A missing or null status (the call failed, or never happened in this
/// pane) is no listed status.
fn status_is_one_of(finding: &Finding, statuses: &[u16]) -> bool {
    let status = finding.detail.get("status").and_then(serde_json::Value::as_u64);
    finding.check == Check::Api && status.is_some_and(|status| statuses.iter().any(|&listed| u64::from(listed) == status))
}

fn region_is(finding: &Finding, region: &str) -> bool {
    finding.check == Check::Values && detail_str(finding, "region").is_some_and(|name| same_text(name, region))
}

fn route_finding_matches(finding: &Finding, pattern: &PathPattern) -> bool {
    finding.check == Check::Route
        && pattern.matches(
            detail_str(finding, "path").unwrap_or_default(),
            detail_str(finding, "template").unwrap_or_default(),
        )
}

#[cfg(test)]
mod ignore_tests {
    use super::*;

    #[test]
    fn requests_are_ignored_by_substring_or_regex() {
        let spec = Spec { ignore_requests: vec!["/socket.io/".into(), "/^\\/api\\/telemetry/".into()], ..Spec::default() };
        assert!(ignores_request(&spec, "/socket.io/?EIO=4", "/socket.io"));
        assert!(ignores_request(&spec, "/api/telemetry/batch", "/api/telemetry/batch"));
        assert!(!ignores_request(&spec, "/api/devices", "/api/devices"));
        assert!(!ignores_request(&Spec::default(), "/anything", "/anything"));
    }

    #[test]
    fn literals_are_only_regexes_between_slashes() {
        assert!(as_regex("/a.b/").is_some());
        assert!(as_regex("a.b").is_none());
        assert!(as_regex("//").is_none());
        assert!(matches!(as_regex("/(unclosed/"), Some(Err(_))));
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::*;
    use crate::browser::compare::model::{Against, PaneInfo, SpecUser, VisualSpec};

    fn finding(check: Check, severity: Severity, panes: &[usize], key: &str, detail: Value) -> Finding {
        Finding {
            check,
            severity,
            panes: panes.to_vec(),
            against: Against::Panes,
            message: String::new(),
            key: key.to_string(),
            detail,
            allowed_by: None,
        }
    }

    /// `kind` is `lacks` or `extra`, keyed and detailed as checks.rs words them.
    fn control(kind: &str, pane: usize, role: &str, name: &str) -> Finding {
        finding(
            Check::Controls,
            Severity::Fail,
            &[pane],
            &format!("controls:{kind}:{role}:{}", name_key(name)),
            json!({"role": role, "name": name, "reference_count": 1, "count": 0, "state": [], "reference_state": []}),
        )
    }

    fn api_call(pane: usize, kind: &str, method: &str, path: &str, status: Option<u16>) -> Finding {
        let template = path_template(path);
        finding(
            Check::Api,
            Severity::Fail,
            &[pane],
            &format!("api:{kind}:{method} {template}"),
            json!({"method": method, "template": template, "path": path, "status": status, "reference_status": 200, "error": null}),
        )
    }

    /// A pane on `path` where the reference is on `/devices`.
    fn route_to(pane: usize, path: &str) -> Finding {
        let template = path_template(path);
        let detail = json!({"path": path, "template": template, "reference_path": "/devices"});
        finding(Check::Route, Severity::Fail, &[pane], &format!("route:{template}"), detail)
    }

    fn title(pane: usize) -> Finding {
        finding(Check::Title, Severity::Info, &[pane], "title", json!({}))
    }

    fn against_baseline(mut finding: Finding) -> Finding {
        finding.key = format!("baseline:{}", finding.key);
        finding.against = Against::Baseline;
        finding
    }

    fn user(name: &str, role: Option<&str>) -> SpecUser {
        SpecUser { name: name.to_string(), fixture: None, role: role.map(str::to_string) }
    }

    fn pane(index: usize, label: &str, role: Option<&str>) -> PaneInfo {
        PaneInfo {
            index,
            label: label.to_string(),
            role: role.map(str::to_string),
            tab: index,
            jar: None,
            fixture: None,
            start_url: String::new(),
        }
    }

    fn allow(allowance: Value) -> Allowance {
        serde_json::from_value(allowance).expect("an allowance")
    }

    /// alice (admin), bob (viewer), carol (Viewer), as the spec's users.
    fn team(allow: Vec<Allowance>) -> Spec {
        Spec {
            users: vec![user("alice", Some("admin")), user("bob", Some("viewer")), user("carol", Some("Viewer"))],
            allow,
            ..Spec::default()
        }
    }

    /// Each finding's `allowed_by` once the spec's allowances are applied.
    fn judged(findings: &[Finding], ctx: &StepContext, spec: &Spec) -> Vec<Option<String>> {
        let mut findings = findings.to_vec();
        apply_allowances(&mut findings, ctx, spec);
        findings.into_iter().map(|finding| finding.allowed_by).collect()
    }

    fn by(label: &str) -> Option<String> {
        Some(label.to_string())
    }

    fn refused(json: &str) -> String {
        parse_spec(json).expect_err("the spec should be refused")
    }

    // --- parse_spec and validate ---

    #[test]
    fn a_spec_using_every_field_parses() {
        let spec = parse_spec(
            r##"{
                "name": "roles",
                "url": "https://app.example.com/devices",
                "users": [{"name": "alice", "role": "admin"}, {"name": "bob", "fixture": "bob-staging", "role": "viewer"}],
                "masks": [".avatar", "time"],
                "regions": [{"name": "org", "selector": "#org-name", "expect": "differ"}, {"name": "total", "selector": ".total"}],
                "allow": [
                    {"id": "viewer-no-delete", "why": "viewers can't delete", "role": "viewer", "lacks": "button:/^delete/"},
                    {"user": "bob", "api": "DELETE /api/devices/42", "status": [403]},
                    {"check": "title"},
                    {"region": "org", "role": "viewer", "extra": "*:Beta"},
                    {"route": "/settings/:id", "key": "/^route:/"}
                ],
                "ignore_requests": ["/socket.io/", "/^\\/api\\/telemetry/"],
                "visual": {"tolerance": 0.05, "threshold": 0.2, "cross_pane": true},
                "settle": {"quiet_ms": 300, "timeout_ms": 5000}
            }"##,
        )
        .expect("a valid spec");
        assert_eq!(spec.users[1].fixture.as_deref(), Some("bob-staging"));
        assert_eq!(spec.allow[1].status, Some(vec![403]));
        assert_eq!(spec.allow[2].check, Some(Check::Title));
        assert_eq!(spec.settle.timeout_ms, 5000);
        assert!(spec.visual.cross_pane);
        assert_eq!(parse_spec("{}"), Ok(Spec::default()));
    }

    #[test]
    fn broken_json_and_unknown_fields_are_refused_saying_where() {
        assert!(refused("{").contains("line 1"));
        assert!(refused(r#"{"maks": []}"#).contains("unknown field `maks`"));
        let nested = refused("{\"allow\": [\n  {\"lacsk\": \"button:Delete\"}\n]}");
        assert!(nested.contains("unknown field `lacsk`") && nested.contains("line 2"), "{nested}");
        assert!(refused(r#"{"allow": [{"check": "colour"}]}"#).contains("unknown variant `colour`"));
        let wrong_type = refused("{\n  \"settle\": {\"quiet_ms\": \"slow\"}\n}");
        assert!(wrong_type.contains("invalid type") && wrong_type.contains("line 2"), "{wrong_type}");
    }

    #[test]
    fn arrays_where_objects_belong_are_refused() {
        assert_eq!(refused("[]"), "expected an object, got an array");
        assert_eq!(
            refused(r#"{"visual": [0.5], "settle": []}"#),
            "visual: expected an object, got an array; settle: expected an object, got an array"
        );
        assert_eq!(
            refused(r#"{"users": [{"name": "alice"}, ["bob"]], "regions": [[]], "allow": [{"check": "title"}, ["x", "why", "viewer"]]}"#),
            "users[1]: expected an object, got an array; regions[0]: expected an object, got an array; \
             allow[1]: expected an object, got an array"
        );
        assert!(refused("null").contains("invalid type: null"));
        assert!(parse_spec(r#"{"masks": [".a"], "ignore_requests": [], "allow": [{"api": "GET /x", "status": [403]}]}"#).is_ok());
    }

    #[test]
    fn a_byte_order_mark_before_the_json_is_skipped() {
        assert_eq!(parse_spec("\u{FEFF}{}"), Ok(Spec::default()));
        assert_eq!(parse_spec("\u{FEFF}{\"name\": \"roles\"}").map(|spec| spec.name), Ok(Some("roles".to_string())));
    }

    #[test]
    fn a_spec_has_at_most_three_users() {
        let users = |count: usize| {
            let users: Vec<String> = (0..count).map(|i| format!(r#"{{"name": "user{i}"}}"#)).collect();
            format!(r#"{{"users": [{}]}}"#, users.join(", "))
        };
        assert!(parse_spec(&users(3)).is_ok());
        assert_eq!(refused(&users(4)), "users: at most 3, got 4");
    }

    #[test]
    fn user_names_are_required_and_unique_ignoring_case() {
        assert!(parse_spec(r#"{"users": [{"name": "alice"}, {"name": "alicia"}]}"#).is_ok());
        assert_eq!(refused(r#"{"users": [{"name": "alice"}, {"role": "viewer"}]}"#), "users[1].name: empty");
        assert_eq!(refused(r#"{"users": [{"name": "  "}]}"#), "users[0].name: empty");
        assert_eq!(
            refused(r#"{"users": [{"name": "Alice"}, {"name": "bob"}, {"name": "alice"}]}"#),
            r#"users[2].name: "alice" repeats users[0].name"#
        );
    }

    #[test]
    fn regions_need_a_unique_name_and_a_selector() {
        assert!(parse_spec(r##"{"regions": [{"name": "org", "selector": "#org"}, {"name": "total", "selector": ".total"}]}"##).is_ok());
        assert_eq!(refused(r##"{"regions": [{"selector": "#org"}]}"##), "regions[0].name: empty");
        assert_eq!(
            refused(r##"{"regions": [{"name": "org", "selector": "#a"}, {"name": "ORG", "selector": "#b"}]}"##),
            r#"regions[1].name: "ORG" repeats regions[0].name"#
        );
        assert_eq!(refused(r#"{"regions": [{"name": "org", "selector": " "}]}"#), "regions[0].selector: empty");
    }

    #[test]
    fn masks_must_not_be_empty() {
        assert!(parse_spec(r#"{"masks": [".avatar", "header time"]}"#).is_ok());
        assert_eq!(refused(r#"{"masks": [".avatar", ""]}"#), "masks[1]: empty");
    }

    #[test]
    fn visual_tolerance_and_threshold_are_fractions() {
        assert!(parse_spec(r#"{"visual": {"tolerance": 0, "threshold": 1}}"#).is_ok());
        assert_eq!(refused(r#"{"visual": {"tolerance": 1.5}}"#), "visual.tolerance: 1.5 is outside 0-1");
        assert_eq!(refused(r#"{"visual": {"threshold": -0.1}}"#), "visual.threshold: -0.1 is outside 0-1");
        let spec = Spec { visual: VisualSpec { tolerance: f64::NAN, ..VisualSpec::default() }, ..Spec::default() };
        assert_eq!(validate(&spec), Err("visual.tolerance: NaN is outside 0-1".to_string()));
    }

    #[test]
    fn settle_times_stay_within_their_ranges() {
        assert!(parse_spec(r#"{"settle": {"quiet_ms": 100, "timeout_ms": 1000}}"#).is_ok());
        assert!(parse_spec(r#"{"settle": {"quiet_ms": 10000, "timeout_ms": 120000}}"#).is_ok());
        assert_eq!(refused(r#"{"settle": {"quiet_ms": 99}}"#), "settle.quiet_ms: 99 is outside 100-10000");
        assert_eq!(
            refused(r#"{"settle": {"quiet_ms": 10001, "timeout_ms": 20000}}"#),
            "settle.quiet_ms: 10001 is outside 100-10000"
        );
        assert_eq!(refused(r#"{"settle": {"timeout_ms": 999}}"#), "settle.timeout_ms: 999 is outside 1000-120000");
        assert_eq!(refused(r#"{"settle": {"timeout_ms": 120001}}"#), "settle.timeout_ms: 120001 is outside 1000-120000");
    }

    #[test]
    fn the_settle_timeout_must_be_above_the_quiet_time() {
        assert!(parse_spec(r#"{"settle": {"quiet_ms": 5000, "timeout_ms": 5001}}"#).is_ok());
        assert_eq!(
            refused(r#"{"settle": {"quiet_ms": 5000, "timeout_ms": 5000}}"#),
            "settle.timeout_ms: 5000 must be above settle.quiet_ms (5000)"
        );
        assert_eq!(
            refused(r#"{"settle": {"quiet_ms": 8000, "timeout_ms": 2000}}"#),
            "settle.timeout_ms: 2000 must be above settle.quiet_ms (8000)"
        );
    }

    #[test]
    fn an_allowance_must_set_something_besides_id_and_why() {
        assert_eq!(refused(r#"{"allow": [{"id": "x", "why": "because"}]}"#), "allow[0]: sets nothing besides id and why");
        assert_eq!(refused(r#"{"allow": [{"check": "title"}, {}]}"#), "allow[1]: sets nothing besides id and why");
        for field in [
            r#""role": "viewer""#,
            r#""user": "bob""#,
            r#""check": "api""#,
            r#""lacks": "button:Delete""#,
            r#""extra": "*:/beta/""#,
            r#""api": "GET /x""#,
            r#""status": [403]"#,
            r#""region": "org""#,
            r#""route": "/x""#,
            r#""key": "title""#,
        ] {
            assert!(parse_spec(&format!(r#"{{"allow": [{{"id": "x", {field}}}]}}"#)).is_ok(), "{field}");
        }
    }

    #[test]
    fn every_regex_must_compile_and_the_error_names_its_field() {
        assert_eq!(refused(r#"{"ignore_requests": ["/(poll/"]}"#), "ignore_requests[0]: bad regex /(poll/: unclosed group");
        assert_eq!(
            refused(r#"{"allow": [{"check": "title"}, {"role": "viewer", "lacks": "button:/(x/"}]}"#),
            "allow[1].lacks: bad regex /(x/: unclosed group"
        );
        for (field, value) in [("extra", "*:/[a-/"), ("api", "GET /(x/"), ("api", "/(x/"), ("route", "/(x/"), ("key", "/(x/")] {
            let message = refused(&format!(r#"{{"allow": [{{"{field}": "{value}"}}]}}"#));
            assert!(message.starts_with(&format!("allow[0].{field}: bad regex /")), "{message}");
            assert!(!message.contains('\n'), "{message}");
        }
        let too_big = refused(r#"{"allow": [{"key": "/(?:\\w{1000}){1000}/"}]}"#);
        assert!(too_big.starts_with("allow[0].key: bad regex /") && too_big.contains("size limit"), "{too_big}");
        assert!(!too_big.contains('\n'), "{too_big}");
    }

    #[test]
    fn allowance_fields_that_could_never_match_are_refused() {
        let refused_allowance = |allowance: &str| refused(&format!(r#"{{"allow": [{allowance}]}}"#));
        assert_eq!(refused_allowance(r#"{"lacks": "Delete"}"#), "allow[0].lacks: expected role:name, role:/regex/ or *:name");
        assert_eq!(refused_allowance(r#"{"extra": ":Beta"}"#), "allow[0].extra: expected role:name, role:/regex/ or *:name");
        assert_eq!(refused_allowance(r#"{"api": "GET"}"#), "allow[0].api: expected METHOD /path, * /path or /path");
        assert_eq!(refused_allowance(r#"{"lacks": ""}"#), "allow[0].lacks: empty");
        assert_eq!(refused_allowance(r#"{"route": " "}"#), "allow[0].route: empty");
        assert_eq!(refused_allowance(r#"{"key": ""}"#), "allow[0].key: empty");
        assert_eq!(refused_allowance(r#"{"role": "", "check": "title"}"#), "allow[0].role: empty");
        assert_eq!(refused_allowance(r#"{"user": " ", "check": "title"}"#), "allow[0].user: empty");
        assert_eq!(refused_allowance(r#"{"region": ""}"#), "allow[0].region: empty");
        assert_eq!(refused_allowance(r#"{"api": "GET /x", "status": []}"#), "allow[0].status: empty");
        assert!(parse_spec(r#"{"allow": [{"lacks": "button:"}]}"#).is_ok(), "an unnamed control");
    }

    #[test]
    fn literal_paths_and_methods_no_call_could_have_are_refused() {
        let refused_allowance = |allowance: &str| refused(&format!(r#"{{"allow": [{allowance}]}}"#));
        let url = refused_allowance(r#"{"api": "GET https://api.example.com/devices?token=s3cret"}"#);
        assert_eq!(url, "allow[0].api: a URL; give its path (/devices)", "and the token isn't repeated");
        assert_eq!(refused_allowance(r#"{"route": "https://app.example.com"}"#), "allow[0].route: a URL; give its path (/)");
        assert_eq!(
            refused_allowance(r#"{"api": "GET,POST /x"}"#),
            "allow[0].api: GET,POST is not a method; expected METHOD /path, * /path or /path"
        );
        assert_eq!(refused_allowance(r#"{"api": "G E T /x"}"#), r#"allow[0].api: "E T /x": a path has no spaces"#);
        assert_eq!(
            refused_allowance(r#"{"api": "GET /api/devices/{id}/audit"}"#),
            "allow[0].api: /api/devices/{id}/audit: an id is written :id, not in braces"
        );
        assert_eq!(refused_allowance(r#"{"route": "*"}"#), "allow[0].route: *: * is no wildcard here; use :id for an id, or a /regex/");
        assert_eq!(
            refused_allowance(r#"{"api": "GET /api/devices/*"}"#),
            "allow[0].api: /api/devices/*: * is no wildcard here; use :id for an id, or a /regex/"
        );
        let fine = r#"{"allow": [{"api": "get api/devices"}, {"route": "/proxy/https://example.com"}, {"route": "/.*settings/"}]}"#;
        assert!(parse_spec(fine).is_ok(), "{fine}");
    }

    #[test]
    fn every_problem_is_reported_at_once() {
        assert_eq!(
            refused(r#"{"users": [{"name": ""}], "masks": [""], "allow": [{"why": "x"}, {"lacks": "button:/(x/"}]}"#),
            "users[0].name: empty; masks[0]: empty; allow[0]: sets nothing besides id and why; \
             allow[1].lacks: bad regex /(x/: unclosed group"
        );
    }

    #[test]
    fn validate_checks_a_spec_built_in_code() {
        assert_eq!(validate(&Spec::default()), Ok(()));
        let mut spec = Spec { users: vec![user("alice", None), user("ALICE", None)], ..Spec::default() };
        assert_eq!(validate(&spec), Err(r#"users[1].name: "ALICE" repeats users[0].name"#.to_string()));
        spec.users[1].name = "bob".into();
        assert_eq!(validate(&spec), Ok(()));
    }

    // --- the pattern matchers ---

    #[test]
    fn control_patterns_compare_names_by_their_key() {
        assert!(control_pattern_matches("button:Delete device", "button", "Delete device"));
        assert!(control_pattern_matches("button:  delete   DEVICE ", "button", "Delete device"));
        assert!(control_pattern_matches("link:Devices (3)", "link", "Devices (12)"), "digits as #");
        assert!(control_pattern_matches("Button:Save", "button", "Save"), "roles ignore case");
        assert!(control_pattern_matches("*:Save", "menuitem", "Save"));
        assert!(!control_pattern_matches("link:Save", "button", "Save"));
        assert!(!control_pattern_matches("button:Save", "button", "Save draft"), "the whole name");
        assert!(control_pattern_matches("button:Save: draft", "button", "Save: draft"), "names may hold colons");
        assert!(control_pattern_matches("button:", "button", ""), "an unnamed control");
        assert!(!control_pattern_matches("button:", "button", "Save"));
    }

    #[test]
    fn control_name_regexes_search_the_raw_name_ignoring_case() {
        assert!(control_pattern_matches("button:/^delete/", "button", "DELETE device"));
        assert!(control_pattern_matches("*:/\\(12\\)/", "link", "Devices (12)"), "digits stay digits for a regex");
        assert!(!control_pattern_matches("*:/#/", "link", "Devices (12)"));
        assert!(control_pattern_matches("tab: /beta/ ", "tab", "Try the Beta"), "spaces around the parts");
        assert!(!control_pattern_matches("tab:/beta/", "button", "Beta"));
    }

    #[test]
    fn malformed_patterns_match_nothing() {
        for pattern in ["Delete", ":Delete", "", "  ", "button:/(x/"] {
            assert!(!control_pattern_matches(pattern, "button", "Delete"), "{pattern:?}");
        }
        for pattern in ["", "GET", "GET /(x/", "/(x/"] {
            assert!(!api_pattern_matches(pattern, "GET", "/x", "/x"), "{pattern:?}");
        }
        for pattern in ["", " ", "/(x/"] {
            assert!(!path_pattern_matches(pattern, "/", "/"), "{pattern:?}");
        }
        for pattern in ["/a b", "/a/*"] {
            assert!(!path_pattern_matches(pattern, pattern, pattern), "even against itself: {pattern:?}");
        }
        assert!(!api_pattern_matches("GET|POST /x", "GET", "/x", "/x"));
    }

    #[test]
    fn api_patterns_compare_the_method_and_the_template() {
        let delete = |pattern: &str| api_pattern_matches(pattern, "DELETE", "/api/devices/7", "/api/devices/:id");
        assert!(delete("DELETE /api/devices/42"), "the pattern's path is templated too");
        assert!(delete("delete /api/devices/:id"), "methods ignore case");
        assert!(delete("* /api/devices/:id"));
        assert!(delete("/api/devices/:id"), "a bare path is any method");
        assert!(delete("DELETE    /api/devices/:id"));
        assert!(!delete("POST /api/devices/:id"));
        assert!(!delete("DELETE /api/devices"), "whole templates, not prefixes");
    }

    #[test]
    fn api_regexes_try_the_path_and_the_template_ignoring_case() {
        let get = |pattern: &str| api_pattern_matches(pattern, "GET", "/api/devices/7", "/api/devices/:id");
        assert!(get("GET /^\\/api\\/devices\\/7$/"), "the path");
        assert!(get("* /:id$/"), "the template");
        assert!(get("/\\/API\\//"), "a bare regex, ignoring case");
        assert!(!get("POST /:id$/"), "the method still counts");
        assert!(!get("GET /admin|users/"));
    }

    #[test]
    fn path_patterns_compare_templates_or_search_by_regex() {
        assert!(path_pattern_matches("/devices/42", "/devices/7", "/devices/:id"));
        assert!(path_pattern_matches("/orgs/9f1c2b3a-0d4e-4f5a-8b6c-7d8e9f0a1b2c/devices", "/orgs/12/devices", "/orgs/:id/devices"));
        assert!(path_pattern_matches("/devices/42", "/devices/7", ""), "a path whose template wasn't given");
        assert!(!path_pattern_matches("/devices", "/devices/7", "/devices/:id"));
        assert!(path_pattern_matches("/^\\/LOGIN/", "/login", "/login"), "regexes ignore case");
        assert!(path_pattern_matches("/\\/settings\\//", "/org/settings/profile", "/org/settings/profile"), "a regex searches");
        assert!(!path_pattern_matches("/", "", ""), "nothing recorded is not the root");
    }

    #[test]
    fn a_path_with_a_trailing_slash_is_that_path_not_a_search() {
        assert!(!path_pattern_matches("/settings/", "/org/settings/x", "/org/settings/x"));
        assert!(path_pattern_matches("/settings/", "/settings/", "/settings"));
        assert!(!api_pattern_matches("GET /api/devices/", "GET", "/v2/api/devices/7/perm", "/v2/api/devices/:id/perm"));
        assert!(!api_pattern_matches("GET /api/devices/", "GET", "/api/devices-admin/", "/api/devices-admin"));
        assert!(api_pattern_matches("GET /api/devices/", "GET", "/api/devices/", "/api/devices"));
        assert!(api_pattern_matches("/api/devices/42/", "DELETE", "/api/devices/7/", "/api/devices/:id"), "templated, any method");
        assert!(!path_pattern_matches("/socket.io/", "/x/socket.io/y", "/x/socket.io/y"), "a dot is no regex character");
        assert!(path_pattern_matches("/socket.io/", "/socket.io/", "/socket.io"));
        assert!(path_pattern_matches("/settings$/", "/org/settings", "/org/settings"), "with one, it's a regex");
    }

    // --- apply_allowances ---

    #[test]
    fn a_role_allowance_covers_only_panes_with_that_role() {
        let spec = team(vec![allow(json!({"role": "viewer", "lacks": "button:Delete device"}))]);
        let findings = [0, 1, 2].map(|pane| control("lacks", pane, "button", "Delete device"));
        assert_eq!(judged(&findings, &StepContext::default(), &spec), [None, by("allow[0]"), by("allow[0]")]);
    }

    #[test]
    fn a_user_allowance_selects_panes_by_name_ignoring_case() {
        let spec = team(vec![allow(json!({"user": "BOB", "check": "controls"}))]);
        let findings = [control("lacks", 1, "button", "Delete"), control("lacks", 2, "button", "Delete")];
        assert_eq!(judged(&findings, &StepContext::default(), &spec), [by("allow[0]"), None]);
    }

    #[test]
    fn a_role_alone_covers_every_check_on_panes_of_that_role() {
        let spec = team(vec![allow(json!({"role": "viewer"}))]);
        let findings = [
            control("lacks", 1, "button", "Delete"),
            api_call(2, "status", "GET", "/api/audit", Some(403)),
            route_to(2, "/login"),
            finding(Check::Visual, Severity::Fail, &[1, 2], "visual", json!({})),
            control("lacks", 0, "button", "Delete"),
            finding(Check::Console, Severity::Fail, &[0, 1], "console:boom", json!({})),
        ];
        assert_eq!(
            judged(&findings, &StepContext::default(), &spec),
            [by("allow[0]"), by("allow[0]"), by("allow[0]"), by("allow[0]"), None, None]
        );
    }

    #[test]
    fn a_user_alone_covers_every_check_on_that_users_pane() {
        let spec = team(vec![allow(json!({"user": "bob"}))]);
        let findings = [
            control("extra", 1, "tab", "Beta"),
            api_call(1, "missing", "GET", "/api/export", None),
            route_to(1, "/login"),
            route_to(2, "/login"),
            finding(Check::Visual, Severity::Fail, &[1, 2], "visual", json!({})),
        ];
        assert_eq!(
            judged(&findings, &StepContext::default(), &spec),
            [by("allow[0]"), by("allow[0]"), by("allow[0]"), None, None]
        );
    }

    #[test]
    fn without_spec_users_panes_are_known_by_their_run_role_and_label() {
        let ctx = StepContext { panes: vec![pane(0, "admin-jar", Some("admin")), pane(1, "Pane 2", None)], leader: 0 };
        let spec = Spec {
            allow: vec![allow(json!({"role": "ADMIN", "check": "title"})), allow(json!({"user": "pane 2", "check": "title"}))],
            ..Spec::default()
        };
        assert_eq!(judged(&[title(0), title(1), title(2)], &ctx, &spec), [by("allow[0]"), by("allow[1]"), None]);
    }

    #[test]
    fn spec_users_come_before_the_run_panes() {
        let ctx = StepContext { panes: vec![pane(0, "alice", Some("viewer")), pane(1, "bob", Some("admin"))], leader: 0 };
        let spec = Spec {
            users: vec![user("alice", Some("admin")), user("bob", Some("viewer"))],
            allow: vec![allow(json!({"role": "viewer", "check": "title"}))],
            ..Spec::default()
        };
        assert_eq!(judged(&[title(0), title(1)], &ctx, &spec), [None, by("allow[0]")]);
    }

    #[test]
    fn a_pane_past_the_spec_users_has_no_role_or_name() {
        let ctx = StepContext {
            panes: vec![pane(0, "alice", Some("viewer")), pane(1, "bob", Some("viewer")), pane(2, "carol", Some("viewer"))],
            leader: 0,
        };
        let spec = Spec {
            users: vec![user("alice", Some("viewer")), user("bob", Some("viewer"))],
            allow: vec![allow(json!({"role": "viewer", "check": "title"})), allow(json!({"user": "carol", "check": "title"}))],
            ..Spec::default()
        };
        assert_eq!(judged(&[title(1), title(2)], &ctx, &spec), [by("allow[0]"), None]);
    }

    #[test]
    fn a_finding_on_panes_partly_outside_the_selection_is_not_allowed() {
        let spec = team(vec![allow(json!({"role": "viewer", "check": "console"}))]);
        let console = |panes: &[usize]| {
            finding(Check::Console, Severity::Warn, panes, "console:all:boom", json!({"kind": "console", "text": "boom"}))
        };
        let findings = [console(&[1, 2]), console(&[0, 1, 2]), console(&[1, 3])];
        assert_eq!(judged(&findings, &StepContext::default(), &spec), [by("allow[0]"), None, None]);
    }

    #[test]
    fn a_finding_without_panes_belongs_to_no_role_or_user() {
        let spec = team(vec![
            allow(json!({"role": "viewer", "check": "title"})),
            allow(json!({"user": "bob", "check": "title"})),
            allow(json!({"id": "any pane", "check": "title"})),
        ]);
        let paneless = finding(Check::Title, Severity::Info, &[], "title", json!({}));
        assert_eq!(judged(&[paneless], &StepContext::default(), &spec), [by("any pane")]);
    }

    #[test]
    fn a_check_allowance_covers_that_check_in_any_pane_and_against_the_baseline() {
        let spec = team(vec![allow(json!({"check": "visual"}))]);
        let visual = finding(Check::Visual, Severity::Fail, &[0], "visual", json!({"fraction": 0.2}));
        let findings = [visual.clone(), against_baseline(visual), title(1)];
        assert_eq!(judged(&findings, &StepContext::default(), &spec), [by("allow[0]"), by("allow[0]"), None]);
    }

    #[test]
    fn lacks_and_extra_each_cover_their_own_direction_also_against_the_baseline() {
        let spec = team(vec![
            allow(json!({"id": "gone", "lacks": "button:Export"})),
            allow(json!({"id": "new", "extra": "*:/^beta/"})),
        ]);
        let state = json!({"role": "button", "name": "Export"});
        let findings = [
            control("lacks", 1, "button", "Export"),
            against_baseline(control("lacks", 1, "button", "Export")),
            control("extra", 1, "button", "Export"),
            control("extra", 2, "tab", "Beta features"),
            against_baseline(control("extra", 2, "tab", "Beta features")),
            control("lacks", 2, "tab", "Beta features"),
            finding(Check::Controls, Severity::Warn, &[1], "controls:state:button:export", state),
        ];
        assert_eq!(
            judged(&findings, &StepContext::default(), &spec),
            [by("gone"), by("gone"), None, by("new"), by("new"), None, None]
        );
    }

    #[test]
    fn a_controls_finding_without_its_role_and_name_is_not_matched() {
        let spec = team(vec![allow(json!({"lacks": "*:/.*/"}))]);
        let bare = finding(Check::Controls, Severity::Fail, &[1], "controls:lacks:button:export", json!({"role": "button"}));
        assert_eq!(judged(&[bare], &StepContext::default(), &spec), [None]);
    }

    #[test]
    fn api_allowances_match_method_and_template_and_any_listed_status() {
        let spec = team(vec![
            allow(json!({"id": "delete", "api": "DELETE /api/devices/:id", "status": [403, 404]})),
            allow(json!({"id": "export", "api": "GET /api/export"})),
        ]);
        let findings = [
            api_call(1, "status", "DELETE", "/api/devices/7", Some(404)),
            against_baseline(api_call(1, "status", "DELETE", "/api/devices/7", Some(403))),
            api_call(1, "5xx", "DELETE", "/api/devices/7", Some(500)),
            api_call(1, "failed", "DELETE", "/api/devices/7", None),
            api_call(1, "status", "POST", "/api/devices/7", Some(403)),
            api_call(1, "missing", "GET", "/api/export", None),
            api_call(2, "status", "GET", "/api/export", Some(500)),
        ];
        assert_eq!(
            judged(&findings, &StepContext::default(), &spec),
            [by("delete"), by("delete"), None, None, None, by("export"), by("export")]
        );
    }

    #[test]
    fn a_status_list_alone_covers_api_findings_with_those_statuses() {
        let spec = team(vec![allow(json!({"role": "viewer", "status": [403]}))]);
        let findings = [
            api_call(1, "status", "GET", "/a", Some(403)),
            api_call(2, "status", "POST", "/b/7", Some(403)),
            api_call(1, "status", "GET", "/a", Some(401)),
            api_call(1, "failed", "GET", "/a", None),
            api_call(0, "status", "GET", "/a", Some(403)),
            finding(Check::Values, Severity::Fail, &[1], "values:org", json!({"region": "org", "status": 403})),
        ];
        assert_eq!(
            judged(&findings, &StepContext::default(), &spec),
            [by("allow[0]"), by("allow[0]"), None, None, None, None]
        );
    }

    #[test]
    fn region_allowances_cover_values_findings_for_that_region() {
        let spec = team(vec![allow(json!({"region": "Org name"}))]);
        let values = |key: &str, region: &str| {
            finding(Check::Values, Severity::Fail, &[1], key, json!({"region": region, "text": "Acme", "reference_text": "Globex"}))
        };
        let findings = [
            values("values:org name", "Org name"),
            values("values:org name:missing", "org name"),
            values("values:total", "Total"),
            finding(Check::Controls, Severity::Fail, &[1], "controls:lacks:x:y", json!({"region": "Org name"})),
        ];
        assert_eq!(judged(&findings, &StepContext::default(), &spec), [by("allow[0]"), by("allow[0]"), None, None]);
    }

    #[test]
    fn route_allowances_cover_route_findings_on_that_path() {
        let spec = team(vec![
            allow(json!({"id": "upsell", "route": "/upgrade/42"})),
            allow(json!({"id": "login", "route": "/^\\/LOGIN/"})),
        ]);
        let call = json!({"method": "GET", "path": "/upgrade/7", "template": "/upgrade/:id"});
        let findings = [
            route_to(1, "/upgrade/7"),
            route_to(1, "/login"),
            route_to(1, "/devices/7"),
            finding(Check::Api, Severity::Warn, &[1], "api:extra:GET /upgrade/:id", call),
        ];
        assert_eq!(judged(&findings, &StepContext::default(), &spec), [by("upsell"), by("login"), None, None]);
    }

    #[test]
    fn a_trailing_slash_api_or_route_allowance_covers_that_endpoint_only() {
        let spec = team(vec![
            allow(json!({"id": "devices", "role": "viewer", "api": "GET /api/devices/", "status": [403]})),
            allow(json!({"id": "settings", "role": "viewer", "route": "/settings/"})),
        ]);
        let findings = [
            api_call(1, "status", "GET", "/api/devices/", Some(403)),
            api_call(1, "status", "GET", "/v2/api/devices/7/permissions", Some(403)),
            api_call(1, "status", "GET", "/api/devices-admin/", Some(403)),
            route_to(1, "/settings/"),
            route_to(1, "/org/settings/billing"),
        ];
        assert_eq!(judged(&findings, &StepContext::default(), &spec), [by("devices"), None, None, by("settings"), None]);
    }

    #[test]
    fn key_allowances_match_the_exact_key_or_a_regex() {
        let spec = team(vec![
            allow(json!({"id": "exact", "key": " dialogs:confirm "})),
            allow(json!({"id": "cased", "key": "Dialogs:Alert"})),
            allow(json!({"id": "regex", "key": "/^console:.*websocket/"})),
        ]);
        let findings = [
            finding(Check::Dialogs, Severity::Warn, &[1], "dialogs:confirm", json!({})),
            finding(Check::Dialogs, Severity::Warn, &[1], "baseline:dialogs:confirm", json!({})),
            finding(Check::Dialogs, Severity::Warn, &[1], "dialogs:alert", json!({})),
            finding(Check::Console, Severity::Fail, &[1], "console:WebSocket closed <n>", json!({})),
            finding(Check::Console, Severity::Fail, &[1], "baseline:console:websocket closed", json!({})),
        ];
        assert_eq!(judged(&findings, &StepContext::default(), &spec), [by("exact"), None, None, by("regex"), None]);
    }

    #[test]
    fn every_field_an_allowance_sets_must_match() {
        let spec = team(vec![allow(json!({
            "id": "all", "role": "viewer", "check": "controls", "lacks": "button:/delete/", "key": "/^controls:/"
        }))]);
        let delete = control("lacks", 1, "button", "Delete device");
        let findings = [
            delete.clone(),
            control("lacks", 0, "button", "Delete device"),
            control("lacks", 1, "link", "Delete device"),
            control("extra", 1, "button", "Delete device"),
            Finding { check: Check::Visual, ..delete.clone() },
            against_baseline(delete),
        ];
        assert_eq!(judged(&findings, &StepContext::default(), &spec), [by("all"), None, None, None, None, None]);
    }

    #[test]
    fn allowed_by_names_the_first_matching_allowance_by_id_then_why_then_position() {
        let spec = team(vec![
            allow(json!({"user": "alice", "check": "title", "id": "admin-title", "why": "names in titles"})),
            allow(json!({"user": "bob", "check": "title", "why": "bob's name is in the title"})),
            allow(json!({"user": "carol", "check": "title", "id": " ", "why": ""})),
            allow(json!({"check": "title", "id": "fallback"})),
        ]);
        assert_eq!(
            judged(&[title(0), title(1), title(2)], &StepContext::default(), &spec),
            [by("admin-title"), by("bob's name is in the title"), by("allow[2]")]
        );
    }

    #[test]
    fn a_finding_no_allowance_covers_loses_a_label_an_earlier_spec_gave_it() {
        let spec = team(vec![allow(json!({"check": "title"}))]);
        let unmatched = control("lacks", 1, "button", "Delete");
        let mut findings = vec![unmatched.clone(), Finding { allowed_by: by("old spec"), ..unmatched }, title(1)];
        apply_allowances(&mut findings, &StepContext::default(), &spec);
        let labels: Vec<Option<String>> = findings.iter().map(|finding| finding.allowed_by.clone()).collect();
        assert_eq!(labels, [None, None, by("allow[0]")]);
        assert_eq!(verdict(&findings), Verdict::Unexpected);
    }

    #[test]
    fn settle_errors_are_never_allowed() {
        let spec = team(vec![allow(json!({"check": "settle"})), allow(json!({"key": "/settle/"}))]);
        let error = finding(Check::Settle, Severity::Fail, &[1], "settle:error", json!({}));
        let findings = [
            error.clone(),
            against_baseline(error.clone()),
            Finding { allowed_by: by("stale"), ..error },
            finding(Check::Settle, Severity::Warn, &[1], "settle:timeout", json!({})),
        ];
        assert_eq!(judged(&findings, &StepContext::default(), &spec), [None, None, None, by("allow[0]")]);
    }

    #[test]
    fn an_allowance_that_could_never_match_matches_nothing_in_an_unvalidated_spec() {
        let spec = team(vec![
            Allowance { id: Some("blank".into()), ..Allowance::default() },
            Allowance { lacks: Some("button:/(x/".into()), ..Allowance::default() },
            Allowance { check: Some(Check::Controls), key: Some(String::new()), ..Allowance::default() },
            Allowance { check: Some(Check::Controls), lacks: Some("Delete".into()), ..Allowance::default() },
        ]);
        assert!(validate(&spec).is_err());
        assert_eq!(judged(&[control("lacks", 1, "button", "Delete")], &StepContext::default(), &spec), [None]);
    }

    // --- verdict ---

    fn judged_finding(severity: Severity, allowed_by: Option<&str>) -> Finding {
        let lacks = finding(Check::Controls, severity, &[1], "controls:lacks:button:x", json!({}));
        Finding { allowed_by: allowed_by.map(str::to_string), ..lacks }
    }

    #[test]
    fn a_step_without_findings_is_the_same() {
        assert_eq!(verdict(&[]), Verdict::Same);
    }

    #[test]
    fn a_step_with_only_info_findings_is_expected() {
        assert_eq!(verdict(&[judged_finding(Severity::Info, None), title(0)]), Verdict::Expected);
    }

    #[test]
    fn a_step_whose_warn_and_fail_findings_are_all_allowed_is_expected() {
        let findings = [judged_finding(Severity::Warn, Some("a")), judged_finding(Severity::Fail, Some("b")), title(1)];
        assert_eq!(verdict(&findings), Verdict::Expected);
    }

    #[test]
    fn one_unallowed_warn_or_fail_finding_makes_the_step_unexpected() {
        assert_eq!(verdict(&[judged_finding(Severity::Warn, None)]), Verdict::Unexpected);
        assert_eq!(verdict(&[judged_finding(Severity::Fail, None)]), Verdict::Unexpected);
        assert_eq!(
            verdict(&[judged_finding(Severity::Fail, Some("a")), title(0), judged_finding(Severity::Warn, None)]),
            Verdict::Unexpected
        );
    }

    #[test]
    fn a_settle_error_makes_the_step_an_error_whatever_else_it_has() {
        let error = finding(Check::Settle, Severity::Fail, &[2], "settle:error", json!({}));
        assert_eq!(verdict(&[error.clone()]), Verdict::Error);
        assert_eq!(verdict(&[judged_finding(Severity::Fail, None), against_baseline(error.clone())]), Verdict::Error);
        assert_eq!(verdict(&[Finding { allowed_by: by("x"), severity: Severity::Info, ..error }]), Verdict::Error);
        let timeout = finding(Check::Settle, Severity::Warn, &[2], "settle:timeout", json!({}));
        assert_eq!(verdict(&[Finding { allowed_by: by("slow page"), ..timeout }]), Verdict::Expected);
    }

    #[test]
    fn a_viewer_lacking_delete_is_expected_but_an_admin_lacking_it_is_not() {
        let spec = parse_spec(
            r#"{
                "users": [{"name": "alice", "role": "admin"}, {"name": "bob", "role": "viewer"}],
                "allow": [{"id": "viewer-no-delete", "role": "viewer", "lacks": "button:Delete device"}]
            }"#,
        )
        .expect("a valid spec");
        let ctx = StepContext { panes: vec![pane(0, "alice", Some("admin")), pane(1, "bob", Some("viewer"))], leader: 0 };
        let mut viewer = vec![control("lacks", 1, "button", "Delete device")];
        apply_allowances(&mut viewer, &ctx, &spec);
        assert_eq!(viewer[0].allowed_by.as_deref(), Some("viewer-no-delete"));
        assert_eq!(verdict(&viewer), Verdict::Expected);
        let mut admin = vec![control("lacks", 0, "button", "Delete device")];
        apply_allowances(&mut admin, &StepContext { leader: 1, ..ctx }, &spec);
        assert_eq!(verdict(&admin), Verdict::Unexpected);
    }
}
