//! Cookies and site data: the jar behind every tab, the rules that keep it
//! tidy, and the operations the cookies page (tinker://newtab/cookies),
//! `POST /api/cookies`, `tinker ctl cookies` and the MCP tool all share.
//!
//! The jar keeps everything forever unless a rule says otherwise:
//!
//! - `keep`: the default. Cookies live as long as the site asked.
//! - `session`: cleared when Tinker quits, and again at the next launch in
//!   case quitting didn't get to finish.
//! - `block`: deleted as soon as WebKit reports the cookie store changed.
//!   WebKit has no per-site accept hook, so a blocked cookie exists for a
//!   moment (a page can read one it just set) before the sweep removes it.
//!
//! A default policy plus per-domain rules covers allow-lists too: default
//! `block` (or `session`) with `keep` rules for the sites you trust.
//!
//! On macOS the jar is WebKit's own store (WKHTTPCookieStore and
//! WKWebsiteDataStore), driven asynchronously on the UI thread. wry's cookie
//! API isn't used: it blocks the UI thread pumping the run loop for each call
//! (up to a second) and can't clear a single site's storage. Other platforms
//! report the jar as unavailable for now.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::settings::{self, Settings};

/// A finished operation's result, handed back on the UI thread.
pub type Done<T> = Box<dyn FnOnce(Result<T, String>)>;

/// One cookie, as WebKit holds it. `domain` keeps WebKit's spelling: a
/// leading dot (`.google.com`) for a domain cookie, none for a host-only one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CookieRecord {
    pub name: String,
    #[serde(default)]
    pub value: String,
    pub domain: String,
    #[serde(default = "root_path")]
    pub path: String,
    /// Unix seconds; None (or Playwright's -1) for a session cookie.
    #[serde(default, deserialize_with = "expires_or_session")]
    pub expires: Option<i64>,
    #[serde(default)]
    pub secure: bool,
    #[serde(default, alias = "httpOnly")]
    pub http_only: bool,
    /// "lax", "strict" or "none"; None when the site didn't say.
    #[serde(default, alias = "sameSite", deserialize_with = "same_site")]
    pub same_site: Option<String>,
}

fn root_path() -> String {
    "/".to_string()
}

fn expires_or_session<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    let value: Option<f64> = Option::deserialize(d)?;
    Ok(value.filter(|v| *v > 0.0).map(|v| v as i64))
}

fn same_site<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let value: Option<String> = Option::deserialize(d)?;
    Ok(value.map(|s| s.to_ascii_lowercase()).filter(|s| matches!(s.as_str(), "lax" | "strict" | "none")))
}

impl CookieRecord {
    /// The domain without its leading dot.
    pub fn host(&self) -> &str {
        self.domain.trim_start_matches('.')
    }

    /// Same cookie (name, domain and path), whatever its value.
    pub fn same_slot(&self, other: &CookieRecord) -> bool {
        self.name == other.name
            && self.domain.eq_ignore_ascii_case(&other.domain)
            && self.path == other.path
    }

    /// A Set-Cookie header that recreates this cookie when received from
    /// `origin_url()`. A domain cookie gets a Domain attribute; a host-only
    /// one doesn't, so it stays host-only.
    pub fn set_cookie_header(&self) -> String {
        let mut header = format!("{}={}; Path={}", self.name, self.value, self.path);
        if self.domain.starts_with('.') {
            header.push_str(&format!("; Domain={}", self.host()));
        }
        if let Some(expires) = self.expires {
            if let Some(when) = chrono::DateTime::from_timestamp(expires, 0) {
                header.push_str(&format!("; Expires={}", when.format("%a, %d %b %Y %H:%M:%S GMT")));
            }
        }
        if self.secure {
            header.push_str("; Secure");
        }
        if self.http_only {
            header.push_str("; HttpOnly");
        }
        match self.same_site.as_deref() {
            Some("lax") => header.push_str("; SameSite=Lax"),
            Some("strict") => header.push_str("; SameSite=Strict"),
            Some("none") => header.push_str("; SameSite=None"),
            _ => {}
        }
        header
    }

    /// The URL the cookie is set from: its own host and path.
    pub fn origin_url(&self) -> String {
        format!("https://{}{}", self.host(), if self.path.starts_with('/') { &self.path } else { "/" })
    }

    /// Checks before handing a cookie to WebKit.
    pub fn validate(&self) -> Result<(), String> {
        if self.name.is_empty() {
            return Err("a cookie needs a name".to_string());
        }
        if self.host().is_empty() {
            return Err(format!("cookie {} needs a domain", self.name));
        }
        let bad = |s: &str| s.contains(';') || s.contains('\n') || s.contains('\r');
        if bad(&self.name) || self.name.contains('=') || bad(&self.value) || bad(&self.domain) || bad(&self.path) {
            return Err(format!("cookie {} has a character a Set-Cookie header can't carry (; = or a newline)", self.name));
        }
        Ok(())
    }

    /// Playwright's storageState cookie shape.
    pub fn to_playwright(&self) -> Value {
        json!({
            "name": self.name,
            "value": self.value,
            "domain": self.domain,
            "path": self.path,
            "expires": self.expires.map(|e| e as f64).unwrap_or(-1.0),
            "httpOnly": self.http_only,
            "secure": self.secure,
            "sameSite": match self.same_site.as_deref() {
                Some("strict") => "Strict",
                Some("none") => "None",
                _ => "Lax",
            },
        })
    }
}

/// What happens to a domain's cookies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Policy {
    #[default]
    Keep,
    Session,
    Block,
}

impl std::str::FromStr for Policy {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "keep" | "allow" => Ok(Policy::Keep),
            "session" => Ok(Policy::Session),
            "block" => Ok(Policy::Block),
            other => Err(format!("unknown policy {:?} (keep, session or block)", other)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CookieRule {
    /// A domain and everything under it: `google.com` covers
    /// `accounts.google.com` and `.google.com`.
    pub domain: String,
    pub policy: Policy,
    /// Whose rule it is: `global`, `default`, `ephemeral` or
    /// `profile:NAME`. Rules saved before scopes existed are global.
    #[serde(default = "global_scope")]
    pub scope: String,
}

/// Every profile's rules start from these.
pub const GLOBAL_SCOPE: &str = "global";
/// The profile Tinker runs without `--profile`.
pub const DEFAULT_SCOPE: &str = "default";
/// Every `--ephemeral` run.
pub const EPHEMERAL_SCOPE: &str = "ephemeral";

fn global_scope() -> String {
    GLOBAL_SCOPE.to_string()
}

/// A scope as given to `--scope`, the API or the page, spelled the way rules
/// store it. `this` is the asking profile's own scope; a bare profile name
/// means `profile:NAME`; empty means global.
pub fn parse_scope(input: &str, this: &str) -> Result<String, String> {
    let s = input.trim();
    match s {
        "" | GLOBAL_SCOPE => Ok(GLOBAL_SCOPE.to_string()),
        "this" => Ok(this.to_string()),
        DEFAULT_SCOPE | EPHEMERAL_SCOPE => Ok(s.to_string()),
        _ => {
            let name = s.strip_prefix("profile:").unwrap_or(s);
            if valid_profile_name(name) {
                Ok(format!("profile:{}", name))
            } else {
                Err(format!("{:?} isn't a scope: global, default, ephemeral, this, or profile:NAME", input))
            }
        }
    }
}

/// One line of what a profile actually gets, and where it came from.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EffectiveRule {
    pub domain: String,
    pub policy: Policy,
    pub scope: String,
    /// A rule for the same domain in the profile's own scope replaces this one.
    pub overridden: bool,
}

/// The cookie part of ~/.tinker/settings.json.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct CookieSettings {
    /// For domains no rule covers, in scopes without a default of their own.
    pub default_policy: Policy,
    /// Scopes' own defaults, overriding `default_policy` for that profile.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub scope_defaults: BTreeMap<String, Policy>,
    pub rules: Vec<CookieRule>,
    /// Named profiles that may change any scope's rules. The default profile
    /// always may; `--ephemeral` never does.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub admin_profiles: Vec<String>,
}

impl CookieSettings {
    /// A profile (or jar) renamed: its rules, its scope default and its admin
    /// status go with it. Answers how many moved.
    pub fn rename_profile(&mut self, old: &str, new: &str) -> usize {
        let (from, to) = (format!("profile:{}", old), format!("profile:{}", new));
        let mut moved = 0;
        for rule in self.rules.iter_mut().filter(|r| r.scope == from) {
            rule.scope = to.clone();
            moved += 1;
        }
        if let Some(policy) = self.scope_defaults.remove(&from) {
            self.scope_defaults.insert(to, policy);
            moved += 1;
        }
        for admin in self.admin_profiles.iter_mut().filter(|a| *a == old) {
            *admin = new.to_string();
            moved += 1;
        }
        moved
    }

    pub fn is_default(&self) -> bool {
        *self == CookieSettings::default()
    }

    /// The policy a cookie for `cookie_domain` gets in `scope`.
    ///
    /// Precedence: of the rules in `scope` and in global whose domain covers
    /// the cookie, the most specific domain (longest) wins; for the same
    /// domain, the scope's own rule beats global. With no rule, the scope's
    /// own default, else the global default.
    pub fn policy_for(&self, scope: &str, cookie_domain: &str) -> Policy {
        self.rules
            .iter()
            .filter(|rule| rule.scope == GLOBAL_SCOPE || rule.scope == scope)
            .filter(|rule| domain_matches(cookie_domain, &rule.domain))
            .max_by_key(|rule| (rule.domain.len(), rule.scope == scope && scope != GLOBAL_SCOPE))
            .map(|rule| rule.policy)
            .unwrap_or_else(|| self.default_for(scope).0)
    }

    /// The default for `scope`, and the scope it comes from.
    pub fn default_for(&self, scope: &str) -> (Policy, &str) {
        match self.scope_defaults.get_key_value(scope) {
            Some((owner, policy)) if scope != GLOBAL_SCOPE => (*policy, owner.as_str()),
            _ => (self.default_policy, GLOBAL_SCOPE),
        }
    }

    /// Every rule `scope` sees, global ones replaced by its own marked.
    pub fn effective(&self, scope: &str) -> Vec<EffectiveRule> {
        let mut out: Vec<EffectiveRule> = self
            .rules
            .iter()
            .filter(|rule| rule.scope == GLOBAL_SCOPE || rule.scope == scope)
            .map(|rule| EffectiveRule {
                domain: rule.domain.clone(),
                policy: rule.policy,
                scope: rule.scope.clone(),
                overridden: rule.scope == GLOBAL_SCOPE
                    && scope != GLOBAL_SCOPE
                    && self.rules.iter().any(|own| own.scope == scope && own.domain == rule.domain),
            })
            .collect();
        out.sort_by(|a, b| a.domain.cmp(&b.domain).then(a.overridden.cmp(&b.overridden)));
        out
    }

    /// Might a sweep in `scope` find something with this policy?
    pub fn uses(&self, scope: &str, policy: Policy) -> bool {
        self.default_for(scope).0 == policy
            || self.rules.iter().any(|r| r.policy == policy && (r.scope == GLOBAL_SCOPE || r.scope == scope))
    }

    /// Add or replace `scope`'s rule for `domain`.
    pub fn set_rule(&mut self, scope: &str, domain: &str, policy: Policy) {
        match self.rules.iter_mut().find(|r| r.domain == domain && r.scope == scope) {
            Some(rule) => rule.policy = policy,
            None => self.rules.push(CookieRule { domain: domain.to_string(), policy, scope: scope.to_string() }),
        }
        self.rules.sort_by(|a, b| a.scope.cmp(&b.scope).then(a.domain.cmp(&b.domain)));
    }

    pub fn remove_rule(&mut self, scope: &str, domain: &str) -> bool {
        let before = self.rules.len();
        self.rules.retain(|r| !(r.domain == domain && r.scope == scope));
        self.rules.len() != before
    }

    /// Set `scope`'s default; None hands it back to the global default.
    pub fn set_default(&mut self, scope: &str, policy: Option<Policy>) -> Result<(), String> {
        match (scope, policy) {
            (GLOBAL_SCOPE, Some(p)) => self.default_policy = p,
            (GLOBAL_SCOPE, None) => return Err("the global default needs a policy: keep, session or block".to_string()),
            (_, Some(p)) => {
                self.scope_defaults.insert(scope.to_string(), p);
            }
            (_, None) => {
                self.scope_defaults.remove(scope);
            }
        }
        Ok(())
    }

    /// May `profile` change rules in any scope?
    pub fn is_admin(&self, profile: &Profile) -> bool {
        match (&profile.name, profile.ephemeral) {
            (_, true) => false,
            (None, false) => true,
            (Some(name), false) => self.admin_profiles.iter().any(|a| a == name),
        }
    }

    /// Scopes worth offering: the fixed ones, every profile on disk under
    /// `profiles_dir`, and any scope a rule or default already names.
    pub fn known_scopes(&self, profiles_dir: Option<&std::path::Path>) -> Vec<String> {
        let mut scopes: Vec<String> = vec![GLOBAL_SCOPE.into(), DEFAULT_SCOPE.into(), EPHEMERAL_SCOPE.into()];
        let mut more: Vec<String> = profiles_dir
            .and_then(|dir| std::fs::read_dir(dir).ok())
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.path().is_dir())
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| valid_profile_name(name))
            .map(|name| format!("profile:{}", name))
            .collect();
        more.extend(self.rules.iter().map(|r| r.scope.clone()));
        more.extend(self.scope_defaults.keys().cloned());
        more.extend(self.admin_profiles.iter().map(|n| format!("profile:{}", n)));
        more.sort();
        for scope in more {
            if !scopes.contains(&scope) {
                scopes.push(scope);
            }
        }
        scopes
    }
}

/// A domain as typed by a person or pasted from the address bar
/// (`https://Accounts.Google.com/x`, `.google.com`, `*.google.com`), as a
/// bare lowercase host. None when there's no host in it.
pub fn normalize_domain(input: &str) -> Option<String> {
    let mut s = input.trim().to_ascii_lowercase();
    if let Some(rest) = s.split_once("://").map(|(_, rest)| rest.to_string()) {
        s = rest;
    }
    let s = s.split(['/', '?', '#']).next().unwrap_or("");
    // Drop a port, but not from an IPv6 literal.
    let s = if s.starts_with('[') { s } else { s.split(':').next().unwrap_or("") };
    let s = s.trim_start_matches("*.").trim_start_matches('.').trim_end_matches('.');
    if s.is_empty() || s.contains(char::is_whitespace) || s.contains('@') {
        return None;
    }
    Some(s.to_string())
}

/// Does a cookie (or data record) for `cookie_domain` belong to `site`: the
/// same host, or one under it?
pub fn domain_matches(cookie_domain: &str, site: &str) -> bool {
    let host = cookie_domain.trim_start_matches('.').to_ascii_lowercase();
    let site = site.trim_start_matches('.').to_ascii_lowercase();
    !site.is_empty() && (host == site || host.ends_with(&format!(".{}", site)))
}

/// Second-level suffixes under which a site is three labels deep. Not the
/// Public Suffix List: just the common ones, for grouping on the page.
const TWO_PART_SUFFIXES: &[&str] = &[
    "co.uk", "org.uk", "ac.uk", "gov.uk", "com.au", "net.au", "org.au", "co.nz", "co.jp", "ne.jp",
    "co.kr", "com.br", "com.mx", "com.cn", "com.tw", "co.in", "co.za", "com.sg", "github.io",
];

/// The site a domain belongs to, for grouping: `accounts.google.com` and
/// `.google.com` are both `google.com`.
pub fn site_of(domain: &str) -> String {
    let host = domain.trim_start_matches('.').to_ascii_lowercase();
    if host.parse::<std::net::IpAddr>().is_ok() || host.starts_with('[') {
        return host;
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() <= 2 {
        return host;
    }
    let last_two = labels[labels.len() - 2..].join(".");
    let keep = if TWO_PART_SUFFIXES.contains(&last_two.as_str()) { 3 } else { 2 };
    labels[labels.len().saturating_sub(keep)..].join(".")
}

/// Which cookies an operation covers. Every field set must match.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Filter {
    /// The domain and everything under it.
    pub domain: Option<String>,
    /// Exactly this domain, as WebKit spells it (`.google.com`).
    pub exact_domain: Option<String>,
    pub name: Option<String>,
    pub path: Option<String>,
    /// Case-insensitive, anywhere in the name or domain.
    pub search: Option<String>,
}

impl Filter {
    pub fn is_empty(&self) -> bool {
        self.domain.is_none() && self.exact_domain.is_none() && self.name.is_none() && self.path.is_none() && self.search.is_none()
    }

    pub fn matches(&self, cookie: &CookieRecord) -> bool {
        if let Some(ref domain) = self.domain {
            match normalize_domain(domain) {
                Some(site) if domain_matches(&cookie.domain, &site) => {}
                _ => return false,
            }
        }
        if self.exact_domain.as_ref().is_some_and(|d| !d.eq_ignore_ascii_case(&cookie.domain)) {
            return false;
        }
        if self.name.as_ref().is_some_and(|name| *name != cookie.name) {
            return false;
        }
        if self.path.as_ref().is_some_and(|path| *path != cookie.path) {
            return false;
        }
        if let Some(ref search) = self.search {
            let needle = search.to_ascii_lowercase();
            if !cookie.name.to_ascii_lowercase().contains(&needle) && !cookie.domain.to_ascii_lowercase().contains(&needle) {
                return false;
            }
        }
        true
    }
}

/// What a site keeps besides cookies: one WebKit data record.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SiteData {
    /// WebKit's name for it, usually the site (`google.com`).
    pub site: String,
    /// Short type names: Cookies, LocalStorage, IndexedDBDatabases, DiskCache…
    pub types: Vec<String>,
}

/// The operations, as JSON: `{"op": "list", "domain": "google.com"}`.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum CookieRequest {
    /// Cookies matching the filter, grouped by site.
    List {
        #[serde(flatten)]
        filter: Filter,
        /// Leave values out (they're often credentials).
        #[serde(default)]
        hide_values: bool,
    },
    /// Add or overwrite one cookie.
    Set { cookie: CookieRecord },
    /// Delete the cookies a non-empty filter matches.
    Delete {
        #[serde(flatten)]
        filter: Filter,
    },
    /// Delete every cookie, or every cookie for a domain.
    Clear { domain: Option<String> },
    /// Sign out of a site: its cookies and everything else it stored
    /// (local storage, IndexedDB, caches, service workers).
    SignOut { domain: String },
    /// Every cookie and all site data, everywhere.
    Wipe,
    /// A snapshot to restore later (`import`).
    Export {
        #[serde(flatten)]
        filter: Filter,
        /// "tinker" (default) or "playwright" (a storageState file).
        #[serde(default)]
        format: Option<String>,
        /// Also write it under ~/.tinker/cookie-snapshots/ and report the path.
        #[serde(default)]
        save: bool,
        /// Also WebKit's own copy of the store (local storage, IndexedDB…).
        #[serde(default)]
        full: bool,
    },
    /// Load a snapshot: Tinker's, Playwright's storageState, or a bare array.
    /// A full snapshot's store data is restored too.
    Import {
        snapshot: Value,
        /// Delete every cookie first, so the jar ends up exactly the snapshot.
        #[serde(default)]
        replace: bool,
    },
    /// Sites with stored data of any kind.
    Sites,
    /// Rules this profile can see, the effective rules for `scope` (this
    /// profile's when absent), the known scopes, and whether it's an admin.
    Rules { scope: Option<String> },
    /// `scope` absent means global.
    SetRule { domain: String, policy: Policy, scope: Option<String> },
    RemoveRule { domain: String, scope: Option<String> },
    /// A null policy hands a profile scope back to the global default.
    SetDefault { policy: Option<Policy>, scope: Option<String> },
    /// Admin only: let a named profile change any scope's rules, or stop it.
    SetAdmin { profile: String, admin: bool },
    /// Apply the block rules now (they also apply on every change).
    Sweep,
    /// Save a snapshot as a named fixture (~/.tinker/cookie-fixtures/NAME.json).
    FixtureSave {
        name: String,
        #[serde(flatten)]
        filter: Filter,
        #[serde(default)]
        full: bool,
    },
    /// Load a named fixture, as `import` does.
    FixtureLoad {
        name: String,
        #[serde(default)]
        replace: bool,
    },
    FixtureList,
    FixtureDelete { name: String },
    /// What changed from `a` to `b`. Each is "live" (the jar now), a fixture
    /// name, or a snapshot.
    Diff { a: Value, b: Value },
    /// Cookie changes since `since` (a sequence number). The log starts the
    /// first time it's asked for.
    Events { since: Option<u64> },
}

/// A snapshot file: what `export` writes and `import` reads.
pub const SNAPSHOT_KIND: &str = "tinker-cookies";

/// Cookies from a snapshot in any of the shapes `import` accepts.
pub fn parse_snapshot(value: &Value) -> Result<Vec<CookieRecord>, String> {
    let list = match value {
        Value::Array(_) => value.clone(),
        Value::Object(map) => map.get("cookies").cloned().ok_or("snapshot has no \"cookies\" list")?,
        Value::String(text) => {
            let parsed: Value = serde_json::from_str(text).map_err(|e| format!("snapshot isn't JSON: {}", e))?;
            return parse_snapshot(&parsed);
        }
        _ => return Err("a snapshot is an object with \"cookies\", or an array of cookies".to_string()),
    };
    let cookies: Vec<CookieRecord> = serde_json::from_value(list).map_err(|e| format!("bad cookie in snapshot: {}", e))?;
    for cookie in &cookies {
        cookie.validate()?;
    }
    Ok(cookies)
}

/// The profile the tabs' cookies live in.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Profile {
    /// `--profile NAME`; None for the default jar.
    pub name: Option<String>,
    /// The WebKit data store; None for the default one.
    pub store_id: Option<[u8; 16]>,
    /// `--ephemeral`: a fresh store for this run, thrown away afterwards.
    pub ephemeral: bool,
}

impl Profile {
    /// A named profile or jar: its store is the one its jar.json names (a
    /// renamed jar keeps its store), else the one its name hashes to.
    pub fn named(name: &str) -> Profile {
        Profile { name: Some(name.to_string()), store_id: Some(jar_store(name)), ephemeral: false }
    }

    pub fn ephemeral() -> Profile {
        let seed = format!(
            "ephemeral-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
        );
        Profile { name: None, store_id: Some(store_id_for(&seed)), ephemeral: true }
    }

    /// The rules scope this profile reads its own rules from.
    pub fn scope(&self) -> String {
        match (&self.name, self.ephemeral) {
            (_, true) => EPHEMERAL_SCOPE.to_string(),
            (Some(name), _) => format!("profile:{}", name),
            (None, false) => DEFAULT_SCOPE.to_string(),
        }
    }

    pub fn label(&self) -> String {
        match (&self.name, self.ephemeral) {
            // A throwaway jar (temp-N) has a name; --ephemeral has none.
            (Some(name), _) => name.clone(),
            (None, true) => "ephemeral".to_string(),
            (None, false) => "default".to_string(),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "label": self.label(),
            "scope": self.scope(),
            "name": self.name,
            "ephemeral": self.ephemeral,
            "store": self.store_id.map(|id| uuid_string(&id)),
        })
    }
}

/// A stable WebKit data-store id for a profile name: FNV-1a over the name,
/// shaped as an RFC 9562 version 8 (custom) UUID. Stable across builds,
/// unlike std's hasher, so a profile finds its cookies again.
pub fn store_id_for(name: &str) -> [u8; 16] {
    fn fnv(seed: u64, bytes: &[u8]) -> u64 {
        let mut hash = seed;
        for b in bytes {
            hash ^= *b as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash
    }
    let key = format!("tinker-profile:{}", name);
    let mut id = [0u8; 16];
    id[..8].copy_from_slice(&fnv(0xcbf29ce484222325, key.as_bytes()).to_be_bytes());
    id[8..].copy_from_slice(&fnv(0x84222325cbf29ce4, key.as_bytes()).to_be_bytes());
    id[6] = (id[6] & 0x0f) | 0x80;
    id[8] = (id[8] & 0x3f) | 0x80;
    id
}

pub fn uuid_string(id: &[u8; 16]) -> String {
    let hex: String = id.iter().map(|b| format!("{:02x}", b)).collect();
    format!("{}-{}-{}-{}-{}", &hex[0..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32])
}

pub fn parse_uuid(s: &str) -> Option<[u8; 16]> {
    let hex: String = s.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 {
        return None;
    }
    let mut id = [0u8; 16];
    for (i, byte) in id.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(id)
}

/// A profile name that's safe as a directory name.
/// The jar name for the default WebKit store, whatever the window's own is.
pub const DEFAULT_JAR: &str = "default";

/// A cookie jar a tab asked for, checked: any name `--profile` takes (the jar
/// is that profile's store), on a Mac with per-store support.
pub fn check_jar(name: &str) -> Result<String, String> {
    if !valid_profile_name(name) {
        return Err(format!("jar {:?}: use letters, digits, '-', '_' or '.'", name));
    }
    if !profiles_supported() {
        return Err("cookie jars need macOS 14 or later (WebKit data stores by id)".to_string());
    }
    Ok(name.to_string())
}

/// Colours jars wear on the tab strip and the control center, handed out in
/// order so the first eight jars all differ.
const JAR_COLOURS: &[&str] = &[
    "#4cc9f0", "#f72585", "#ffd166", "#06d6a0", "#ff8c42", "#9d4edd", "#ef476f", "#4361ee",
];
const DEFAULT_JAR_COLOUR: &str = "#9aa4b2";

/// Jars (and profiles, the same stores) that have been used, by name: the
/// directories under ~/.tinker/profiles.
pub fn known_jars() -> Vec<String> {
    known_jars_in(&profiles_dir())
}

fn known_jars_in(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| valid_profile_name(name))
        .collect();
    names.sort();
    names
}

/// Jar `name`'s colour (#rrggbb), as its jar.json has it. Reads only: a jar
/// gets its colour when it's first used (`ensure_jar`). Edit jar.json to
/// change it.
pub fn jar_colour(name: &str) -> String {
    jar_colour_in(&profiles_dir(), name)
}

/// Record jar `name` (its directory, so the cookie scopes and the jar lists
/// find it) and give it the first colour no other jar wears. Once per jar;
/// later calls change nothing.
pub fn ensure_jar(name: &str) -> String {
    ensure_jar_in(&profiles_dir(), name)
}

/// A jar's jar.json: {"colour": "#rrggbb", "store": "uuid"?}. Empty when
/// there's none or it doesn't parse.
fn jar_meta(dir: &std::path::Path, name: &str) -> serde_json::Map<String, Value> {
    std::fs::read_to_string(dir.join(name).join("jar.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn write_jar_meta(dir: &std::path::Path, name: &str, meta: &serde_json::Map<String, Value>) -> std::io::Result<()> {
    std::fs::create_dir_all(dir.join(name))?;
    std::fs::write(dir.join(name).join("jar.json"), format!("{}\n", Value::Object(meta.clone())))
}

fn saved_jar_colour(dir: &std::path::Path, name: &str) -> Option<String> {
    let colour = jar_meta(dir, name).get("colour")?.as_str()?.to_string();
    let hex = colour.strip_prefix('#')?;
    (hex.len() == 6 && hex.chars().all(|c| c.is_ascii_hexdigit())).then_some(colour)
}

fn saved_jar_store(dir: &std::path::Path, name: &str) -> Option<[u8; 16]> {
    parse_uuid(jar_meta(dir, name).get("store")?.as_str()?)
}

/// The WebKit store jar (or profile) `name` uses: the one its jar.json names
/// (a renamed jar keeps the store it had), else the one its name hashes to.
pub fn jar_store(name: &str) -> [u8; 16] {
    jar_store_in(&profiles_dir(), name)
}

fn jar_store_in(dir: &std::path::Path, name: &str) -> [u8; 16] {
    saved_jar_store(dir, name).unwrap_or_else(|| store_id_for(name))
}

/// Record that jar `name` uses `store` (a rename), keeping its colour.
pub fn set_jar_store(name: &str, store: [u8; 16]) -> Result<(), String> {
    set_jar_store_in(&profiles_dir(), name, store)
}

fn set_jar_store_in(dir: &std::path::Path, name: &str, store: [u8; 16]) -> Result<(), String> {
    let mut meta = jar_meta(dir, name);
    meta.insert("store".to_string(), json!(uuid_string(&store)));
    write_jar_meta(dir, name, &meta).map_err(|e| format!("couldn't record jar {}'s store: {}", name, e))
}

fn jar_colour_in(dir: &std::path::Path, name: &str) -> String {
    if name == DEFAULT_JAR {
        return DEFAULT_JAR_COLOUR.to_string();
    }
    if super::jars::is_throwaway(name) {
        return super::jars::TEMP_JAR_COLOUR.to_string();
    }
    saved_jar_colour(dir, name)
        .unwrap_or_else(|| JAR_COLOURS[store_id_for(name)[0] as usize % JAR_COLOURS.len()].to_string())
}

fn ensure_jar_in(dir: &std::path::Path, name: &str) -> String {
    if name == DEFAULT_JAR {
        return DEFAULT_JAR_COLOUR.to_string();
    }
    // A renamed jar keeps the store its old name hashed to; a new jar under
    // that old name would share its sign-ins. It gets a store of its own.
    if saved_jar_store(dir, name).is_none() {
        let hashed = store_id_for(name);
        let claimed = known_jars_in(dir).iter().any(|other| other != name && saved_jar_store(dir, other) == Some(hashed));
        if claimed {
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
            let fresh = store_id_for(&format!("tinker-jar:{}:{}:{}", name, std::process::id(), nanos));
            if let Err(e) = set_jar_store_in(dir, name, fresh) {
                tracing::warn!("{}", e);
            }
        }
    }
    if let Some(colour) = saved_jar_colour(dir, name) {
        return colour;
    }
    let taken: std::collections::HashSet<String> = known_jars_in(dir)
        .iter()
        .filter(|other| *other != name)
        .filter_map(|other| saved_jar_colour(dir, other))
        .collect();
    let colour = JAR_COLOURS
        .iter()
        .find(|c| !taken.contains(**c))
        .unwrap_or(&JAR_COLOURS[store_id_for(name)[0] as usize % JAR_COLOURS.len()])
        .to_string();
    let mut meta = jar_meta(dir, name);
    meta.insert("colour".to_string(), json!(colour));
    if let Err(e) = write_jar_meta(dir, name, &meta) {
        tracing::warn!("Couldn't save jar {}'s colour: {}", name, e);
    }
    colour
}

pub fn valid_profile_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        && !name.starts_with('.')
}

/// The store underneath: WebKit's on macOS, an in-memory one in tests.
/// Every call answers through `done`, on the UI thread.
pub trait Jar {
    fn all(&self, done: Done<Vec<CookieRecord>>);
    fn set(&self, cookies: Vec<CookieRecord>, done: Done<usize>);
    /// Delete the cookies in the same slots (name, domain, path) as these.
    fn delete(&self, cookies: Vec<CookieRecord>, done: Done<usize>);
    fn sites(&self, done: Done<Vec<SiteData>>);
    /// Remove every kind of data for records belonging to `site` (all sites
    /// when None). Answers with the records removed.
    fn remove_site_data(&self, site: Option<String>, done: Done<Vec<String>>);
    /// WebKit's own serialized copy of the store, opaque.
    fn fetch_data(&self, done: Done<Vec<u8>>) {
        done(Err(FULL_UNSUPPORTED.to_string()))
    }
    fn restore_data(&self, data: Vec<u8>, done: Done<()>) {
        let _ = data;
        done(Err(FULL_UNSUPPORTED.to_string()))
    }
}

pub const FULL_UNSUPPORTED: &str =
    "full snapshots need WebKit's fetchDataOfTypes/restoreData (macOS 15.2+), which this system doesn't have";

/// When a sweep runs, which policies it enforces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sweep {
    /// After a change in the store: block rules.
    Change,
    /// At launch and quit: block and session rules.
    Boundary,
}

/// One change in the jar, for `events`. No values: they're credentials.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CookieEvent {
    pub seq: u64,
    /// Unix milliseconds.
    pub at: i64,
    /// added, removed or changed.
    pub kind: String,
    pub name: String,
    pub domain: String,
    pub path: String,
    /// For changed: which fields (value, expires, secure, http_only, same_site).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<String>,
}

const EVENT_LOG_LIMIT: usize = 1000;

/// The jar's history since logging started.
#[derive(Default)]
struct EventLog {
    /// What the jar held at the last look; None until logging starts.
    last: Option<Vec<CookieRecord>>,
    events: VecDeque<CookieEvent>,
    next_seq: u64,
    started_at: i64,
}

/// What changed between two cookie lists, slot by slot (name, domain, path).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct CookieDiff {
    pub added: Vec<CookieRecord>,
    pub removed: Vec<CookieRecord>,
    /// The `b` side, with the fields that differ.
    pub changed: Vec<ChangedCookie>,
    pub unchanged: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ChangedCookie {
    pub cookie: CookieRecord,
    pub fields: Vec<String>,
}

fn changed_fields(a: &CookieRecord, b: &CookieRecord) -> Vec<String> {
    let mut fields = Vec::new();
    if a.value != b.value {
        fields.push("value".to_string());
    }
    if a.expires != b.expires {
        fields.push("expires".to_string());
    }
    if a.secure != b.secure {
        fields.push("secure".to_string());
    }
    if a.http_only != b.http_only {
        fields.push("http_only".to_string());
    }
    if a.same_site != b.same_site {
        fields.push("same_site".to_string());
    }
    fields
}

pub fn diff_cookies(a: &[CookieRecord], b: &[CookieRecord]) -> CookieDiff {
    let mut diff = CookieDiff::default();
    for old in a {
        match b.iter().find(|new| new.same_slot(old)) {
            None => diff.removed.push(old.clone()),
            Some(new) => {
                let fields = changed_fields(old, new);
                if fields.is_empty() {
                    diff.unchanged += 1;
                } else {
                    diff.changed.push(ChangedCookie { cookie: new.clone(), fields });
                }
            }
        }
    }
    diff.added = b.iter().filter(|new| !a.iter().any(|old| old.same_slot(new))).cloned().collect();
    diff
}

/// A fixture name that's safe as a file name.
pub fn valid_fixture_name(name: &str) -> bool {
    valid_profile_name(name)
}

/// Where `--profile NAME` keeps its tabs: ~/.tinker/profiles/NAME/.
pub fn profiles_dir() -> PathBuf {
    super::session::default_session_path().with_file_name("profiles")
}

pub fn default_fixture_dir() -> PathBuf {
    super::session::default_session_path().with_file_name("cookie-fixtures")
}

/// Rules plus the jar: runs operations and sweeps. Lives on the UI thread.
pub struct Keeper {
    jar: Rc<dyn Jar>,
    settings: Arc<Mutex<Settings>>,
    /// Where rule changes are saved; None in tests.
    settings_path: Option<PathBuf>,
    pub profile: Profile,
    /// Where named profiles live, for the scope picker; None in tests.
    pub profiles_dir: Option<PathBuf>,
    /// Where fixtures live.
    pub fixture_dir: PathBuf,
    sweeping: Cell<bool>,
    sweep_again: Cell<bool>,
    log: RefCell<EventLog>,
    logging: Cell<bool>,
    log_again: Cell<bool>,
}

impl Keeper {
    pub fn new(jar: Rc<dyn Jar>, settings: Arc<Mutex<Settings>>, settings_path: Option<PathBuf>, profile: Profile) -> Rc<Keeper> {
        Rc::new(Keeper {
            jar,
            settings,
            settings_path,
            profile,
            profiles_dir: None,
            fixture_dir: default_fixture_dir(),
            sweeping: Cell::new(false),
            sweep_again: Cell::new(false),
            log: RefCell::new(EventLog::default()),
            logging: Cell::new(false),
            log_again: Cell::new(false),
        })
    }

    /// The same, finding profiles and fixtures somewhere else (tests).
    pub fn with_dirs(self: Rc<Self>, profiles_dir: Option<PathBuf>, fixture_dir: PathBuf) -> Rc<Keeper> {
        let mut keeper = Rc::try_unwrap(self).unwrap_or_else(|_| panic!("with_dirs before the keeper is shared"));
        keeper.profiles_dir = profiles_dir;
        keeper.fixture_dir = fixture_dir;
        Rc::new(keeper)
    }

    /// A keeper for another jar's store, sharing this one's settings, rules
    /// file and directories. None where there's no platform jar.
    pub fn for_jar(&self, profile: Profile) -> Option<Rc<Keeper>> {
        let jar = platform_jar(&profile)?;
        let keeper = Keeper::new(jar, self.settings.clone(), self.settings_path.clone(), profile);
        let mut keeper = Rc::try_unwrap(keeper).unwrap_or_else(|_| unreachable!("just made"));
        keeper.profiles_dir = self.profiles_dir.clone();
        keeper.fixture_dir = self.fixture_dir.clone();
        Some(Rc::new(keeper))
    }

    fn rules(&self) -> CookieSettings {
        self.settings.lock().map(|s| s.cookies.clone()).unwrap_or_default()
    }

    fn scope(&self) -> String {
        self.profile.scope()
    }

    pub fn is_admin(&self) -> bool {
        self.rules().is_admin(&self.profile)
    }

    /// Can this profile change `scope`'s rules? Checked here, not just on
    /// the page.
    fn may_edit(&self, scope: &str) -> Result<(), String> {
        if self.is_admin() || scope == self.scope() {
            return Ok(());
        }
        Err(format!(
            "profile {} isn't an admin: it can change only its own rules (--scope this, i.e. {}), not {}. \
             An admin profile (the default one, or one in cookies.admin_profiles) can.",
            self.profile.label(),
            self.scope(),
            scope
        ))
    }

    fn may_view(&self, scope: &str) -> Result<(), String> {
        if self.is_admin() || scope == self.scope() || scope == GLOBAL_SCOPE {
            return Ok(());
        }
        Err(format!("profile {} isn't an admin: it can see global rules and its own ({}), not {}", self.profile.label(), self.scope(), scope))
    }

    fn scope_arg(&self, scope: Option<&str>) -> Result<String, String> {
        parse_scope(scope.unwrap_or(GLOBAL_SCOPE), &self.scope())
    }

    fn rules_json(&self, view: Option<&str>) -> Result<Value, String> {
        let rules = self.rules();
        let admin = rules.is_admin(&self.profile);
        let own = self.scope();
        let view = match view {
            Some(v) => parse_scope(v, &own)?,
            None => own.clone(),
        };
        self.may_view(&view)?;
        let visible: Vec<&CookieRule> = rules.rules.iter().filter(|r| admin || r.scope == GLOBAL_SCOPE || r.scope == own).collect();
        let scopes: Vec<Value> = rules
            .known_scopes(self.profiles_dir.as_deref())
            .into_iter()
            .filter(|s| admin || *s == own || s == GLOBAL_SCOPE)
            .map(|s| json!({ "scope": s, "editable": admin || s == own, "this": s == own }))
            .collect();
        let (default, default_from) = rules.default_for(&view);
        let scope_defaults: BTreeMap<&String, &Policy> =
            rules.scope_defaults.iter().filter(|(s, _)| admin || **s == own).collect();
        Ok(json!({
            "profile": self.profile.to_json(),
            "this_scope": own,
            "admin": admin,
            "admin_profiles": if admin { json!(rules.admin_profiles) } else { Value::Null },
            "default_policy": rules.default_policy,
            "scope_defaults": scope_defaults,
            "rules": visible,
            "scopes": scopes,
            "view": view,
            "effective": {
                "scope": view,
                "default_policy": default,
                "default_from": default_from,
                "rules": rules.effective(&view),
            },
        }))
    }

    /// Change the rules, save them, and sweep so they apply now.
    fn edit_rules(self: &Rc<Self>, scope: &str, edit: impl FnOnce(&mut CookieSettings) -> Result<(), String>, done: Done<Value>) {
        if let Err(e) = self.may_edit(scope) {
            return done(Err(e));
        }
        let snapshot = match self.settings.lock() {
            Ok(mut settings) => {
                if let Err(e) = edit(&mut settings.cookies) {
                    return done(Err(e));
                }
                settings.clone()
            }
            Err(_) => return done(Err("settings are locked".to_string())),
        };
        if let Some(ref path) = self.settings_path {
            if let Err(e) = settings::save(path, &snapshot) {
                return done(Err(format!("couldn't save {}: {}", path.display(), e)));
            }
        }
        let keeper = self.clone();
        let view = scope.to_string();
        self.sweep(Sweep::Change, Some(Box::new(move |swept| {
            // An admin editing another scope sees that scope; anyone else, their own.
            let shown = if keeper.may_view(&view).is_ok() { Some(view.as_str()) } else { None };
            let reply = keeper.rules_json(shown).map(|mut reply| {
                reply["swept"] = json!(swept.unwrap_or(0));
                reply
            });
            done(reply)
        })));
    }

    /// Enforce this profile's effective rules on what's in the jar.
    /// Overlapping sweeps fold into one more pass. Answers with how many
    /// cookies went.
    pub fn sweep(self: &Rc<Self>, kind: Sweep, done: Option<Done<usize>>) {
        let rules = self.rules();
        let scope = self.scope();
        let has_work = rules.uses(&scope, Policy::Block) || (kind == Sweep::Boundary && rules.uses(&scope, Policy::Session));
        let doomed = move |cookie: &CookieRecord| match rules.policy_for(&scope, &cookie.domain) {
            Policy::Block => true,
            Policy::Session => kind == Sweep::Boundary,
            Policy::Keep => false,
        };
        if !has_work {
            if let Some(done) = done {
                done(Ok(0));
            }
            return;
        }
        if self.sweeping.get() && done.is_none() {
            self.sweep_again.set(true);
            return;
        }
        self.sweeping.set(true);
        let keeper = self.clone();
        let jar = self.jar.clone();
        self.jar.all(Box::new(move |all| {
            let finish = move |result: Result<usize, String>| {
                keeper.sweeping.set(false);
                if let Ok(n) = result {
                    if n > 0 {
                        tracing::info!("Cookie rules removed {} cookie(s)", n);
                    }
                }
                if let Err(ref e) = result {
                    tracing::warn!("Cookie sweep failed: {}", e);
                }
                if let Some(done) = done {
                    done(result);
                }
                if keeper.sweep_again.replace(false) {
                    keeper.sweep(Sweep::Change, None);
                }
            };
            match all {
                Ok(all) => {
                    let gone: Vec<CookieRecord> = all.into_iter().filter(|c| doomed(c)).collect();
                    if gone.is_empty() {
                        finish(Ok(0));
                    } else {
                        jar.delete(gone, Box::new(finish));
                    }
                }
                Err(e) => finish(Err(e)),
            }
        }));
    }

    /// Will a sweep at quit have anything to do?
    pub fn has_boundary_work(&self) -> bool {
        let rules = self.rules();
        let scope = self.scope();
        rules.uses(&scope, Policy::Block) || rules.uses(&scope, Policy::Session)
    }

    pub fn has_block_rules(&self) -> bool {
        self.rules().uses(&self.scope(), Policy::Block)
    }

    /// WebKit says the cookies changed: enforce block rules, and log the
    /// change if anyone has asked for the log.
    pub fn on_store_change(self: &Rc<Self>) {
        if self.has_block_rules() {
            self.sweep(Sweep::Change, None);
        }
        if self.log.borrow().last.is_some() {
            self.update_log(None);
        }
    }

    /// Compare the jar with the last look and append what changed. Starts
    /// the log (with no events) when it hasn't started.
    fn update_log(self: &Rc<Self>, done: Option<Box<dyn FnOnce()>>) {
        if self.logging.get() && done.is_none() {
            self.log_again.set(true);
            return;
        }
        self.logging.set(true);
        let keeper = self.clone();
        self.jar.all(Box::new(move |all| {
            if let Ok(now) = all {
                let mut log = keeper.log.borrow_mut();
                let at = chrono::Utc::now().timestamp_millis();
                match log.last.take() {
                    None => log.started_at = at,
                    Some(before) => {
                        let diff = diff_cookies(&before, &now);
                        let mut push = |kind: &str, c: &CookieRecord, fields: Vec<String>| {
                            log.next_seq += 1;
                            let seq = log.next_seq;
                            log.events.push_back(CookieEvent {
                                seq,
                                at,
                                kind: kind.to_string(),
                                name: c.name.clone(),
                                domain: c.domain.clone(),
                                path: c.path.clone(),
                                fields,
                            });
                        };
                        for c in &diff.added {
                            push("added", c, Vec::new());
                        }
                        for c in &diff.removed {
                            push("removed", c, Vec::new());
                        }
                        for c in &diff.changed {
                            push("changed", &c.cookie, c.fields.clone());
                        }
                        while log.events.len() > EVENT_LOG_LIMIT {
                            log.events.pop_front();
                        }
                    }
                }
                log.last = Some(now);
            }
            keeper.logging.set(false);
            if let Some(done) = done {
                done();
            }
            if keeper.log_again.replace(false) {
                keeper.update_log(None);
            }
        }));
    }

    fn events_json(&self, since: u64) -> Value {
        let log = self.log.borrow();
        let events: Vec<&CookieEvent> = log.events.iter().filter(|e| e.seq > since).collect();
        json!({
            "logging_since": log.started_at,
            "next": log.next_seq,
            "oldest": log.events.front().map(|e| e.seq),
            "events": events,
        })
    }

    fn fixture_path(&self, name: &str) -> Result<PathBuf, String> {
        if !valid_fixture_name(name) {
            return Err(format!("{:?} isn't a fixture name: letters, digits, '-', '_' or '.'", name));
        }
        Ok(self.fixture_dir.join(format!("{}.json", name)))
    }

    fn read_fixture(&self, name: &str) -> Result<Value, String> {
        let path = self.fixture_path(name)?;
        let text = std::fs::read_to_string(&path).map_err(|e| format!("no fixture {} ({}: {})", name, path.display(), e))?;
        serde_json::from_str(&text).map_err(|e| format!("fixture {} isn't JSON: {}", name, e))
    }

    /// A snapshot of the jar (and, with `full`, WebKit's copy of the store).
    fn snapshot(&self, filter: Filter, format: Option<String>, full: bool, done: Done<Value>) {
        let profile = self.profile.label();
        let jar = self.jar.clone();
        self.jar.all(Box::new(move |all| {
            let all = match all {
                Ok(all) => all,
                Err(e) => return done(Err(e)),
            };
            let cookies: Vec<CookieRecord> = all.into_iter().filter(|c| filter.matches(c)).collect();
            let snapshot = match format.as_deref() {
                Some("playwright") if full => return done(Err("a full snapshot is Tinker's format, not Playwright's".to_string())),
                Some("playwright") => json!({
                    "cookies": cookies.iter().map(CookieRecord::to_playwright).collect::<Vec<_>>(),
                    "origins": [],
                }),
                None | Some("tinker") => json!({
                    "kind": SNAPSHOT_KIND,
                    "version": 1,
                    "exported_at": chrono::Utc::now().to_rfc3339(),
                    "profile": profile,
                    "count": cookies.len(),
                    "cookies": cookies,
                }),
                Some(other) => return done(Err(format!("unknown export format {:?} (tinker or playwright)", other))),
            };
            if !full {
                return done(Ok(snapshot));
            }
            jar.fetch_data(Box::new(move |data| {
                done(data.map(|data| {
                    use base64::{engine::general_purpose, Engine as _};
                    let mut snapshot = snapshot;
                    snapshot["webkit_data"] = json!({
                        "note": "WebKit's own serialized store: local storage, as WebKit serializes it (it won't export IndexedDB or session storage); opaque",
                        "bytes": data.len(),
                        "base64": general_purpose::STANDARD.encode(&data),
                    });
                    snapshot
                }))
            }));
        }));
    }

    /// Restore a snapshot: its store data (if full) first, then its cookies.
    fn restore(self: &Rc<Self>, snapshot: Value, replace: bool, done: Done<Value>) {
        let cookies = match parse_snapshot(&snapshot) {
            Ok(c) => c,
            Err(e) => return done(Err(e)),
        };
        let webkit = match snapshot.get("webkit_data").and_then(|d| d.get("base64")).and_then(Value::as_str) {
            Some(b64) => {
                use base64::{engine::general_purpose, Engine as _};
                match general_purpose::STANDARD.decode(b64) {
                    Ok(bytes) => Some(bytes),
                    Err(e) => return done(Err(format!("webkit_data isn't base64: {}", e))),
                }
            }
            None => None,
        };
        let count = cookies.len();
        let jar = self.jar.clone();
        let load = move |cleared: u64, done: Done<Value>| {
            let store = jar.clone();
            let set_cookies = move |restored: bool, done: Done<Value>| {
                jar.set(cookies, Box::new(move |r| {
                    done(r.map(|_| json!({ "imported": count, "deleted_first": cleared, "restored_store_data": restored })))
                }));
            };
            match webkit {
                Some(bytes) => {
                    let after = jar_restore(&store, bytes);
                    after(Box::new(move |r| match r {
                        Ok(()) => set_cookies(true, done),
                        Err(e) => done(Err(e)),
                    }));
                }
                None => set_cookies(false, done),
            }
        };
        if replace {
            self.delete_where(|_| true, Box::new(move |deleted| match deleted {
                Ok(v) => load(v["deleted"].as_u64().unwrap_or(0), done),
                Err(e) => done(Err(e)),
            }));
        } else {
            load(0, done);
        }
    }

    /// A diff side: "live", a fixture name, or a snapshot.
    fn resolve_side(&self, side: Value, done: Done<Vec<CookieRecord>>) {
        match side {
            Value::String(ref s) if s == "live" => self.jar.all(done),
            Value::String(ref name) if valid_fixture_name(name) && !name.trim_start().starts_with(['{', '[']) => {
                done(self.read_fixture(name).and_then(|v| parse_snapshot(&v)))
            }
            other => done(parse_snapshot(&other)),
        }
    }

    /// Run one operation (see `CookieRequest`) and answer with JSON.
    pub fn handle(self: &Rc<Self>, request: Value, done: Done<Value>) {
        let request: CookieRequest = match serde_json::from_value(request) {
            Ok(r) => r,
            Err(e) => return done(Err(format!("bad cookie request: {}", e))),
        };
        let jar = self.jar.clone();
        match request {
            CookieRequest::List { filter, hide_values } => {
                let rules = self.rules();
                let scope = self.scope();
                let profile = self.profile.to_json();
                self.jar.all(Box::new(move |all| {
                    done(all.map(|all| {
                        let mut cookies: Vec<CookieRecord> = all.into_iter().filter(|c| filter.matches(c)).collect();
                        if hide_values {
                            for c in &mut cookies {
                                c.value.clear();
                            }
                        }
                        list_json(cookies, &rules, &scope, profile)
                    }))
                }));
            }
            CookieRequest::Set { mut cookie } => {
                if let Err(e) = cookie.validate() {
                    return done(Err(e));
                }
                if cookie.path.is_empty() {
                    cookie.path = root_path();
                }
                let reply = json!({ "set": 1, "cookie": { "name": cookie.name, "domain": cookie.domain, "path": cookie.path } });
                self.jar.set(vec![cookie], Box::new(move |r| done(r.map(|_| reply))));
            }
            CookieRequest::Delete { filter } => {
                if filter.is_empty() {
                    return done(Err("delete needs a domain, name, path or search; use clear to delete everything".to_string()));
                }
                self.delete_where(move |c| filter.matches(c), done);
            }
            CookieRequest::Clear { domain } => {
                let site = match domain.as_deref().map(|d| normalize_domain(d).ok_or(d)) {
                    Some(Err(d)) => return done(Err(format!("{:?} isn't a domain", d))),
                    Some(Ok(site)) => Some(site),
                    None => None,
                };
                self.delete_where(move |c| site.as_ref().is_none_or(|s| domain_matches(&c.domain, s)), done);
            }
            CookieRequest::SignOut { domain } => {
                let Some(site) = normalize_domain(&domain) else {
                    return done(Err(format!("{:?} isn't a domain", domain)));
                };
                let target = site.clone();
                self.delete_where(move |c| domain_matches(&c.domain, &target), Box::new(move |deleted| {
                    let deleted = match deleted {
                        Ok(v) => v["deleted"].as_u64().unwrap_or(0),
                        Err(e) => return done(Err(e)),
                    };
                    jar.remove_site_data(Some(site.clone()), Box::new(move |cleared| {
                        done(cleared.map(|cleared| json!({
                            "site": site,
                            "deleted_cookies": deleted,
                            "cleared_site_data": cleared,
                        })))
                    }));
                }));
            }
            CookieRequest::Wipe => {
                self.delete_where(|_| true, Box::new(move |deleted| {
                    let deleted = match deleted {
                        Ok(v) => v["deleted"].as_u64().unwrap_or(0),
                        Err(e) => return done(Err(e)),
                    };
                    jar.remove_site_data(None, Box::new(move |cleared| {
                        done(cleared.map(|_| json!({ "deleted_cookies": deleted, "cleared_site_data": "all" })))
                    }));
                }));
            }
            CookieRequest::Export { filter, format, save, full } => {
                self.snapshot(filter, format, full, Box::new(move |snapshot| {
                    let snapshot = match snapshot {
                        Ok(s) => s,
                        Err(e) => return done(Err(e)),
                    };
                    if !save {
                        return done(Ok(snapshot));
                    }
                    done(save_snapshot(&snapshot).map(|path| json!({ "saved": path, "count": snapshot["cookies"].as_array().map(Vec::len) })))
                }));
            }
            CookieRequest::Import { snapshot, replace } => self.restore(snapshot, replace, done),
            CookieRequest::Sites => {
                self.jar.sites(Box::new(move |sites| {
                    done(sites.map(|mut sites| {
                        sites.sort_by(|a, b| a.site.cmp(&b.site));
                        json!({ "count": sites.len(), "sites": sites })
                    }))
                }));
            }
            CookieRequest::Rules { scope } => done(self.rules_json(scope.as_deref())),
            CookieRequest::SetRule { domain, policy, scope } => {
                let Some(site) = normalize_domain(&domain) else {
                    return done(Err(format!("{:?} isn't a domain", domain)));
                };
                let scope = match self.scope_arg(scope.as_deref()) {
                    Ok(s) => s,
                    Err(e) => return done(Err(e)),
                };
                let target = scope.clone();
                self.edit_rules(&scope, move |rules| {
                    rules.set_rule(&target, &site, policy);
                    Ok(())
                }, done);
            }
            CookieRequest::RemoveRule { domain, scope } => {
                let site = normalize_domain(&domain).unwrap_or(domain);
                let scope = match self.scope_arg(scope.as_deref()) {
                    Ok(s) => s,
                    Err(e) => return done(Err(e)),
                };
                let target = scope.clone();
                self.edit_rules(&scope, move |rules| {
                    if rules.remove_rule(&target, &site) { Ok(()) } else { Err(format!("no {} rule for {}", target, site)) }
                }, done);
            }
            CookieRequest::SetDefault { policy, scope } => {
                let scope = match self.scope_arg(scope.as_deref()) {
                    Ok(s) => s,
                    Err(e) => return done(Err(e)),
                };
                let target = scope.clone();
                self.edit_rules(&scope, move |rules| rules.set_default(&target, policy), done);
            }
            CookieRequest::SetAdmin { profile, admin } => {
                if !self.is_admin() {
                    return done(Err(format!("profile {} isn't an admin, so it can't change who is", self.profile.label())));
                }
                if !valid_profile_name(&profile) {
                    return done(Err(format!("{:?} isn't a profile name", profile)));
                }
                // Global is the scope only an admin may edit, so this check passes.
                self.edit_rules(GLOBAL_SCOPE, move |rules| {
                    rules.admin_profiles.retain(|p| *p != profile);
                    if admin {
                        rules.admin_profiles.push(profile);
                        rules.admin_profiles.sort();
                    }
                    Ok(())
                }, done);
            }
            CookieRequest::Sweep => {
                self.sweep(Sweep::Change, Some(Box::new(move |n| done(n.map(|n| json!({ "deleted": n }))))));
            }
            CookieRequest::FixtureSave { name, filter, full } => {
                let path = match self.fixture_path(&name) {
                    Ok(p) => p,
                    Err(e) => return done(Err(e)),
                };
                self.snapshot(filter, None, full, Box::new(move |snapshot| {
                    let snapshot = match snapshot {
                        Ok(s) => s,
                        Err(e) => return done(Err(e)),
                    };
                    let write = path
                        .parent()
                        .map(std::fs::create_dir_all)
                        .unwrap_or(Ok(()))
                        .and_then(|_| std::fs::write(&path, serde_json::to_string_pretty(&snapshot).unwrap_or_default()));
                    done(write.map_err(|e| format!("couldn't write {}: {}", path.display(), e)).map(|_| json!({
                        "fixture": name,
                        "path": path.to_string_lossy(),
                        "count": snapshot["count"],
                        "full": snapshot.get("webkit_data").is_some(),
                    })))
                }));
            }
            CookieRequest::FixtureLoad { name, replace } => match self.read_fixture(&name) {
                Ok(snapshot) => self.restore(snapshot, replace, Box::new(move |r| {
                    done(r.map(|mut v| {
                        v["fixture"] = json!(name);
                        v
                    }))
                })),
                Err(e) => done(Err(e)),
            },
            CookieRequest::FixtureList => {
                let mut fixtures: Vec<Value> = std::fs::read_dir(&self.fixture_dir)
                    .into_iter()
                    .flatten()
                    .filter_map(|e| e.ok())
                    .filter_map(|e| {
                        let path = e.path();
                        let name = path.file_stem()?.to_str()?.to_string();
                        if path.extension()? != "json" {
                            return None;
                        }
                        let snapshot: Value = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
                        Some(json!({
                            "name": name,
                            "count": snapshot["cookies"].as_array().map(Vec::len),
                            "full": snapshot.get("webkit_data").is_some(),
                            "exported_at": snapshot["exported_at"],
                            "profile": snapshot["profile"],
                        }))
                    })
                    .collect();
                fixtures.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
                done(Ok(json!({ "dir": self.fixture_dir.to_string_lossy(), "fixtures": fixtures })))
            }
            CookieRequest::FixtureDelete { name } => {
                done(self.fixture_path(&name).and_then(|path| {
                    std::fs::remove_file(&path).map_err(|e| format!("no fixture {} ({})", name, e))?;
                    Ok(json!({ "deleted": name }))
                }))
            }
            CookieRequest::Diff { a, b } => {
                let keeper = self.clone();
                self.resolve_side(a, Box::new(move |a| {
                    let a = match a {
                        Ok(a) => a,
                        Err(e) => return done(Err(format!("a: {}", e))),
                    };
                    keeper.resolve_side(b, Box::new(move |b| {
                        done(b.map_err(|e| format!("b: {}", e)).map(|b| {
                            let mut diff = diff_cookies(&a, &b);
                            // Values stay out of diffs, as out of the log.
                            for c in diff.added.iter_mut().chain(diff.removed.iter_mut()) {
                                c.value.clear();
                            }
                            for c in diff.changed.iter_mut() {
                                c.cookie.value.clear();
                            }
                            json!(diff)
                        }))
                    }));
                }));
            }
            CookieRequest::Events { since } => {
                let keeper = self.clone();
                let since = since.unwrap_or(0);
                if self.log.borrow().last.is_none() {
                    // First ask: take the baseline now; changes from here on are logged.
                    self.update_log(Some(Box::new(move || done(Ok(keeper.events_json(since))))));
                } else {
                    done(Ok(self.events_json(since)));
                }
            }
        }
    }

    fn delete_where(&self, keep_if: impl Fn(&CookieRecord) -> bool + 'static, done: Done<Value>) {
        let jar = self.jar.clone();
        self.jar.all(Box::new(move |all| {
            let gone: Vec<CookieRecord> = match all {
                Ok(all) => all.into_iter().filter(|c| keep_if(c)).collect(),
                Err(e) => return done(Err(e)),
            };
            if gone.is_empty() {
                return done(Ok(json!({ "deleted": 0 })));
            }
            jar.delete(gone, Box::new(move |n| done(n.map(|n| json!({ "deleted": n })))));
        }));
    }
}

/// `jar.restore_data`, as a step that runs later.
fn jar_restore(jar: &Rc<dyn Jar>, bytes: Vec<u8>) -> impl FnOnce(Done<()>) {
    let jar = jar.clone();
    move |done| jar.restore_data(bytes, done)
}

/// Cookies grouped by site, each group with the policy its domain gets in
/// this profile.
fn list_json(mut cookies: Vec<CookieRecord>, rules: &CookieSettings, scope: &str, profile: Value) -> Value {
    cookies.sort_by(|a, b| site_of(&a.domain).cmp(&site_of(&b.domain)).then(a.domain.cmp(&b.domain)).then(a.name.cmp(&b.name)));
    let mut groups: Vec<Value> = Vec::new();
    for cookie in &cookies {
        let site = site_of(&cookie.domain);
        if groups.last().map(|g| g["site"] != site).unwrap_or(true) {
            groups.push(json!({ "site": site, "policy": rules.policy_for(scope, &site), "cookies": [] }));
        }
        if let Some(Value::Array(list)) = groups.last_mut().map(|g| &mut g["cookies"]) {
            list.push(serde_json::to_value(cookie).unwrap_or(Value::Null));
        }
    }
    json!({
        "count": cookies.len(),
        "sites": groups,
        "default_policy": rules.default_for(scope).0,
        "profile": profile,
        "now": chrono::Utc::now().timestamp(),
    })
}

/// Data stores left by `--ephemeral` runs, removed at the next launch.
pub fn ephemeral_stores_path() -> PathBuf {
    super::session::default_session_path().with_file_name("ephemeral-stores.json")
}

/// Can tabs have their own data store here (`--profile`, `--ephemeral`)?
/// WebKit added per-identifier stores in macOS 14.
pub fn profiles_supported() -> bool {
    #[cfg(target_os = "macos")]
    {
        mac::profiles_supported()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

pub fn default_snapshot_dir() -> PathBuf {
    super::session::default_session_path().with_file_name("cookie-snapshots")
}

fn save_snapshot(snapshot: &Value) -> Result<String, String> {
    let dir = default_snapshot_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("couldn't create {}: {}", dir.display(), e))?;
    let path = dir.join(format!("cookies-{}.json", chrono::Local::now().format("%Y%m%d-%H%M%S")));
    let text = serde_json::to_string_pretty(snapshot).map_err(|e| e.to_string())?;
    std::fs::write(&path, text).map_err(|e| format!("couldn't write {}: {}", path.display(), e))?;
    Ok(path.to_string_lossy().to_string())
}

thread_local! {
    /// The UI thread's keeper, once the window exists (none when headless).
    static KEEPER: RefCell<Option<Rc<Keeper>>> = const { RefCell::new(None) };
}

pub fn install(keeper: Rc<Keeper>) {
    KEEPER.with(|k| *k.borrow_mut() = Some(keeper));
}

/// The keeper, on the UI thread once the window is up.
pub fn keeper() -> Option<Rc<Keeper>> {
    KEEPER.with(|k| k.borrow().clone())
}

thread_local! {
    /// Keepers of the jars tabs have used this run, by jar name: each sweeps
    /// and watches its own store under its own scope's rules.
    static JAR_KEEPERS: RefCell<BTreeMap<String, Rc<Keeper>>> = const { RefCell::new(BTreeMap::new()) };
}

/// The keeper for jar `name`, whose store and rules are `profile`'s: the
/// window's own when it's the same store, else one made (and swept, and
/// watched) the first time it's asked for.
pub fn jar_keeper(name: &str, profile: &Profile) -> Result<Rc<Keeper>, String> {
    let window = keeper().ok_or_else(|| UNAVAILABLE.to_string())?;
    if profile.store_id == window.profile.store_id {
        return Ok(window);
    }
    if let Some(existing) = JAR_KEEPERS.with(|k| k.borrow().get(name).cloned()) {
        return Ok(existing);
    }
    let keeper = window.for_jar(profile.clone()).ok_or_else(|| UNAVAILABLE.to_string())?;
    keeper.sweep(Sweep::Boundary, None);
    #[cfg(target_os = "macos")]
    {
        let watcher = keeper.clone();
        if let Err(e) = watch_changes(profile.store_id, Box::new(move || watcher.on_store_change())) {
            tracing::warn!("Cookie block rules won't apply as cookies arrive in jar {}: {}", name, e);
        }
    }
    JAR_KEEPERS.with(|k| k.borrow_mut().insert(name.to_string(), keeper.clone()));
    Ok(keeper)
}

/// Stop keeping jar `name` (it's being thrown away or deleted).
pub fn drop_jar_keeper(name: &str) {
    if let Some(keeper) = JAR_KEEPERS.with(|k| k.borrow_mut().remove(name)) {
        #[cfg(target_os = "macos")]
        unwatch_changes(keeper.profile.store_id);
        let _ = keeper;
    }
}

/// Every keeper: the window's, then each jar's.
pub fn all_keepers() -> Vec<Rc<Keeper>> {
    let mut all: Vec<Rc<Keeper>> = keeper().into_iter().collect();
    JAR_KEEPERS.with(|k| all.extend(k.borrow().values().cloned()));
    all
}

/// Take a store off the remove-at-next-launch list: it's gone already.
pub fn unlist_store(id: [u8; 16]) {
    let file = ephemeral_stores_path();
    let Some(mut listed) = std::fs::read_to_string(&file).ok().and_then(|t| serde_json::from_str::<Vec<String>>(&t).ok()) else {
        return;
    };
    let id = uuid_string(&id);
    let before = listed.len();
    listed.retain(|s| *s != id);
    if listed.len() != before {
        let _ = std::fs::write(&file, serde_json::to_string_pretty(&listed).unwrap_or_default());
    }
}

/// List a store to be removed when Tinker next starts (the ephemeral-stores
/// list): a throwaway jar's, or one WebKit wouldn't remove while in use.
pub fn remove_store_at_next_launch(id: [u8; 16]) {
    let file = ephemeral_stores_path();
    let mut listed: Vec<String> = std::fs::read_to_string(&file)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let id = uuid_string(&id);
    if !listed.contains(&id) {
        listed.push(id);
        if let Some(dir) = file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Err(e) = std::fs::write(&file, serde_json::to_string_pretty(&listed).unwrap_or_default()) {
            tracing::warn!("Couldn't list a store for removal at the next launch: {}", e);
        }
    }
}

/// Why there's no jar, for callers to report.
pub const UNAVAILABLE: &str = if cfg!(target_os = "macos") {
    "the cookie jar isn't ready (no window yet, or running headless)"
} else {
    "cookie management is macOS-only for now: wry's cookie calls block the UI thread on other platforms"
};

/// The platform's jar for a profile, where there is one.
pub fn platform_jar(profile: &Profile) -> Option<Rc<dyn Jar>> {
    #[cfg(target_os = "macos")]
    {
        Some(Rc::new(mac::MacJar { store_id: profile.store_id }))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = profile;
        None
    }
}

#[cfg(target_os = "macos")]
pub use mac::{forget_old_ephemeral_stores, pump_until, remove_store, unwatch_changes, watch_changes};

#[cfg(target_os = "macos")]
mod mac {
    //! WebKit's store, through the objc2 bindings wry itself uses.

    use std::cell::RefCell;
    use std::ptr::NonNull;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
    use objc2::{define_class, msg_send, DefinedClass, MainThreadMarker, MainThreadOnly};
    use objc2_foundation::{ns_string, NSArray, NSData, NSDate, NSDictionary, NSError, NSHTTPCookie, NSRunLoop, NSString, NSURL, NSUUID};
    use objc2_web_kit::{WKHTTPCookieStore, WKHTTPCookieStoreObserver, WKWebsiteDataRecord, WKWebsiteDataStore};

    use super::{domain_matches, CookieRecord, Done, Jar, SiteData};

    pub struct MacJar {
        pub store_id: Option<[u8; 16]>,
    }

    fn main_thread() -> Result<MainThreadMarker, String> {
        MainThreadMarker::new().ok_or_else(|| "the cookie jar is UI-thread only".to_string())
    }

    fn store_for(store_id: Option<[u8; 16]>) -> Result<Retained<WKWebsiteDataStore>, String> {
        let mtm = main_thread()?;
        // SAFETY: on the main thread; both return a live store.
        Ok(unsafe {
            match store_id {
                Some(id) => WKWebsiteDataStore::dataStoreForIdentifier(&NSUUID::from_bytes(id), mtm),
                None => WKWebsiteDataStore::defaultDataStore(mtm),
            }
        })
    }

    fn record_from(cookie: &NSHTTPCookie) -> CookieRecord {
        let expires = if cookie.isSessionOnly() {
            None
        } else {
            cookie.expiresDate().map(|d| d.timeIntervalSince1970() as i64)
        };
        CookieRecord {
            name: cookie.name().to_string(),
            value: cookie.value().to_string(),
            domain: cookie.domain().to_string(),
            path: cookie.path().to_string(),
            expires,
            secure: cookie.isSecure(),
            http_only: cookie.isHTTPOnly(),
            same_site: cookie.sameSitePolicy().map(|s| s.to_string().to_ascii_lowercase()),
        }
    }

    /// A cookie WebKit will take, parsed by Foundation from the Set-Cookie
    /// header the cookie would have arrived in.
    fn cookie_to_ns(cookie: &CookieRecord) -> Result<Retained<NSHTTPCookie>, String> {
        let header = NSString::from_str(&cookie.set_cookie_header());
        let fields = NSDictionary::from_slices(&[ns_string!("Set-Cookie")], &[&*header]);
        let url = NSURL::URLWithString(&NSString::from_str(&cookie.origin_url()))
            .ok_or_else(|| format!("cookie {}: {} isn't a usable domain", cookie.name, cookie.domain))?;
        NSHTTPCookie::cookiesWithResponseHeaderFields_forURL(&fields, &url)
            .to_vec()
            .into_iter()
            .next()
            .ok_or_else(|| format!("WebKit rejected cookie {} for {}", cookie.name, cookie.domain))
    }

    /// Every cookie in the store, as WebKit's own objects (deleting needs them).
    fn with_all(store_id: Option<[u8; 16]>, then: impl FnOnce(Result<Vec<Retained<NSHTTPCookie>>, String>) + 'static) {
        let store = match store_for(store_id) {
            Ok(s) => s,
            Err(e) => return then(Err(e)),
        };
        let then = RefCell::new(Some(then));
        let block = RcBlock::new(move |list: NonNull<NSArray<NSHTTPCookie>>| {
            // SAFETY: WebKit passes a valid array.
            let list = unsafe { list.as_ref() }.to_vec();
            if let Some(then) = then.borrow_mut().take() {
                then(Ok(list));
            }
        });
        // SAFETY: main thread (store_for checked); the block outlives the call.
        unsafe { store.httpCookieStore().getAllCookies(&block) };
    }

    /// Run `count` completions; `done` gets `count` when the last one lands.
    fn countdown(count: usize, done: Done<usize>) -> RcBlock<dyn Fn()> {
        let left = Rc::new(std::cell::Cell::new(count));
        let done = Rc::new(RefCell::new(Some(done)));
        RcBlock::new(move || {
            left.set(left.get().saturating_sub(1));
            if left.get() == 0 {
                if let Some(done) = done.borrow_mut().take() {
                    done(Ok(count));
                }
            }
        })
    }

    fn short_type(t: &str) -> String {
        t.strip_prefix("WKWebsiteDataType").unwrap_or(t).to_string()
    }

    fn with_records(store_id: Option<[u8; 16]>, then: impl FnOnce(Result<Vec<Retained<WKWebsiteDataRecord>>, String>) + 'static) {
        let (store, mtm) = match store_for(store_id).and_then(|s| main_thread().map(|m| (s, m))) {
            Ok(v) => v,
            Err(e) => return then(Err(e)),
        };
        let then = RefCell::new(Some(then));
        let block = RcBlock::new(move |records: NonNull<NSArray<WKWebsiteDataRecord>>| {
            // SAFETY: WebKit passes a valid array.
            let records = unsafe { records.as_ref() }.to_vec();
            if let Some(then) = then.borrow_mut().take() {
                then(Ok(records));
            }
        });
        // SAFETY: main thread; the block outlives the call.
        unsafe { store.fetchDataRecordsOfTypes_completionHandler(&WKWebsiteDataStore::allWebsiteDataTypes(mtm), &block) };
    }

    /// The kinds of data a full snapshot carries. WebKit's fetchDataOfTypes
    /// refuses the rest by name (checked on macOS 27: cookies, session storage,
    /// IndexedDB and service workers are all refused). Cookies travel in the
    /// snapshot's own list instead.
    fn snapshot_types() -> Retained<objc2_foundation::NSSet<NSString>> {
        use objc2_web_kit::{
            WKWebsiteDataTypeLocalStorage,
        };
        // SAFETY: WebKit's constant strings.
        unsafe {
            objc2_foundation::NSSet::from_slice(&[
                WKWebsiteDataTypeLocalStorage,
            ])
        }
    }

    /// Does this store answer `selector`? (fetchDataOfTypes and restoreData
    /// arrived in macOS 15.2; older WebKit would throw.)
    fn store_responds(store: &WKWebsiteDataStore, selector: objc2::runtime::Sel) -> bool {
        // SAFETY: respondsToSelector: on a live object.
        unsafe { msg_send![store, respondsToSelector: selector] }
    }

    impl Jar for MacJar {
        fn fetch_data(&self, done: Done<Vec<u8>>) {
            let (store, mtm) = match store_for(self.store_id).and_then(|s| main_thread().map(|m| (s, m))) {
                Ok(v) => v,
                Err(e) => return done(Err(e)),
            };
            if !store_responds(&store, objc2::sel!(fetchDataOfTypes:completionHandler:)) {
                return done(Err(super::FULL_UNSUPPORTED.to_string()));
            }
            let done = RefCell::new(Some(done));
            let block = RcBlock::new(move |data: *mut NSData, error: *mut NSError| {
                let Some(done) = done.borrow_mut().take() else { return };
                // SAFETY: WebKit passes valid objects or null.
                match (unsafe { data.as_ref() }, unsafe { error.as_ref() }) {
                    (_, Some(error)) => done(Err(format!("WebKit couldn't serialize the store: {}", error.localizedDescription()))),
                    (Some(data), None) => done(Ok(data.to_vec())),
                    (None, None) => done(Err("WebKit returned no store data".to_string())),
                }
            });
            // SAFETY: main thread; the block outlives the call.
            let _ = mtm;
            unsafe { store.fetchDataOfTypes_completionHandler(&snapshot_types(), &block) };
        }

        fn restore_data(&self, data: Vec<u8>, done: Done<()>) {
            let store = match store_for(self.store_id) {
                Ok(s) => s,
                Err(e) => return done(Err(e)),
            };
            if !store_responds(&store, objc2::sel!(restoreData:completionHandler:)) {
                return done(Err(super::FULL_UNSUPPORTED.to_string()));
            }
            let done = RefCell::new(Some(done));
            let block = RcBlock::new(move |error: *mut NSError| {
                let Some(done) = done.borrow_mut().take() else { return };
                // SAFETY: null or a valid NSError.
                match unsafe { error.as_ref() } {
                    Some(error) => done(Err(format!("WebKit couldn't restore the store: {}", error.localizedDescription()))),
                    None => done(Ok(())),
                }
            });
            let data = NSData::with_bytes(&data);
            // SAFETY: main thread; the block outlives the call.
            unsafe { store.restoreData_completionHandler(&data, &block) };
        }

        fn all(&self, done: Done<Vec<CookieRecord>>) {
            with_all(self.store_id, move |all| done(all.map(|all| all.iter().map(|c| record_from(c)).collect())));
        }

        fn set(&self, cookies: Vec<CookieRecord>, done: Done<usize>) {
            let ns: Result<Vec<_>, String> = cookies.iter().map(cookie_to_ns).collect();
            let (ns, store) = match ns.and_then(|ns| store_for(self.store_id).map(|s| (ns, s))) {
                Ok(v) => v,
                Err(e) => return done(Err(e)),
            };
            if ns.is_empty() {
                return done(Ok(0));
            }
            let finished = countdown(ns.len(), done);
            // SAFETY: main thread; the block is retained by WebKit until it runs.
            let jar = unsafe { store.httpCookieStore() };
            for cookie in &ns {
                unsafe { jar.setCookie_completionHandler(cookie, Some(&finished)) };
            }
        }

        fn delete(&self, cookies: Vec<CookieRecord>, done: Done<usize>) {
            let store_id = self.store_id;
            with_all(store_id, move |all| {
                let (all, store) = match all.and_then(|all| store_for(store_id).map(|s| (all, s))) {
                    Ok(v) => v,
                    Err(e) => return done(Err(e)),
                };
                let doomed: Vec<_> = all
                    .into_iter()
                    .filter(|ns| {
                        let record = record_from(ns);
                        cookies.iter().any(|c| c.same_slot(&record))
                    })
                    .collect();
                if doomed.is_empty() {
                    return done(Ok(0));
                }
                let finished = countdown(doomed.len(), done);
                // SAFETY: main thread; the block is retained by WebKit until it runs.
                let jar = unsafe { store.httpCookieStore() };
                for cookie in &doomed {
                    unsafe { jar.deleteCookie_completionHandler(cookie, Some(&finished)) };
                }
            });
        }

        fn sites(&self, done: Done<Vec<SiteData>>) {
            with_records(self.store_id, move |records| {
                done(records.map(|records| {
                    records
                        .iter()
                        .map(|r| {
                            // SAFETY: plain property reads.
                            let (name, types) = unsafe { (r.displayName(), r.dataTypes()) };
                            let mut types: Vec<String> = types.to_vec().iter().map(|t| short_type(&t.to_string())).collect();
                            types.sort();
                            SiteData { site: name.to_string(), types }
                        })
                        .collect()
                }))
            });
        }

        fn remove_site_data(&self, site: Option<String>, done: Done<Vec<String>>) {
            let store_id = self.store_id;
            let (store, mtm) = match store_for(store_id).and_then(|s| main_thread().map(|m| (s, m))) {
                Ok(v) => v,
                Err(e) => return done(Err(e)),
            };
            let done = Rc::new(RefCell::new(Some(done)));
            let Some(site) = site else {
                let done = done.clone();
                let block = RcBlock::new(move || {
                    if let Some(done) = done.borrow_mut().take() {
                        done(Ok(vec!["*".to_string()]));
                    }
                });
                // SAFETY: main thread; the block outlives the call.
                unsafe {
                    store.removeDataOfTypes_modifiedSince_completionHandler(
                        &WKWebsiteDataStore::allWebsiteDataTypes(mtm),
                        &NSDate::dateWithTimeIntervalSince1970(0.0),
                        &block,
                    )
                };
                return;
            };
            with_records(store_id, move |records| {
                let records = match records {
                    Ok(r) => r,
                    Err(e) => {
                        if let Some(done) = done.borrow_mut().take() {
                            done(Err(e));
                        }
                        return;
                    }
                };
                // Records are per site (google.com); match a subdomain to its
                // site's record and a site to its subdomains' records.
                let hits: Vec<Retained<WKWebsiteDataRecord>> = records
                    .into_iter()
                    .filter(|r| {
                        let name = unsafe { r.displayName() }.to_string();
                        domain_matches(&name, &site) || domain_matches(&site, &name)
                    })
                    .collect();
                let names: Vec<String> = hits.iter().map(|r| unsafe { r.displayName() }.to_string()).collect();
                if hits.is_empty() {
                    if let Some(done) = done.borrow_mut().take() {
                        done(Ok(names));
                    }
                    return;
                }
                let finished = {
                    let done = done.clone();
                    RcBlock::new(move || {
                        if let Some(done) = done.borrow_mut().take() {
                            done(Ok(names.clone()));
                        }
                    })
                };
                let list = NSArray::from_retained_slice(&hits);
                // SAFETY: main thread; the block outlives the call.
                unsafe {
                    store.removeDataOfTypes_forDataRecords_completionHandler(
                        &WKWebsiteDataStore::allWebsiteDataTypes(mtm),
                        &list,
                        &finished,
                    )
                };
            });
        }
    }

    pub fn profiles_supported() -> bool {
        use objc2::{sel, ClassType};
        let class = WKWebsiteDataStore::class();
        // SAFETY: respondsToSelector: on a class object.
        unsafe { msg_send![class, respondsToSelector: sel!(dataStoreForIdentifier:)] }
    }

    /// Run the UI thread's run loop until `finished` says so, at most `limit`.
    /// For quitting, when the event loop won't turn again to deliver WebKit's
    /// completions.
    pub fn pump_until(finished: impl Fn() -> bool, limit: Duration) {
        let start = Instant::now();
        let run_loop = NSRunLoop::mainRunLoop();
        while !finished() && start.elapsed() < limit {
            let until = NSDate::dateWithTimeIntervalSinceNow(0.01);
            run_loop.acceptInputForMode_beforeDate(ns_string!("kCFRunLoopDefaultMode"), &until);
        }
    }

    pub struct ObserverIvars {
        on_change: Box<dyn Fn()>,
    }

    define_class!(
        // SAFETY: NSObject has no subclassing requirements; no Drop impl.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "TinkerCookieObserver"]
        #[ivars = ObserverIvars]
        struct CookieObserver;

        unsafe impl NSObjectProtocol for CookieObserver {}

        unsafe impl WKHTTPCookieStoreObserver for CookieObserver {
            #[unsafe(method(cookiesDidChangeInCookieStore:))]
            unsafe fn cookies_did_change(&self, _store: &WKHTTPCookieStore) {
                (self.ivars().on_change)();
            }
        }
    );

    thread_local! {
        /// The stores hold their observers weakly: this keeps ours alive, one
        /// per store (the window's, and each jar's).
        static OBSERVERS: RefCell<std::collections::HashMap<Option<[u8; 16]>, Retained<CookieObserver>>> =
            RefCell::new(std::collections::HashMap::new());
    }

    /// Call `on_change` whenever the store's cookies change. A store already
    /// watched gets the new callback instead of the old one.
    pub fn watch_changes(store_id: Option<[u8; 16]>, on_change: Box<dyn Fn()>) -> Result<(), String> {
        let mtm = main_thread()?;
        unwatch_changes(store_id);
        let store = store_for(store_id)?;
        let observer = CookieObserver::alloc(mtm).set_ivars(ObserverIvars { on_change });
        // SAFETY: NSObject's init on a freshly allocated instance.
        let observer: Retained<CookieObserver> = unsafe { msg_send![super(observer), init] };
        // SAFETY: main thread; OBSERVERS keeps the observer alive.
        unsafe { store.httpCookieStore().addObserver(ProtocolObject::from_ref(&*observer)) };
        OBSERVERS.with(|slot| slot.borrow_mut().insert(store_id, observer));
        Ok(())
    }

    /// Stop watching a store.
    pub fn unwatch_changes(store_id: Option<[u8; 16]>) {
        let Some(observer) = OBSERVERS.with(|slot| slot.borrow_mut().remove(&store_id)) else { return };
        if let Ok(store) = store_for(store_id) {
            // SAFETY: main thread; the observer was added to this store.
            unsafe { store.httpCookieStore().removeObserver(ProtocolObject::from_ref(&*observer)) };
        }
    }

    /// Remove a store and everything in it. WebKit refuses while a view (or
    /// the web process behind a just-closed one) still uses it.
    pub fn remove_store(id: [u8; 16], done: Box<dyn FnOnce(Result<(), String>)>) {
        let mtm = match main_thread() {
            Ok(mtm) => mtm,
            Err(e) => return done(Err(e)),
        };
        let done = RefCell::new(Some(done));
        let block = RcBlock::new(move |error: *mut NSError| {
            // SAFETY: null or a valid NSError.
            let result = match unsafe { error.as_ref() } {
                Some(error) => Err(error.localizedDescription().to_string()),
                None => Ok(()),
            };
            if let Some(done) = done.borrow_mut().take() {
                done(result);
            }
        });
        // SAFETY: main thread; the block outlives the call.
        unsafe { WKWebsiteDataStore::removeDataStoreForIdentifier_completionHandler(&NSUUID::from_bytes(id), &block, mtm) };
    }

    /// Remove the data stores earlier `--ephemeral` runs left behind (the
    /// ids in `file`), except `keep`. A store still in use (another Tinker
    /// running ephemeral) refuses and stays listed.
    pub fn forget_old_ephemeral_stores(file: std::path::PathBuf, keep: Option<[u8; 16]>) {
        let Ok(mtm) = main_thread() else { return };
        let listed: Vec<String> = std::fs::read_to_string(&file)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let keep_s = keep.map(|id| super::uuid_string(&id));
        let mut still: Vec<String> = listed.iter().filter(|s| Some(*s) == keep_s.as_ref()).cloned().collect();
        if let Some(ref k) = keep_s {
            if !still.contains(k) {
                still.push(k.clone());
            }
        }
        let still = Rc::new(RefCell::new(still));
        let write = {
            let file = file.clone();
            move |list: &Vec<String>| {
                if let Some(dir) = file.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                let _ = std::fs::write(&file, serde_json::to_string_pretty(list).unwrap_or_default());
            }
        };
        write(&still.borrow());
        for old in listed.into_iter().filter(|s| Some(s) != keep_s.as_ref()) {
            let Some(id) = super::parse_uuid(&old) else { continue };
            let still = still.clone();
            let write = write.clone();
            let block = RcBlock::new(move |error: *mut NSError| {
                // SAFETY: null or a valid NSError.
                if let Some(error) = unsafe { error.as_ref() } {
                    tracing::debug!("Ephemeral store {} not removed yet: {}", old, error.localizedDescription());
                    still.borrow_mut().push(old.clone());
                    write(&still.borrow());
                } else {
                    tracing::info!("Removed ephemeral cookie store {}", old);
                }
            });
            // SAFETY: main thread; the block outlives the call.
            unsafe { WKWebsiteDataStore::removeDataStoreForIdentifier_completionHandler(&NSUUID::from_bytes(id), &block, mtm) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_renamed_jar_keeps_its_store_and_its_old_name_gets_a_new_one() {
        let dir = std::env::temp_dir().join(format!("tinker-jar-rename-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let colour = ensure_jar_in(&dir, "wos31");
        let store = jar_store_in(&dir, "wos31");
        assert_eq!(store, store_id_for("wos31"));

        // Renamed: the directory moves and records the store it had.
        std::fs::rename(dir.join("wos31"), dir.join("wos33")).unwrap();
        set_jar_store_in(&dir, "wos33", store).unwrap();
        assert_eq!(jar_store_in(&dir, "wos33"), store, "same sign-ins under the new name");
        assert_eq!(saved_jar_colour(&dir, "wos33").as_deref(), Some(colour.as_str()), "colour kept");

        // A new jar under the old name must not land in that store.
        ensure_jar_in(&dir, "wos31");
        let fresh = jar_store_in(&dir, "wos31");
        assert_ne!(fresh, store);
        assert_eq!(jar_store_in(&dir, "wos31"), fresh, "and keeps the one it got");
        // An unrelated new jar still uses its name's store.
        ensure_jar_in(&dir, "wos32");
        assert_eq!(jar_store_in(&dir, "wos32"), store_id_for("wos32"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rules_follow_a_renamed_profile() {
        let mut rules = CookieSettings::default();
        rules.set_rule("profile:wos31", "google.com", Policy::Keep);
        rules.set_rule("global", "ads.example", Policy::Block);
        rules.set_default("profile:wos31", Some(Policy::Session)).unwrap();
        rules.admin_profiles.push("wos31".to_string());
        assert_eq!(rules.rename_profile("wos31", "wos33"), 3);
        assert_eq!(rules.policy_for("profile:wos33", "google.com"), Policy::Keep);
        assert_eq!(rules.default_for("profile:wos33").0, Policy::Session);
        assert_eq!(rules.admin_profiles, vec!["wos33"]);
        assert!(rules.rules.iter().all(|r| r.scope != "profile:wos31"));
        assert!(rules.rules.iter().any(|r| r.scope == "global"), "other scopes untouched");
    }

    #[test]
    fn jars_get_different_colours_that_stay_put() {
        let dir = std::env::temp_dir().join(format!("tinker-jar-colours-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // Reading a jar nobody has made writes nothing.
        jar_colour_in(&dir, "ghost");
        assert!(!dir.join("ghost").exists());
        let first: Vec<String> = ["wos31", "wos32", "wos33"].iter().map(|n| ensure_jar_in(&dir, n)).collect();
        assert_eq!(first, vec!["#4cc9f0", "#f72585", "#ffd166"]);
        assert_eq!(known_jars_in(&dir), vec!["wos31", "wos32", "wos33"]);
        assert_eq!(ensure_jar_in(&dir, "wos32"), "#f72585");
        // Asked again, in another order: the same colours.
        assert_eq!(jar_colour_in(&dir, "wos33"), "#ffd166");
        assert_eq!(jar_colour_in(&dir, "wos31"), "#4cc9f0");
        // A hand-edited colour is kept; one that isn't a colour is replaced.
        std::fs::write(dir.join("wos32").join("jar.json"), r##"{"colour":"#123abc"}"##).unwrap();
        assert_eq!(jar_colour_in(&dir, "wos32"), "#123abc");
        // One that isn't a colour is never used: a new one replaces it.
        std::fs::write(dir.join("wos32").join("jar.json"), r#"{"colour":"red;background:url(x)"}"#).unwrap();
        assert!(jar_colour_in(&dir, "wos32").starts_with('#'));
        assert_eq!(ensure_jar_in(&dir, "wos32"), "#f72585");
        assert_eq!(jar_colour_in(&dir, DEFAULT_JAR), DEFAULT_JAR_COLOUR);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An in-memory jar that answers at once.
    #[derive(Default)]
    struct MemJar {
        cookies: RefCell<Vec<CookieRecord>>,
        sites: RefCell<Vec<SiteData>>,
    }

    impl Jar for MemJar {
        fn all(&self, done: Done<Vec<CookieRecord>>) {
            let all = self.cookies.borrow().clone();
            done(Ok(all))
        }
        fn set(&self, cookies: Vec<CookieRecord>, done: Done<usize>) {
            let n = cookies.len();
            let mut jar = self.cookies.borrow_mut();
            for c in cookies {
                jar.retain(|old| !old.same_slot(&c));
                jar.push(c);
            }
            drop(jar);
            done(Ok(n))
        }
        fn delete(&self, cookies: Vec<CookieRecord>, done: Done<usize>) {
            let mut jar = self.cookies.borrow_mut();
            let before = jar.len();
            jar.retain(|old| !cookies.iter().any(|c| c.same_slot(old)));
            let n = before - jar.len();
            drop(jar);
            done(Ok(n))
        }
        fn sites(&self, done: Done<Vec<SiteData>>) {
            let sites = self.sites.borrow().clone();
            done(Ok(sites))
        }
        fn remove_site_data(&self, site: Option<String>, done: Done<Vec<String>>) {
            let mut sites = self.sites.borrow_mut();
            let gone: Vec<String> = sites
                .iter()
                .filter(|s| site.as_ref().is_none_or(|site| domain_matches(&s.site, site) || domain_matches(site, &s.site)))
                .map(|s| s.site.clone())
                .collect();
            sites.retain(|s| !gone.contains(&s.site));
            drop(sites);
            done(Ok(gone))
        }
    }

    fn cookie(name: &str, domain: &str) -> CookieRecord {
        CookieRecord {
            name: name.into(),
            value: format!("{}-value", name),
            domain: domain.into(),
            path: "/".into(),
            expires: Some(4_102_444_800),
            secure: true,
            http_only: false,
            same_site: None,
        }
    }

    fn keeper_with(cookies: Vec<CookieRecord>) -> (Rc<Keeper>, Rc<MemJar>) {
        let jar = Rc::new(MemJar::default());
        *jar.cookies.borrow_mut() = cookies;
        *jar.sites.borrow_mut() = vec![
            SiteData { site: "google.com".into(), types: vec!["Cookies".into(), "LocalStorage".into()] },
            SiteData { site: "madnessinteractive.cc".into(), types: vec!["IndexedDBDatabases".into()] },
        ];
        let keeper = Keeper::new(jar.clone(), Arc::new(Mutex::new(Settings::default())), None, Profile::default());
        (keeper, jar)
    }

    /// Run a request against a synchronous jar and return its answer.
    fn ask(keeper: &Rc<Keeper>, request: Value) -> Result<Value, String> {
        let out = Rc::new(RefCell::new(None));
        let slot = out.clone();
        keeper.handle(request, Box::new(move |r| *slot.borrow_mut() = Some(r)));
        let answer = out.borrow_mut().take().expect("answered synchronously");
        answer
    }

    fn names(jar: &MemJar) -> Vec<String> {
        let mut n: Vec<String> = jar.cookies.borrow().iter().map(|c| format!("{}@{}", c.name, c.domain)).collect();
        n.sort();
        n
    }

    fn google_and_friends() -> Vec<CookieRecord> {
        vec![
            cookie("SID", ".google.com"),
            cookie("LSID", "accounts.google.com"),
            cookie("NID", ".google.co.uk"),
            cookie("session", "madnessinteractive.cc"),
            cookie("theme", ".madnessinteractive.cc"),
        ]
    }

    #[test]
    fn domains_normalize_from_whatever_people_paste() {
        assert_eq!(normalize_domain("https://Accounts.Google.com/signin?x=1").as_deref(), Some("accounts.google.com"));
        assert_eq!(normalize_domain(".google.com").as_deref(), Some("google.com"));
        assert_eq!(normalize_domain("*.google.com").as_deref(), Some("google.com"));
        assert_eq!(normalize_domain("localhost:3000").as_deref(), Some("localhost"));
        assert_eq!(normalize_domain("  "), None);
        assert_eq!(normalize_domain("not a domain"), None);
    }

    #[test]
    fn domain_matching_covers_subdomains_only() {
        assert!(domain_matches(".google.com", "google.com"));
        assert!(domain_matches("accounts.google.com", "google.com"));
        assert!(domain_matches("google.com", "google.com"));
        assert!(!domain_matches("notgoogle.com", "google.com"));
        assert!(!domain_matches("google.com", "accounts.google.com"));
        assert!(!domain_matches("google.com", ""));
    }

    #[test]
    fn sites_group_subdomains() {
        assert_eq!(site_of(".accounts.google.com"), "google.com");
        assert_eq!(site_of("www.bbc.co.uk"), "bbc.co.uk");
        assert_eq!(site_of("localhost"), "localhost");
        assert_eq!(site_of("127.0.0.1"), "127.0.0.1");
        assert_eq!(site_of("madnessengineering.github.io"), "madnessengineering.github.io");
    }

    #[test]
    fn the_most_specific_rule_wins() {
        let g = GLOBAL_SCOPE;
        let mut rules = CookieSettings::default();
        assert_eq!(rules.policy_for(DEFAULT_SCOPE, "anything.com"), Policy::Keep);
        rules.default_policy = Policy::Block;
        rules.set_rule(g, "google.com", Policy::Session);
        rules.set_rule(g, "accounts.google.com", Policy::Keep);
        assert_eq!(rules.policy_for(DEFAULT_SCOPE, ".google.com"), Policy::Session);
        assert_eq!(rules.policy_for(DEFAULT_SCOPE, "accounts.google.com"), Policy::Keep);
        assert_eq!(rules.policy_for(DEFAULT_SCOPE, "tracker.example"), Policy::Block);
        rules.set_rule(g, "google.com", Policy::Keep);
        assert_eq!(rules.rules.len(), 2, "set_rule replaces");
        assert!(rules.remove_rule(g, "google.com"));
        assert!(!rules.remove_rule(g, "google.com"));
    }

    #[test]
    fn scoped_precedence_domain_first_then_profile_over_global() {
        let a = "profile:agent-a";
        let mut rules = CookieSettings::default();
        rules.set_rule(GLOBAL_SCOPE, "google.com", Policy::Block);
        rules.set_rule(GLOBAL_SCOPE, "accounts.google.com", Policy::Keep);
        rules.set_rule(a, "google.com", Policy::Keep);
        rules.set_rule("profile:agent-b", "example.com", Policy::Block);

        // 1. Same domain: the profile's own rule beats global.
        assert_eq!(rules.policy_for(a, "www.google.com"), Policy::Keep);
        assert_eq!(rules.policy_for(DEFAULT_SCOPE, "www.google.com"), Policy::Block);
        // 2. A more specific domain wins whichever scope it's in: global's
        //    accounts.google.com beats agent-a's google.com.
        rules.set_rule(a, "google.com", Policy::Block);
        assert_eq!(rules.policy_for(a, "accounts.google.com"), Policy::Keep);
        // 3. Other profiles' rules don't apply.
        assert_eq!(rules.policy_for(a, "example.com"), Policy::Keep);
        assert_eq!(rules.policy_for("profile:agent-b", "example.com"), Policy::Block);
        // 4. No rule: the scope's own default, else global's.
        rules.set_default(a, Some(Policy::Session)).unwrap();
        assert_eq!(rules.policy_for(a, "nowhere.example"), Policy::Session);
        assert_eq!(rules.default_for(a), (Policy::Session, a));
        assert_eq!(rules.policy_for(DEFAULT_SCOPE, "nowhere.example"), Policy::Keep);
        rules.set_default(a, None).unwrap();
        assert_eq!(rules.default_for(a), (Policy::Keep, GLOBAL_SCOPE));
        assert!(rules.set_default(GLOBAL_SCOPE, None).is_err());

        // The effective view says where each rule came from.
        let effective = rules.effective(a);
        let lines: Vec<(String, String, bool)> = effective.iter().map(|r| (r.domain.clone(), r.scope.clone(), r.overridden)).collect();
        assert_eq!(lines, vec![
            ("accounts.google.com".into(), GLOBAL_SCOPE.into(), false),
            ("google.com".into(), a.into(), false),
            ("google.com".into(), GLOBAL_SCOPE.into(), true),
        ]);
    }

    #[test]
    fn scopes_parse_and_admins_are_who_they_should_be() {
        assert_eq!(parse_scope("", "default").unwrap(), GLOBAL_SCOPE);
        assert_eq!(parse_scope("this", "profile:x").unwrap(), "profile:x");
        assert_eq!(parse_scope("agent-a", "default").unwrap(), "profile:agent-a");
        assert_eq!(parse_scope("profile:agent-a", "default").unwrap(), "profile:agent-a");
        assert_eq!(parse_scope("ephemeral", "default").unwrap(), EPHEMERAL_SCOPE);
        assert!(parse_scope("profile:../x", "default").is_err());

        let mut rules = CookieSettings::default();
        assert!(rules.is_admin(&Profile::default()));
        assert!(!rules.is_admin(&Profile::named("agent-a")));
        assert!(!rules.is_admin(&Profile::ephemeral()));
        rules.admin_profiles.push("agent-a".into());
        assert!(rules.is_admin(&Profile::named("agent-a")));
        assert_eq!(Profile::named("agent-a").scope(), "profile:agent-a");
        assert_eq!(Profile::default().scope(), DEFAULT_SCOPE);
        assert_eq!(Profile::ephemeral().scope(), EPHEMERAL_SCOPE);

        let dir = std::env::temp_dir().join(format!("tinker-scopes-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("on-disk")).unwrap();
        rules.set_rule("profile:in-rules", "x.com", Policy::Block);
        let known = rules.known_scopes(Some(&dir));
        for scope in ["global", "default", "ephemeral", "profile:on-disk", "profile:in-rules", "profile:agent-a"] {
            assert!(known.contains(&scope.to_string()), "{} in {:?}", scope, known);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn non_admins_edit_only_their_own_scope() {
        let jar = Rc::new(MemJar::default());
        *jar.cookies.borrow_mut() = google_and_friends();
        let settings = Arc::new(Mutex::new(Settings::default()));
        let agent = Keeper::new(jar.clone(), settings.clone(), None, Profile::named("agent-a"));
        let admin = Keeper::new(jar.clone(), settings.clone(), None, Profile::default());

        let refused = ask(&agent, json!({ "op": "set_rule", "domain": "x.com", "policy": "block" })).unwrap_err();
        assert!(refused.contains("isn't an admin"), "{}", refused);
        assert!(ask(&agent, json!({ "op": "set_default", "policy": "block" })).is_err());
        assert!(ask(&agent, json!({ "op": "set_rule", "domain": "x.com", "policy": "block", "scope": "profile:agent-b" })).is_err());
        assert!(ask(&agent, json!({ "op": "set_admin", "profile": "agent-a", "admin": true })).is_err());
        assert!(ask(&agent, json!({ "op": "rules", "scope": "profile:agent-b" })).is_err());

        // Its own scope is fine, and applies to it alone.
        let out = ask(&agent, json!({ "op": "set_rule", "domain": "google.com", "policy": "block", "scope": "this" })).unwrap();
        assert_eq!(out["swept"], 2, "agent-a's sweep removed google.com's cookies");
        assert_eq!(out["admin"], false);
        assert_eq!(admin.rules().policy_for(DEFAULT_SCOPE, "google.com"), Policy::Keep);

        // The admin sees and edits any scope, and can make agent-a an admin.
        let view = ask(&admin, json!({ "op": "rules", "scope": "agent-a" })).unwrap();
        assert_eq!(view["effective"]["rules"][0]["scope"], "profile:agent-a");
        assert!(view["scopes"].as_array().unwrap().iter().any(|s| s["scope"] == "profile:agent-a"));
        ask(&admin, json!({ "op": "set_rule", "domain": "y.com", "policy": "keep", "scope": "profile:agent-b" })).unwrap();
        ask(&admin, json!({ "op": "set_admin", "profile": "agent-a", "admin": true })).unwrap();
        assert!(ask(&agent, json!({ "op": "set_rule", "domain": "x.com", "policy": "block" })).is_ok());

        // A non-admin sees global and its own rules, not other profiles'.
        let ephemeral = Keeper::new(jar.clone(), settings.clone(), None, Profile::ephemeral());
        let seen = ask(&ephemeral, json!({ "op": "rules" })).unwrap();
        assert!(seen["rules"].as_array().unwrap().iter().all(|r| r["scope"] == "global" || r["scope"] == "ephemeral"));
        assert_eq!(seen["admin_profiles"], Value::Null);
    }

    #[test]
    fn rules_saved_before_scopes_are_global() {
        let old: CookieSettings = serde_json::from_value(json!({
            "default_policy": "session",
            "rules": [{ "domain": "google.com", "policy": "keep" }]
        })).unwrap();
        assert_eq!(old.rules[0].scope, GLOBAL_SCOPE);
        for scope in [DEFAULT_SCOPE, EPHEMERAL_SCOPE, "profile:anyone"] {
            assert_eq!(old.policy_for(scope, "mail.google.com"), Policy::Keep);
            assert_eq!(old.policy_for(scope, "other.example"), Policy::Session);
        }
    }

    #[test]
    fn diffs_compare_slots_and_hide_values() {
        let before = google_and_friends();
        let mut after = before.clone();
        after.retain(|c| c.name != "NID");
        after[0].value = "rotated".into();
        after.push(cookie("new", "localhost"));
        let diff = diff_cookies(&before, &after);
        assert_eq!(diff.added.len(), 1);
        assert_eq!(diff.removed[0].name, "NID");
        assert_eq!(diff.changed[0].fields, vec!["value"]);
        assert_eq!(diff.unchanged, 3);

        let (keeper, _) = keeper_with(google_and_friends());
        let out = ask(&keeper, json!({ "op": "diff", "a": { "cookies": before }, "b": "live" })).unwrap();
        assert_eq!(out["unchanged"], 5);
        let out = ask(&keeper, json!({ "op": "diff", "a": [], "b": "live" })).unwrap();
        assert_eq!(out["added"].as_array().unwrap().len(), 5);
        assert!(out["added"].as_array().unwrap().iter().all(|c| c["value"] == ""), "values stay out");
        assert!(ask(&keeper, json!({ "op": "diff", "a": "no-such-fixture", "b": "live" })).is_err());
    }

    #[test]
    fn fixtures_save_list_load_and_delete() {
        let dir = std::env::temp_dir().join(format!("tinker-fixtures-{}", std::process::id()));
        let (keeper, jar) = keeper_with(google_and_friends());
        let keeper = {
            drop(keeper);
            Keeper::new(jar.clone(), Arc::new(Mutex::new(Settings::default())), None, Profile::default()).with_dirs(None, dir.clone())
        };
        let saved = ask(&keeper, json!({ "op": "fixture_save", "name": "signed-in", "domain": "google.com" })).unwrap();
        assert_eq!(saved["count"], 2);
        assert!(ask(&keeper, json!({ "op": "fixture_save", "name": "../escape" })).is_err());
        let list = ask(&keeper, json!({ "op": "fixture_list" })).unwrap();
        assert_eq!(list["fixtures"][0]["name"], "signed-in");

        ask(&keeper, json!({ "op": "clear" })).unwrap();
        let loaded = ask(&keeper, json!({ "op": "fixture_load", "name": "signed-in", "replace": true })).unwrap();
        assert_eq!(loaded["imported"], 2);
        assert_eq!(names(&jar), vec!["LSID@accounts.google.com", "SID@.google.com"]);
        let diff = ask(&keeper, json!({ "op": "diff", "a": "signed-in", "b": "live" })).unwrap();
        assert_eq!(diff["unchanged"], 2);

        // A full fixture needs WebKit's store export, which this jar doesn't have.
        assert!(ask(&keeper, json!({ "op": "fixture_save", "name": "full", "full": true })).unwrap_err().contains("fetchDataOfTypes"));
        ask(&keeper, json!({ "op": "fixture_delete", "name": "signed-in" })).unwrap();
        assert!(ask(&keeper, json!({ "op": "fixture_load", "name": "signed-in" })).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_event_log_starts_when_asked_and_records_changes() {
        let (keeper, _) = keeper_with(google_and_friends());
        let first = ask(&keeper, json!({ "op": "events" })).unwrap();
        assert_eq!(first["events"], json!([]));
        assert_eq!(first["next"], 0);
        ask(&keeper, json!({ "op": "set", "cookie": { "name": "fresh", "domain": "localhost" } })).unwrap();
        keeper.on_store_change();
        ask(&keeper, json!({ "op": "delete", "name": "SID" })).unwrap();
        keeper.on_store_change();
        let events = ask(&keeper, json!({ "op": "events", "since": 0 })).unwrap();
        let kinds: Vec<(&str, &str)> = events["events"].as_array().unwrap().iter()
            .map(|e| (e["kind"].as_str().unwrap(), e["name"].as_str().unwrap())).collect();
        assert_eq!(kinds, vec![("added", "fresh"), ("removed", "SID")]);
        assert!(events["events"][0].get("value").is_none(), "no values in the log");
        let later = ask(&keeper, json!({ "op": "events", "since": events["next"] })).unwrap();
        assert_eq!(later["events"], json!([]));
    }

    #[test]
    fn set_cookie_headers_keep_host_only_cookies_host_only() {
        let mut c = cookie("SID", ".google.com");
        c.http_only = true;
        c.same_site = Some("lax".into());
        assert_eq!(
            c.set_cookie_header(),
            "SID=SID-value; Path=/; Domain=google.com; Expires=Fri, 01 Jan 2100 00:00:00 GMT; Secure; HttpOnly; SameSite=Lax"
        );
        assert_eq!(c.origin_url(), "https://google.com/");
        let mut host_only = cookie("LSID", "accounts.google.com");
        host_only.expires = None;
        host_only.secure = false;
        assert_eq!(host_only.set_cookie_header(), "LSID=LSID-value; Path=/");
        assert!(cookie("a;b", "x.com").validate().is_err());
        assert!(cookie("ok", "").validate().is_err());
    }

    #[test]
    fn snapshots_read_tinker_playwright_and_bare_arrays() {
        let ours = json!({ "kind": SNAPSHOT_KIND, "cookies": [cookie("SID", ".google.com")] });
        assert_eq!(parse_snapshot(&ours).unwrap(), vec![cookie("SID", ".google.com")]);
        let playwright = json!({ "cookies": [{
            "name": "sid", "value": "v", "domain": "localhost", "path": "/",
            "expires": -1, "httpOnly": true, "secure": false, "sameSite": "Lax"
        }], "origins": [] });
        let parsed = parse_snapshot(&playwright).unwrap();
        assert_eq!(parsed[0].expires, None);
        assert!(parsed[0].http_only);
        assert_eq!(parsed[0].same_site.as_deref(), Some("lax"));
        // And back out the same way.
        assert_eq!(parsed[0].to_playwright()["expires"], json!(-1.0));
        assert_eq!(parse_snapshot(&json!([{ "name": "a", "domain": "x.com" }])).unwrap()[0].path, "/");
        assert!(parse_snapshot(&json!(42)).is_err());
        assert!(parse_snapshot(&json!([{ "name": "", "domain": "x.com" }])).is_err());
    }

    #[test]
    fn list_groups_by_site_and_can_hide_values() {
        let (keeper, _) = keeper_with(google_and_friends());
        let all = ask(&keeper, json!({ "op": "list" })).unwrap();
        assert_eq!(all["count"], 5);
        let sites: Vec<&str> = all["sites"].as_array().unwrap().iter().map(|g| g["site"].as_str().unwrap()).collect();
        assert_eq!(sites, vec!["google.co.uk", "google.com", "madnessinteractive.cc"]);

        let google = ask(&keeper, json!({ "op": "list", "domain": "google.com", "hide_values": true })).unwrap();
        assert_eq!(google["count"], 2);
        assert_eq!(google["sites"][0]["cookies"][0]["value"], "");
        let found = ask(&keeper, json!({ "op": "list", "search": "THEME" })).unwrap();
        assert_eq!(found["count"], 1);
    }

    #[test]
    fn sign_out_takes_cookies_and_site_data_for_that_site_only() {
        let (keeper, jar) = keeper_with(google_and_friends());
        let out = ask(&keeper, json!({ "op": "sign_out", "domain": "https://accounts.google.com/" })).unwrap();
        // accounts.google.com: its own cookie, not .google.com's.
        assert_eq!(out["deleted_cookies"], 1);
        assert_eq!(out["cleared_site_data"], json!(["google.com"]));

        let out = ask(&keeper, json!({ "op": "sign_out", "domain": "google.com" })).unwrap();
        assert_eq!(out["deleted_cookies"], 1);
        assert_eq!(names(&jar), vec!["NID@.google.co.uk", "session@madnessinteractive.cc", "theme@.madnessinteractive.cc"]);
        assert_eq!(jar.sites.borrow().len(), 1);
    }

    #[test]
    fn delete_needs_a_filter_and_clear_can_be_scoped() {
        let (keeper, jar) = keeper_with(google_and_friends());
        assert!(ask(&keeper, json!({ "op": "delete" })).is_err());
        assert_eq!(ask(&keeper, json!({ "op": "delete", "name": "SID", "domain": "google.com" })).unwrap()["deleted"], 1);
        assert_eq!(ask(&keeper, json!({ "op": "delete", "exact_domain": ".google.com" })).unwrap()["deleted"], 0);
        assert_eq!(ask(&keeper, json!({ "op": "clear", "domain": "madnessinteractive.cc" })).unwrap()["deleted"], 2);
        assert_eq!(names(&jar), vec!["LSID@accounts.google.com", "NID@.google.co.uk"]);
        assert_eq!(ask(&keeper, json!({ "op": "clear" })).unwrap()["deleted"], 2);
        assert!(names(&jar).is_empty());
    }

    #[test]
    fn export_then_import_with_replace_restores_the_jar() {
        let (keeper, jar) = keeper_with(google_and_friends());
        let snapshot = ask(&keeper, json!({ "op": "export", "domain": "madnessinteractive.cc" })).unwrap();
        assert_eq!(snapshot["kind"], SNAPSHOT_KIND);
        assert_eq!(snapshot["count"], 2);
        let playwright = ask(&keeper, json!({ "op": "export", "format": "playwright" })).unwrap();
        assert_eq!(playwright["cookies"].as_array().unwrap().len(), 5);
        assert!(ask(&keeper, json!({ "op": "export", "format": "har" })).is_err());

        let out = ask(&keeper, json!({ "op": "import", "snapshot": snapshot, "replace": true })).unwrap();
        assert_eq!(out, json!({ "imported": 2, "deleted_first": 5, "restored_store_data": false }));
        assert_eq!(names(&jar), vec!["session@madnessinteractive.cc", "theme@.madnessinteractive.cc"]);

        // Without replace it merges, overwriting the same slot.
        let mut changed = cookie("session", "madnessinteractive.cc");
        changed.value = "new".into();
        ask(&keeper, json!({ "op": "import", "snapshot": [changed] })).unwrap();
        assert_eq!(jar.cookies.borrow().len(), 2);
        assert!(jar.cookies.borrow().iter().any(|c| c.value == "new"));
    }

    #[test]
    fn set_adds_a_cookie() {
        let (keeper, jar) = keeper_with(vec![]);
        let out = ask(&keeper, json!({ "op": "set", "cookie": { "name": "token", "value": "abc", "domain": "localhost" } })).unwrap();
        assert_eq!(out["set"], 1);
        assert_eq!(jar.cookies.borrow()[0].path, "/");
        assert!(ask(&keeper, json!({ "op": "set", "cookie": { "name": "", "domain": "localhost" } })).is_err());
    }

    #[test]
    fn rules_apply_as_soon_as_they_change() {
        let (keeper, jar) = keeper_with(google_and_friends());
        let out = ask(&keeper, json!({ "op": "set_rule", "domain": "google.com", "policy": "block" })).unwrap();
        assert_eq!(out["swept"], 2);
        assert_eq!(out["rules"], json!([{ "domain": "google.com", "policy": "block", "scope": "global" }]));
        assert_eq!(names(&jar).len(), 3);

        // Session rules wait for a boundary (launch or quit).
        ask(&keeper, json!({ "op": "set_rule", "domain": "madnessinteractive.cc", "policy": "session" })).unwrap();
        assert_eq!(names(&jar).len(), 3);
        let swept = Rc::new(Cell::new(0));
        let s = swept.clone();
        keeper.sweep(Sweep::Boundary, Some(Box::new(move |n| s.set(n.unwrap()))));
        assert_eq!(swept.get(), 2);
        assert_eq!(names(&jar), vec!["NID@.google.co.uk"]);

        // Allow-list: block by default, keep what's listed.
        ask(&keeper, json!({ "op": "set_rule", "domain": "google.co.uk", "policy": "keep" })).unwrap();
        ask(&keeper, json!({ "op": "set_default", "policy": "block" })).unwrap();
        ask(&keeper, json!({ "op": "set", "cookie": { "name": "t", "domain": "tracker.example" } })).unwrap();
        ask(&keeper, json!({ "op": "sweep" })).unwrap();
        assert_eq!(names(&jar), vec!["NID@.google.co.uk"]);

        assert!(ask(&keeper, json!({ "op": "remove_rule", "domain": "nope.example" })).is_err());
        let rules = ask(&keeper, json!({ "op": "rules" })).unwrap();
        assert_eq!(rules["default_policy"], "block");
        assert_eq!(rules["profile"]["label"], "default");
    }

    #[test]
    fn wipe_takes_everything() {
        let (keeper, jar) = keeper_with(google_and_friends());
        let out = ask(&keeper, json!({ "op": "wipe" })).unwrap();
        assert_eq!(out["deleted_cookies"], 5);
        assert!(names(&jar).is_empty());
        assert!(jar.sites.borrow().is_empty());
    }

    #[test]
    fn bad_requests_say_why() {
        let (keeper, _) = keeper_with(vec![]);
        assert!(ask(&keeper, json!({ "op": "explode" })).unwrap_err().contains("bad cookie request"));
        assert!(ask(&keeper, json!({ "op": "sign_out", "domain": "  " })).is_err());
        assert!(ask(&keeper, json!({ "op": "set_rule", "domain": "x.com", "policy": "maybe" })).is_err());
    }

    #[test]
    fn profile_store_ids_are_stable_uuids() {
        let id = store_id_for("agent-a");
        assert_eq!(id, store_id_for("agent-a"));
        assert_ne!(id, store_id_for("agent-b"));
        assert_eq!(id[6] >> 4, 8, "version 8");
        assert_eq!(id[8] >> 6, 0b10, "RFC variant");
        let s = uuid_string(&id);
        assert_eq!(s.len(), 36);
        assert_eq!(parse_uuid(&s), Some(id));
        // Pinned: a changed hash would strand every profile's cookies.
        assert_eq!(s, "7776b31a-8f78-8adb-bcbb-c6ad757c5abe");
        assert_eq!(uuid_string(&[0u8; 16]), "00000000-0000-0000-0000-000000000000");
        assert!(valid_profile_name("agent-a_1.test"));
        assert!(!valid_profile_name("../etc"));
        assert!(!valid_profile_name(""));
        let ephemeral = Profile::ephemeral();
        assert!(ephemeral.ephemeral && ephemeral.store_id.is_some());
        assert_eq!(Profile::named("agent-a").store_id, Some(id));
        assert_eq!(Profile::default().label(), "default");
    }

    #[test]
    fn settings_without_cookie_rules_stay_as_they_were() {
        assert!(CookieSettings::default().is_default());
        let json = serde_json::to_value(Settings::default()).unwrap();
        assert!(json.get("cookies").is_none());
        let parsed: Settings = serde_json::from_value(json!({ "cookies": { "rules": [{ "domain": "x.com", "policy": "block" }] } })).unwrap();
        assert_eq!(parsed.cookies.policy_for(DEFAULT_SCOPE, "a.x.com"), Policy::Block);
        assert_eq!(parsed.cookies.default_policy, Policy::Keep);
    }
}
