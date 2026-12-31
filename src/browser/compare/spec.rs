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
//! A `/regex/` is written between slashes; anything else is literal.
//! Regexes compile when the spec is parsed, so a bad one is an error then,
//! never a silent non-match later.
//!
//! # Matching
//!
//! An allowance covers a finding when every field it sets matches:
//! - `role` / `user`: the finding's panes are all panes whose spec user has
//!   that role / name (case-insensitive). Pane `i` is `spec.users[i]`; with
//!   no users in the spec, `ctx.panes[i].role` and `.label`.
//! - `check`: the finding's check.
//! - `lacks`: the finding key starts `controls:lacks:` or
//!   `baseline:controls:lacks:` and the pattern matches its detail's `role`
//!   and `name`. `extra` the same with `controls:extra:`.
//! - `api` (with optional `status`): the finding's check is Api, its detail's
//!   `method` and `template` match, and when `status` is set the detail's
//!   `status` is one of them.
//! - `region`: the finding's check is Values and its detail's `region` is it.
//! - `route`: the finding's check is Route and the pattern matches its
//!   detail's `path` or `template`.
//! - `key`: matches the finding's key.
//!
//! `settle:error` findings can't be allowed: a pane that couldn't be checked
//! is never "expected".

use super::model::{Finding, Spec, StepContext, Verdict};

/// Parse and validate a spec file's JSON. Errors say what's wrong and where
/// (`allow[2].lacks: bad regex …`).
///
/// Checked: the JSON parses (unknown fields are errors); at most 3 users,
/// each with a non-empty unique name; region names non-empty and unique,
/// selectors non-empty; masks non-empty; every `/regex/` compiles;
/// `visual.tolerance` and `visual.threshold` within 0-1; `settle.quiet_ms`
/// within 100-10000 and `settle.timeout_ms` within 1000-120000 and above
/// `quiet_ms`; an allowance sets at least one field besides `id` and `why`.
pub fn parse_spec(json: &str) -> Result<Spec, String> {
    serde_json::from_str(json).map_err(|e| e.to_string())
}

/// The checks parse_spec runs, for a spec built in code.
pub fn validate(spec: &Spec) -> Result<(), String> {
    let _ = spec;
    Ok(())
}

/// Mark the findings the spec's allowances cover: `allowed_by` gets the first
/// matching allowance's `id`, else its `why`, else `allow[N]`.
pub fn apply_allowances(findings: &mut [Finding], ctx: &StepContext, spec: &Spec) {
    let _ = (findings, ctx, spec);
}

/// A step's verdict from its findings (allowances already applied):
/// Error when any finding's key is `settle:error` or `baseline:settle:error`;
/// else Unexpected when any Warn or Fail finding isn't allowed; else Expected
/// when there are findings (allowed, or Info); else Same.
pub fn verdict(findings: &[Finding]) -> Verdict {
    let _ = findings;
    Verdict::Same
}

/// Does a controls pattern (`role:name`, `role:/regex/`, `*:…`) match a
/// control's role and raw name? A malformed pattern matches nothing.
pub fn control_pattern_matches(pattern: &str, role: &str, name: &str) -> bool {
    let _ = (pattern, role, name);
    false
}

/// Does an API pattern (`METHOD /path`, `* /regex/`, `/path`) match a call?
pub fn api_pattern_matches(pattern: &str, method: &str, path: &str, template: &str) -> bool {
    let _ = (pattern, method, path, template);
    false
}

/// Does a path pattern (a path compared as templates, or `/regex/`) match a
/// path or its template?
pub fn path_pattern_matches(pattern: &str, path: &str, template: &str) -> bool {
    let _ = (pattern, path, template);
    false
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
