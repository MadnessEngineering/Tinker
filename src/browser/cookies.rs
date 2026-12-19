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
}

/// The cookie part of ~/.tinker/settings.json.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct CookieSettings {
    /// For domains no rule covers.
    pub default_policy: Policy,
    pub rules: Vec<CookieRule>,
}

impl CookieSettings {
    pub fn is_default(&self) -> bool {
        *self == CookieSettings::default()
    }

    /// The most specific rule covering `cookie_domain`, else the default.
    pub fn policy_for(&self, cookie_domain: &str) -> Policy {
        self.rules
            .iter()
            .filter(|rule| domain_matches(cookie_domain, &rule.domain))
            .max_by_key(|rule| rule.domain.len())
            .map(|rule| rule.policy)
            .unwrap_or(self.default_policy)
    }

    pub fn uses(&self, policy: Policy) -> bool {
        self.default_policy == policy || self.rules.iter().any(|r| r.policy == policy)
    }

    /// Add or replace the rule for `domain`.
    pub fn set_rule(&mut self, domain: &str, policy: Policy) {
        match self.rules.iter_mut().find(|r| r.domain == domain) {
            Some(rule) => rule.policy = policy,
            None => self.rules.push(CookieRule { domain: domain.to_string(), policy }),
        }
        self.rules.sort_by(|a, b| a.domain.cmp(&b.domain));
    }

    pub fn remove_rule(&mut self, domain: &str) -> bool {
        let before = self.rules.len();
        self.rules.retain(|r| r.domain != domain);
        self.rules.len() != before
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
    },
    /// Load a snapshot: Tinker's, Playwright's storageState, or a bare array.
    Import {
        snapshot: Value,
        /// Delete every cookie first, so the jar ends up exactly the snapshot.
        #[serde(default)]
        replace: bool,
    },
    /// Sites with stored data of any kind.
    Sites,
    /// The rules, the default policy and the profile in use.
    Rules,
    SetRule { domain: String, policy: Policy },
    RemoveRule { domain: String },
    SetDefault { policy: Policy },
    /// Apply the block rules now (they also apply on every change).
    Sweep,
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
    pub fn named(name: &str) -> Profile {
        Profile { name: Some(name.to_string()), store_id: Some(store_id_for(name)), ephemeral: false }
    }

    pub fn ephemeral() -> Profile {
        let seed = format!(
            "ephemeral-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
        );
        Profile { name: None, store_id: Some(store_id_for(&seed)), ephemeral: true }
    }

    pub fn label(&self) -> String {
        match (&self.name, self.ephemeral) {
            (_, true) => "ephemeral".to_string(),
            (Some(name), _) => name.clone(),
            (None, false) => "default".to_string(),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "label": self.label(),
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
}

/// When a sweep runs, which policies it enforces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sweep {
    /// After a change in the store: block rules.
    Change,
    /// At launch and quit: block and session rules.
    Boundary,
}

/// Rules plus the jar: runs operations and sweeps. Lives on the UI thread.
pub struct Keeper {
    jar: Rc<dyn Jar>,
    settings: Arc<Mutex<Settings>>,
    /// Where rule changes are saved; None in tests.
    settings_path: Option<PathBuf>,
    pub profile: Profile,
    sweeping: Cell<bool>,
    sweep_again: Cell<bool>,
}

impl Keeper {
    pub fn new(jar: Rc<dyn Jar>, settings: Arc<Mutex<Settings>>, settings_path: Option<PathBuf>, profile: Profile) -> Rc<Keeper> {
        Rc::new(Keeper { jar, settings, settings_path, profile, sweeping: Cell::new(false), sweep_again: Cell::new(false) })
    }

    fn rules(&self) -> CookieSettings {
        self.settings.lock().map(|s| s.cookies.clone()).unwrap_or_default()
    }

    fn rules_json(&self) -> Value {
        let rules = self.rules();
        json!({
            "default_policy": rules.default_policy,
            "rules": rules.rules,
            "profile": self.profile.to_json(),
        })
    }

    /// Change the rules, save them, and sweep so they apply now.
    fn edit_rules(self: &Rc<Self>, edit: impl FnOnce(&mut CookieSettings) -> Result<(), String>, done: Done<Value>) {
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
        self.sweep(Sweep::Change, Some(Box::new(move |swept| {
            let mut reply = keeper.rules_json();
            reply["swept"] = json!(swept.unwrap_or(0));
            done(Ok(reply))
        })));
    }

    /// Enforce the rules on what's in the jar. Overlapping sweeps fold into
    /// one more pass. Answers with how many cookies went.
    pub fn sweep(self: &Rc<Self>, kind: Sweep, done: Option<Done<usize>>) {
        let rules = self.rules();
        let doomed = move |cookie: &CookieRecord| match rules.policy_for(&cookie.domain) {
            Policy::Block => true,
            Policy::Session => kind == Sweep::Boundary,
            Policy::Keep => false,
        };
        let has_work = {
            let rules = self.rules();
            rules.uses(Policy::Block) || (kind == Sweep::Boundary && rules.uses(Policy::Session))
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
        rules.uses(Policy::Block) || rules.uses(Policy::Session)
    }

    pub fn has_block_rules(&self) -> bool {
        self.rules().uses(Policy::Block)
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
                let profile = self.profile.to_json();
                self.jar.all(Box::new(move |all| {
                    done(all.map(|all| {
                        let mut cookies: Vec<CookieRecord> = all.into_iter().filter(|c| filter.matches(c)).collect();
                        if hide_values {
                            for c in &mut cookies {
                                c.value.clear();
                            }
                        }
                        list_json(cookies, &rules, profile)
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
            CookieRequest::Export { filter, format, save } => {
                let profile = self.profile.label();
                self.jar.all(Box::new(move |all| {
                    let all = match all {
                        Ok(all) => all,
                        Err(e) => return done(Err(e)),
                    };
                    let cookies: Vec<CookieRecord> = all.into_iter().filter(|c| filter.matches(c)).collect();
                    let snapshot = match format.as_deref() {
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
                    if !save {
                        return done(Ok(snapshot));
                    }
                    done(save_snapshot(&snapshot).map(|path| json!({ "saved": path, "count": snapshot["cookies"].as_array().map(Vec::len) })))
                }));
            }
            CookieRequest::Import { snapshot, replace } => {
                let cookies = match parse_snapshot(&snapshot) {
                    Ok(c) => c,
                    Err(e) => return done(Err(e)),
                };
                let count = cookies.len();
                let load = move |cleared: u64, done: Done<Value>| {
                    jar.set(cookies, Box::new(move |r| done(r.map(|_| json!({ "imported": count, "deleted_first": cleared })))));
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
            CookieRequest::Sites => {
                self.jar.sites(Box::new(move |sites| {
                    done(sites.map(|mut sites| {
                        sites.sort_by(|a, b| a.site.cmp(&b.site));
                        json!({ "count": sites.len(), "sites": sites })
                    }))
                }));
            }
            CookieRequest::Rules => done(Ok(self.rules_json())),
            CookieRequest::SetRule { domain, policy } => {
                let Some(site) = normalize_domain(&domain) else {
                    return done(Err(format!("{:?} isn't a domain", domain)));
                };
                self.edit_rules(move |rules| {
                    rules.set_rule(&site, policy);
                    Ok(())
                }, done);
            }
            CookieRequest::RemoveRule { domain } => {
                let site = normalize_domain(&domain).unwrap_or(domain);
                self.edit_rules(move |rules| {
                    if rules.remove_rule(&site) { Ok(()) } else { Err(format!("no rule for {}", site)) }
                }, done);
            }
            CookieRequest::SetDefault { policy } => {
                self.edit_rules(move |rules| {
                    rules.default_policy = policy;
                    Ok(())
                }, done);
            }
            CookieRequest::Sweep => {
                self.sweep(Sweep::Change, Some(Box::new(move |n| done(n.map(|n| json!({ "deleted": n }))))));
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

/// Cookies grouped by site, each group with the policy its domain gets.
fn list_json(mut cookies: Vec<CookieRecord>, rules: &CookieSettings, profile: Value) -> Value {
    cookies.sort_by(|a, b| site_of(&a.domain).cmp(&site_of(&b.domain)).then(a.domain.cmp(&b.domain)).then(a.name.cmp(&b.name)));
    let mut groups: Vec<Value> = Vec::new();
    for cookie in &cookies {
        let site = site_of(&cookie.domain);
        if groups.last().map(|g| g["site"] != site).unwrap_or(true) {
            groups.push(json!({ "site": site, "policy": rules.policy_for(&site), "cookies": [] }));
        }
        if let Some(Value::Array(list)) = groups.last_mut().map(|g| &mut g["cookies"]) {
            list.push(serde_json::to_value(cookie).unwrap_or(Value::Null));
        }
    }
    json!({
        "count": cookies.len(),
        "sites": groups,
        "default_policy": rules.default_policy,
        "rules": rules.rules,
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
pub use mac::{forget_old_ephemeral_stores, pump_until, watch_changes};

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
    use objc2_foundation::{ns_string, NSArray, NSDate, NSDictionary, NSError, NSHTTPCookie, NSRunLoop, NSString, NSURL, NSUUID};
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

    impl Jar for MacJar {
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
        /// The store holds its observers weakly: this keeps ours alive.
        static OBSERVER: RefCell<Option<Retained<CookieObserver>>> = const { RefCell::new(None) };
    }

    /// Call `on_change` whenever the store's cookies change.
    pub fn watch_changes(store_id: Option<[u8; 16]>, on_change: Box<dyn Fn()>) -> Result<(), String> {
        let mtm = main_thread()?;
        let store = store_for(store_id)?;
        let observer = CookieObserver::alloc(mtm).set_ivars(ObserverIvars { on_change });
        // SAFETY: NSObject's init on a freshly allocated instance.
        let observer: Retained<CookieObserver> = unsafe { msg_send![super(observer), init] };
        // SAFETY: main thread; OBSERVER keeps the observer alive.
        unsafe { store.httpCookieStore().addObserver(ProtocolObject::from_ref(&*observer)) };
        OBSERVER.with(|slot| *slot.borrow_mut() = Some(observer));
        Ok(())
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
        let mut rules = CookieSettings::default();
        assert_eq!(rules.policy_for("anything.com"), Policy::Keep);
        rules.default_policy = Policy::Block;
        rules.set_rule("google.com", Policy::Session);
        rules.set_rule("accounts.google.com", Policy::Keep);
        assert_eq!(rules.policy_for(".google.com"), Policy::Session);
        assert_eq!(rules.policy_for("accounts.google.com"), Policy::Keep);
        assert_eq!(rules.policy_for("tracker.example"), Policy::Block);
        rules.set_rule("google.com", Policy::Keep);
        assert_eq!(rules.rules.len(), 2, "set_rule replaces");
        assert!(rules.remove_rule("google.com"));
        assert!(!rules.remove_rule("google.com"));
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
        assert_eq!(out, json!({ "imported": 2, "deleted_first": 5 }));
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
        assert_eq!(out["rules"], json!([{ "domain": "google.com", "policy": "block" }]));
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
        assert_eq!(parsed.cookies.policy_for("a.x.com"), Policy::Block);
        assert_eq!(parsed.cookies.default_policy, Policy::Keep);
    }
}
