//! `tinker ctl`: drive a running Tinker (one started with `--api`) over its
//! REST API. Each subcommand is one or a few API calls, and the exit code is
//! something a script can branch on:
//!
//! - `0` ok
//! - `1` Tinker answered but the command failed (no match, timed out, page error)
//! - `2` usage error (clap's own code)
//! - `3` nothing answering at the endpoint

use std::borrow::Cow;
use std::fmt::Write as _;
use std::io::Read;
use std::time::{Duration, Instant};

use clap::{Args, Subcommand};
use hyper::{body, client::HttpConnector, Body, Client, Method, Request};
use serde_json::{json, Value};
use tinker::browser::js;

// Everything ctl prints goes through terminal_safe: titles, URLs, console text, cookies and
// script results come from web pages, and a terminal acts on the escapes in them.
macro_rules! println {
    () => { ::std::println!() };
    ($($arg:tt)*) => { ::std::println!("{}", terminal_safe(&format!($($arg)*))) };
}
macro_rules! print {
    ($($arg:tt)*) => { ::std::print!("{}", terminal_safe(&format!($($arg)*))) };
}
macro_rules! eprintln {
    ($($arg:tt)*) => { ::std::eprintln!("{}", terminal_safe(&format!($($arg)*))) };
}

/// `text` as a terminal may be handed it: control characters other than newline and tab (escape
/// among them, which starts the sequences that recolour, hide, move and rewrite what's shown, and
/// write the clipboard) and bidi controls as \uXXXX. That's what they mean inside a JSON string
/// too, so `--json` output stays the same JSON. A carriage return ending a line (CRLF text, a
/// fetched CSV) stays: it overwrites nothing.
fn terminal_safe(text: &str) -> Cow<'_, str> {
    let escaped = |at: usize, c: char| match c {
        '\n' | '\t' => false,
        '\r' => !text[at + 1..].starts_with('\n'),
        c => c.is_control() || is_bidi_control(c),
    };
    if !text.char_indices().any(|(at, c)| escaped(at, c)) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 16);
    for (at, c) in text.char_indices() {
        if escaped(at, c) {
            let _ = write!(out, "\\u{:04x}", u32::from(c));
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

/// Unicode's bidi formatting characters: the embeddings, overrides and isolates, and the marks. A
/// terminal that lays out bidi text lets them reorder what follows on the line.
fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// A page's text for one line of a summary: its line breaks shown, not taken, so it can't add a
/// line of its own (a `PASS` under a deploy check's failures, say).
fn one_line(text: &str) -> String {
    text.replace('\n', "\\n")
}

pub const DEFAULT_ENDPOINT: &str = "http://127.0.0.1:3003";

/// The API holds a JS request open for up to 10s; give it a little headroom.
const CALL_TIMEOUT: Duration = Duration::from_secs(15);
/// Per-attempt timeout while polling, so one stuck probe can't eat the budget.
const POLL_TIMEOUT: Duration = Duration::from_secs(3);
const POLL_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Args, Debug)]
#[command(after_help = "Exit codes: 0 ok, 1 command failed, 2 usage error, 3 Tinker not reachable.")]
pub struct CtlArgs {
    /// Tinker API base URL
    #[arg(long, env = "TINKER_ENDPOINT", default_value = DEFAULT_ENDPOINT, global = true)]
    pub endpoint: String,

    /// Print the raw result as JSON instead of a summary
    #[arg(long, global = true)]
    pub json: bool,

    /// Don't start Tinker when it isn't running: fail with exit code 3
    /// instead. TINKER_START=0 does the same. (Every command that needs the
    /// browser starts it otherwise; `status` only reports.)
    #[arg(long, global = true)]
    pub no_start: bool,

    /// Start Tinker even for `status`
    #[arg(long, global = true, hide = true)]
    pub start: bool,

    /// The profile `start` (and --start) runs Tinker on; its own jar and tabs.
    /// Give it its own --endpoint port when another Tinker is running
    #[arg(long, global = true, env = "TINKER_PROFILE")]
    pub profile: Option<String>,

    #[command(subcommand)]
    pub command: CtlCommand,
}

#[derive(Subcommand, Debug)]
pub enum CtlCommand {
    /// Is Tinker up, and what page is it on?
    Status,
    /// Navigate the active tab and wait for the new page to finish loading
    Open {
        url: String,
        /// Return as soon as the navigation is sent
        #[arg(long)]
        no_wait: bool,
        /// Seconds to wait for the page to load
        #[arg(long, default_value_t = 20.0)]
        timeout: f64,
    },
    /// Page details: URL, title, ready state, element count, viewport
    Info,
    /// Run JavaScript in the page and print its value ("-" reads the script from stdin)
    Js {
        script: String,
        /// Run the script as the body of an async function, so it can `await` and
        /// must `return` its value
        #[arg(long = "async")]
        is_async: bool,
        /// Run it in Tinker's own toolbar and tab strip instead of the page
        #[arg(long)]
        chrome: bool,
    },
    /// Describe the first element matching TARGET
    Find {
        #[command(flatten)]
        target: Target,
    },
    /// Click the first element matching TARGET
    Click {
        #[command(flatten)]
        target: Target,
    },
    /// Type TEXT into the first element matching TARGET
    Type {
        #[command(flatten)]
        target: Target,
        text: String,
    },
    /// Outline the first element matching TARGET in the page
    Highlight {
        #[command(flatten)]
        target: Target,
        /// CSS color for the outline
        #[arg(long)]
        color: Option<String>,
    },
    /// Wait until a condition holds in the page
    Wait {
        #[command(flatten)]
        until: WaitUntil,
        /// Seconds to wait before giving up
        #[arg(long, default_value_t = 10.0)]
        timeout: f64,
    },
    /// Save a PNG of the active tab's page (default ~/.tinker/screenshots/shot-<time>.png)
    Shot {
        /// Where to write the PNG
        path: Option<std::path::PathBuf>,
        /// Include Tinker's toolbar and tab strip above the page, as the window
        /// shows them (works with the screen locked: no screen capture needed)
        #[arg(long)]
        chrome: bool,
    },
    /// Shared displays: one line per screen (under SITE, if given)
    Displays {
        site: Option<String>,
        /// MQTT broker (default: TINKER_BROKER, AWSIP/AWSPORT, or ~/.tinker/display.json)
        #[arg(long)]
        broker: Option<String>,
    },
    /// Show a named VIEW on the least recently used free screen under --site (or on --screen)
    Show {
        view: String,
        /// site, site/room, or empty for any screen
        #[arg(long, default_value = "")]
        site: String,
        /// This screen and no other (site/room/name)
        #[arg(long)]
        screen: Option<String>,
        /// How long to hold it (the screen's default when omitted; 60 at most)
        #[arg(long)]
        minutes: Option<u64>,
        /// Alarm priority: may take a screen someone holds for routine use
        #[arg(long)]
        alarm: bool,
        /// Who holds it (default TINKER_AGENT or $USER); release with the same name
        #[arg(long)]
        by: Option<String>,
        #[arg(long)]
        broker: Option<String>,
    },
    /// Give a screen back; it returns to its home view
    Release {
        screen: String,
        #[arg(long)]
        by: Option<String>,
        #[arg(long)]
        broker: Option<String>,
    },
    /// Check a deploy: the live version.json carries --expect-sha, each --view
    /// loads (signed in, showing its text) with no console errors. Runs in a
    /// tab of its own; exit 1 on any failure
    Check {
        /// The site, e.g. https://madnessinteractive.cc
        url: String,
        /// Commit the deploy should be running (prefix match, either way round)
        #[arg(long)]
        expect_sha: Option<String>,
        /// A page to open, PATH or PATH=TEXT that must appear (repeatable;
        /// default: the site's own URL)
        #[arg(long = "view")]
        views: Vec<String>,
        /// Seconds each view may take to load and show its text
        #[arg(long, default_value_t = 20.0)]
        timeout: f64,
        /// Don't announce the verdict through titancall
        #[arg(long)]
        quiet: bool,
    },
    /// Save the page as the named baseline for `diff` (in ~/.tinker/screenshots)
    Baseline { name: String },
    /// Compare the page with the named baseline; writes a diff image and exits 1
    /// if more of it changed than --max allows
    Diff {
        name: String,
        /// How different one pixel must be to count as changed (0-1)
        #[arg(long, default_value_t = 0.1)]
        tolerance: f64,
        /// Percent of pixels allowed to change before the diff fails
        #[arg(long, default_value_t = 0.5)]
        max: f64,
    },
    /// Cycle every color scheme on the page (madnessinteractive.cc's Color
    /// button), measure text contrast and screenshot each; ends back on the
    /// scheme it started with
    Themes {
        /// Folder for the screenshots (default ~/.tinker/screenshots/themes-<time>)
        #[arg(long)]
        dir: Option<std::path::PathBuf>,
        /// Exit 1 if any scheme has text below WCAG AA contrast
        #[arg(long)]
        check: bool,
    },
    /// Console messages and uncaught errors the pages have reported
    Console {
        /// Only messages at this level and above (debug, log, info, warn, error)
        #[arg(long)]
        level: Option<String>,
        /// Exit 1 if any page logged an error or threw (for deploy checks)
        #[arg(long)]
        check: bool,
    },
    /// Go back one page in the active tab
    Back,
    /// Go forward one page in the active tab
    Forward,
    /// Reload the active tab
    Reload,
    /// List, open, switch or close tabs
    #[command(subcommand)]
    Tab(TabCommand),
    /// Shortcuts: what each key does, and anything wrong with ~/.tinker/keybindings.json
    Keys,
    /// Cookies and site data: list, sign out of a site, snapshots, rules
    Cookies {
        /// Work on this tab jar's store instead of the window's: a jar name,
        /// default, or a throwaway temp-N (rules are the window's either way)
        #[arg(long, global = true)]
        jar: Option<String>,
        #[command(subcommand)]
        command: CookiesCommand,
    },
    /// Cookie jars for tabs: list them, delete one
    #[command(subcommand)]
    Jar(JarCommand),
    /// Compare runs: in a mirroring split, snapshot every pane after each
    /// action and report what differs between them (users, roles) and from
    /// an earlier run. Kept in ~/.tinker/runs
    #[command(subcommand)]
    Compare(CompareCommand),
    /// Windows: number, tabs, where each is (`* ` marks the focused one)
    #[command(subcommand)]
    Window(WindowCommand),
    /// Split view: show 2 or 3 tabs side by side (the active tab and the next
    /// ones, or --tabs), stacked with --rows; `split off` goes back to one
    Split {
        /// 2 or 3 panes, or `off`
        #[arg(default_value = "2")]
        panes: String,
        /// Stack the panes instead of side by side
        #[arg(long)]
        rows: bool,
        /// These tabs (ids from `tab list`), e.g. --tabs 3,4
        #[arg(long, value_delimiter = ',')]
        tabs: Vec<usize>,
        /// In this window (from `window list`) instead of the focused one
        #[arg(long)]
        window: Option<usize>,
    },
    /// Mirror mode in a split: the pane you're in leads and the others follow
    /// (pointer, scroll, form values, address bar). `on` splits two ways first
    /// if needed; no argument reports, with what the followers missed lately
    Mirror {
        /// on, off or status
        #[arg(default_value = "status")]
        state: String,
        /// Send the pointer's moves too (on, the default) or only presses,
        /// drags and the wheel (off: canvas games); remembered
        #[arg(long, value_name = "on|off")]
        hover: Option<String>,
        /// Stagger the followers: each takes the leader's clicks this many
        /// milliseconds after the pane before it (0: at once; up to 3000);
        /// remembered
        #[arg(long, value_name = "MS")]
        delay: Option<u64>,
        /// For testing hit areas: land each follower's press at random up to
        /// this many CSS pixels off the leader's spot (inside the same
        /// element); 0 for exact; remembered
        #[arg(long, value_name = "PX")]
        spread_px: Option<u64>,
        /// ...and wait up to this many milliseconds more; remembered
        #[arg(long, value_name = "MS")]
        spread_ms: Option<u64>,
        /// Repeat a spread run: the seed `mirror` showed for it
        #[arg(long)]
        seed: Option<u64>,
        /// In this window (from `window list`) instead of the focused one
        #[arg(long)]
        window: Option<usize>,
    },
    /// Start Tinker if it isn't answering, and wait until its API is up.
    /// Tinker.app on a Mac; this binary elsewhere, logging to ~/.tinker/logs
    Start {
        /// Leave this terminal in front
        #[arg(long)]
        background: bool,
        /// Start this binary itself (logging to ~/.tinker/logs) even inside Tinker.app
        #[arg(long)]
        binary: bool,
        /// Seconds to wait for the API
        #[arg(long, default_value_t = 30)]
        timeout: u64,
    },
    /// Quit Tinker and start it again on the same profile (tabs come back)
    Restart {
        /// Leave this terminal in front
        #[arg(long)]
        background: bool,
        /// Seconds to wait for the API
        #[arg(long, default_value_t = 30)]
        timeout: u64,
    },
    /// Start Tinker.app when you log in (macOS): on, off, or show which
    Autostart {
        #[arg(value_parser = ["on", "off"])]
        state: Option<String>,
    },
    /// Quit Tinker the way Cmd+Q does (tabs saved, cookie rules applied)
    /// and wait until it's gone
    Quit {
        /// Return once the request is sent
        #[arg(long)]
        no_wait: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum CookiesCommand {
    /// Cookies grouped by site (values hidden unless --values)
    List {
        /// This domain and everything under it
        #[arg(long)]
        domain: Option<String>,
        /// Case-insensitive, in the name or domain
        #[arg(long)]
        search: Option<String>,
        /// Show values (they're often credentials)
        #[arg(long)]
        values: bool,
    },
    /// Print a cookie's value (one line per match); exit 1 when there's none
    Get {
        name: String,
        #[arg(long)]
        domain: Option<String>,
    },
    /// Set a cookie. A leading dot (--domain .example.com) makes it a domain
    /// cookie; without one it's host-only
    Set {
        name: String,
        value: String,
        #[arg(long)]
        domain: String,
        #[arg(long, default_value = "/")]
        path: String,
        /// Lifetime in seconds; without it, a session cookie
        #[arg(long)]
        max_age: Option<i64>,
        #[arg(long)]
        secure: bool,
        #[arg(long)]
        http_only: bool,
        /// lax, strict or none
        #[arg(long)]
        same_site: Option<String>,
    },
    /// Delete the cookies matching --domain and/or --name
    Delete {
        #[arg(long)]
        domain: Option<String>,
        #[arg(long)]
        name: Option<String>,
    },
    /// Delete a domain's cookies, or every cookie with --all
    Clear {
        #[arg(long, required_unless_present = "all", conflicts_with = "all")]
        domain: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Sign out of a site: its cookies and stored data (local storage,
    /// IndexedDB, caches, service workers). DOMAIN covers its subdomains
    Signout { domain: String },
    /// Every cookie and all site data, everywhere
    Wipe {
        /// Yes, really
        #[arg(long, required = true)]
        yes: bool,
    },
    /// Write a snapshot (stdout, or --out FILE) that `import` restores
    Export {
        #[arg(long)]
        domain: Option<String>,
        #[arg(long, short)]
        out: Option<std::path::PathBuf>,
        /// Playwright storageState format
        #[arg(long, conflicts_with = "full")]
        playwright: bool,
        /// Also local storage, as WebKit serializes it (macOS 15.2+; WebKit
        /// won't export IndexedDB or session storage)
        #[arg(long)]
        full: bool,
    },
    /// Load a snapshot: Tinker's, Playwright's storageState, or a JSON array
    /// of cookies ("-" reads stdin)
    Import {
        file: String,
        /// Delete every cookie first, so the jar ends up exactly the snapshot
        #[arg(long)]
        replace: bool,
    },
    /// Sites holding data of any kind (cookies, storage, caches)
    Sites,
    /// Rules: what this profile sees, and the effective rules for --scope
    /// (this profile when absent), with where each came from
    Rules {
        /// global, default, ephemeral, this, or profile:NAME (or just NAME)
        #[arg(long)]
        scope: Option<String>,
    },
    /// Set DOMAIN's policy in --scope (global when absent): keep, session
    /// (cleared at quit), block, or default (remove the rule)
    Rule {
        domain: String,
        policy: String,
        #[arg(long)]
        scope: Option<String>,
    },
    /// The policy for domains without a rule in --scope (global when
    /// absent): keep, session or block; inherit hands a profile scope back
    /// to the global default
    Default {
        policy: String,
        #[arg(long)]
        scope: Option<String>,
    },
    /// Admin only: let PROFILE change any scope's rules (on), or stop (off)
    Admin { profile: String, state: String },
    /// Apply the block rules now
    Sweep,
    /// Named auth fixtures (~/.tinker/cookie-fixtures/): save, load, list, delete
    #[command(subcommand)]
    Fixture(FixtureCommand),
    /// What changed from A to B. Each is `live` (the jar now), a fixture
    /// name, or a snapshot file. Values are never shown
    Diff { a: String, b: String },
    /// Print cookie changes as they happen (Ctrl+C to stop); with --json, one
    /// JSON object per line
    Watch {
        /// Stop after this many seconds
        #[arg(long)]
        seconds: Option<f64>,
    },
}

#[derive(Subcommand, Debug)]
pub enum FixtureCommand {
    /// Save the jar (or --domain's cookies) as fixture NAME
    Save {
        name: String,
        #[arg(long)]
        domain: Option<String>,
        /// Also local storage (see `export --full`)
        #[arg(long)]
        full: bool,
    },
    /// Load fixture NAME (--replace: the jar becomes exactly it)
    Load {
        name: String,
        #[arg(long)]
        replace: bool,
    },
    List,
    Delete { name: String },
}

/// Which element to act on. By default TARGET is text: the first text node
/// containing it, case-sensitive, as written in the DOM (CSS text-transform
/// doesn't count, so a nav label shown as "PROJECTS" may be "Projects").
#[derive(Args, Debug)]
pub struct Target {
    /// Text to match, or a selector with --css / --xpath
    pub target: String,
    /// TARGET is a CSS selector
    #[arg(long, conflicts_with = "xpath")]
    pub css: bool,
    /// TARGET is an XPath expression
    #[arg(long)]
    pub xpath: bool,
    /// Use the Nth match (0-based) when a CSS selector matches several
    #[arg(long, requires = "css")]
    pub index: Option<usize>,
}

#[derive(Args, Debug)]
#[group(required = true, multiple = false)]
pub struct WaitUntil {
    /// The page's text contains this
    #[arg(long)]
    pub text: Option<String>,
    /// An element matches this CSS selector
    #[arg(long)]
    pub css: Option<String>,
    /// The URL contains this
    #[arg(long)]
    pub url: Option<String>,
    /// The title contains this
    #[arg(long)]
    pub title: Option<String>,
    /// This JavaScript expression is truthy
    #[arg(long)]
    pub js: Option<String>,
}

#[derive(Subcommand, Debug)]
pub enum WindowCommand {
    /// Each window: number, tabs, frame, the page in front
    List,
}

#[derive(Subcommand, Debug)]
pub enum CompareCommand {
    /// Start a run on the split on screen, or open a pane per user (each in
    /// a throwaway jar signed in from the cookie fixture of that name) and
    /// split them. Mirroring goes on; the pane you use leads
    Start {
        /// Who is in each pane, in order, e.g. --users admin,viewer. With
        /// --url a pane is opened for each, in a throwaway jar signed in from
        /// the cookie fixture of that name (2 or 3; macOS 14+); without, they
        /// name the panes of the split on screen
        #[arg(long, value_delimiter = ',')]
        users: Vec<String>,
        /// The page each user's pane opens at
        #[arg(long)]
        url: Option<String>,
        /// A spec file (JSON): users, masks, regions, allowances, settle
        #[arg(long)]
        spec: Option<std::path::PathBuf>,
        /// What the run is called in its report
        #[arg(long)]
        name: Option<String>,
        /// Compare each step with this earlier run's same step too
        #[arg(long)]
        baseline: Option<String>,
        /// In this window (from `window list`) instead of the focused one
        #[arg(long)]
        window: Option<usize>,
    },
    /// Snapshot every pane now, as a step of its own
    Checkpoint {
        /// What the step is called in the report
        label: Option<String>,
    },
    /// End the run (what's open becomes its last step) and write its report
    Stop,
    /// The run going, or the last one
    Status,
    /// Runs kept, newest first
    List {
        #[arg(long, default_value_t = 10)]
        limit: u64,
    },
    /// A run's steps and what differed; exits 1 when a step differed
    /// unexpectedly or couldn't be compared
    Report {
        /// A run id (from `compare list`); the newest when omitted
        id: Option<String>,
    },
    /// Open a run's report in a new tab
    Open {
        /// A run id (from `compare list`); the newest when omitted
        id: Option<String>,
    },
    /// Replay a saved run into new panes and compare each step with it: the
    /// same users from their fixtures when the run opened them (or --users
    /// and --url), else the split on screen. Hands off the panes until done
    Replay {
        /// A run id (from `compare list`); the newest when omitted
        id: Option<String>,
        /// Open these users instead (cookie fixtures), at --url
        #[arg(long, value_delimiter = ',')]
        users: Vec<String>,
        /// Where the users' panes open (another build or environment)
        #[arg(long)]
        url: Option<String>,
        /// A spec file to use instead of the saved run's
        #[arg(long)]
        spec: Option<std::path::PathBuf>,
        #[arg(long)]
        name: Option<String>,
        /// Compare with this run instead of the one replayed
        #[arg(long)]
        baseline: Option<String>,
        #[arg(long)]
        window: Option<usize>,
    },
}

#[derive(Subcommand, Debug)]
pub enum JarCommand {
    /// Jars tabs can open in: colour, open tabs, throwaway or not
    List,
    /// Rename a jar: its sign-ins, colour, cookie rules and open tabs go with it
    Rename {
        name: String,
        new_name: String,
    },
    /// Delete a named jar: every cookie and all site data in it, signed out
    /// everywhere. No tabs may be open in it
    Delete {
        name: String,
        /// Yes, really
        #[arg(long, required = true)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum TabCommand {
    /// List open tabs in order (`*` marks the active one)
    List,
    /// Open a new tab (the control center when no URL is given)
    New {
        url: Option<String>,
        /// Open it in this cookie jar: tabs in one jar share sign-ins, and a
        /// jar is the store `tinker --profile NAME` uses ("default": the
        /// default jar; "temp": a new throwaway jar, gone with its last tab).
        /// macOS 14+
        #[arg(long)]
        jar: Option<String>,
        /// Load this cookie fixture into the jar first (`cookies fixture save`)
        #[arg(long)]
        seed: Option<String>,
        /// Open it in a new window ("new") or window N (tab list shows them)
        #[arg(long)]
        window: Option<String>,
    },
    /// Move tab ID to a new window ("new") or window N; its page keeps running
    Move {
        id: usize,
        #[arg(long)]
        window: String,
    },
    /// Switch to tab ID
    Switch { id: usize },
    /// Close tab ID (closing the last tab opens the control center in its place)
    Close { id: usize },
}

#[derive(Debug)]
pub enum CtlError {
    /// Nothing answering at the endpoint.
    Unreachable(String),
    /// Tinker answered but the command failed.
    Failed(String),
}

impl CtlError {
    pub fn exit_code(&self) -> i32 {
        match self {
            CtlError::Unreachable(_) => 3,
            CtlError::Failed(_) => 1,
        }
    }
}

impl std::fmt::Display for CtlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CtlError::Unreachable(msg) | CtlError::Failed(msg) => f.write_str(msg),
        }
    }
}

/// Run a `tinker ctl` invocation; returns the process exit code.
pub async fn run(args: CtlArgs) -> i32 {
    let api = Api::new(&args.endpoint);
    // A command that needs the browser starts it: asking for a tab means
    // wanting Tinker up. In the background, and said on stderr, so stdout
    // stays the command's.
    if needs_browser(&args) && may_start(&args, std::env::var("TINKER_START").ok().as_deref()) {
        if let Ok(want) = want_for(&args, true, false) {
            match ensure_running(&api, want, Duration::from_secs(30)).await {
                Ok((health, Some(took))) => eprintln!(
                    "Started Tinker (pid {}, profile {}) in {:.1}s",
                    health["pid"],
                    health["profile"].as_str().unwrap_or("default"),
                    took.as_secs_f64()
                ),
                Ok(_) => {}
                Err(e) => {
                    eprintln!("tinker ctl: {}", e);
                    return e.exit_code();
                }
            }
        }
        // Not this machine's endpoint: nothing to start; the command says
        // it can't reach it.
    }
    match dispatch(&api, &args).await {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("tinker ctl: {}", e);
            e.exit_code()
        }
    }
}

struct Api {
    endpoint: String,
    client: Client<HttpConnector>,
}

impl Api {
    fn new(endpoint: &str) -> Self {
        Api {
            endpoint: endpoint.trim_end_matches('/').to_string(),
            client: Client::new(),
        }
    }

    /// One API call. Returns the decoded `data` of a successful envelope.
    async fn call(&self, method: Method, path: &str, payload: Option<Value>, timeout: Duration) -> Result<Value, CtlError> {
        let uri = format!("{}{}", self.endpoint, path);
        let body = payload.map(|p| Body::from(p.to_string())).unwrap_or_else(Body::empty);
        let request = Request::builder()
            .method(method)
            .uri(&uri)
            .header("content-type", "application/json")
            .body(body)
            .map_err(|e| CtlError::Unreachable(format!("bad endpoint {}: {}", self.endpoint, e)))?;

        let response = tokio::time::timeout(timeout, self.client.request(request))
            .await
            .map_err(|_| CtlError::Failed(format!("no answer from {} within {}s", uri, timeout.as_secs())))?
            .map_err(|e| {
                if e.is_connect() {
                    // Refused is plain "not running"; anything else (no route,
                    // a firewall) is worth showing. By kind, not message: each
                    // OS words refusal its own way.
                    CtlError::Unreachable(if refused(&e) {
                        format!("Tinker isn't running at {}", self.endpoint)
                    } else {
                        format!("Tinker isn't answering at {} ({})", self.endpoint, e)
                    })
                } else {
                    CtlError::Failed(format!("request to {} failed: {}", uri, e))
                }
            })?;

        let status = response.status();
        let bytes = tokio::time::timeout(timeout, body::to_bytes(response.into_body()))
            .await
            .map_err(|_| CtlError::Failed(format!("reply from {} stalled", uri)))?
            .map_err(|e| CtlError::Failed(format!("reading reply from {}: {}", uri, e)))?;

        let envelope: Value = serde_json::from_slice(&bytes).map_err(|_| {
            CtlError::Failed(format!("HTTP {} from {}: {}", status, uri, String::from_utf8_lossy(&bytes).trim()))
        })?;
        if !status.is_success() || envelope["success"] == Value::Bool(false) {
            let reason = envelope["error"].as_str().map(str::to_string)
                .unwrap_or_else(|| format!("HTTP {}", status));
            return Err(CtlError::Failed(reason));
        }
        Ok(decode(envelope["data"].clone()))
    }

    async fn get(&self, path: &str) -> Result<Value, CtlError> {
        self.call(Method::GET, path, None, CALL_TIMEOUT).await
    }

    async fn post(&self, path: &str, payload: Value) -> Result<Value, CtlError> {
        self.call(Method::POST, path, Some(payload), CALL_TIMEOUT).await
    }

    async fn js(&self, script: &str, timeout: Duration) -> Result<Value, CtlError> {
        self.call(Method::POST, "/api/javascript/execute", Some(json!({ "script": script })), timeout).await
    }
}

/// API payloads come back as JSON encoded inside a JSON string, and page
/// scripts often JSON.stringify their own result: peel string layers that
/// parse as JSON.
fn decode(mut value: Value) -> Value {
    for _ in 0..3 {
        let Value::String(ref s) = value else { break };
        match serde_json::from_str::<Value>(s) {
            Ok(inner) => value = inner,
            Err(_) => break,
        }
    }
    value
}

fn selector(target: &Target) -> Value {
    let mut sel = if target.css {
        json!({ "css": target.target })
    } else if target.xpath {
        json!({ "xpath": target.target })
    } else {
        json!({ "text": target.target })
    };
    if let Some(index) = target.index {
        sel["index"] = json!(index);
    }
    sel
}

fn describe(target: &Target) -> String {
    let kind = if target.css { "css" } else if target.xpath { "xpath" } else { "text" };
    format!("{} {:?}", kind, target.target)
}

fn print_value(value: &Value) {
    match value {
        Value::String(s) => println!("{}", s),
        other => println!("{}", serde_json::to_string_pretty(other).unwrap_or_default()),
    }
}

/// Wait (8s at most, inside the API's 10s) until the page has had no request
/// in flight for a second: Tinker's own counter when the page has it, else a
/// stable resource count. Answers whether it went quiet.
const SETTLE_JS: &str = r#"
(async function () {
    function sleep(ms) { return new Promise(function (r) { setTimeout(r, ms); }); }
    var deadline = Date.now() + 8000, quietSince = null, last = -1;
    while (Date.now() < deadline) {
        var busy = typeof window.__tinkerInFlight === 'number' ? window.__tinkerInFlight : 0;
        var count = performance.getEntriesByType('resource').length;
        var quiet = busy === 0 && count === last;
        last = count;
        if (!quiet) {
            quietSince = null;
        } else if (quietSince === null) {
            quietSince = Date.now();
        } else if (Date.now() - quietSince >= 1000) {
            return true;
        }
        await sleep(200);
    }
    return false;
})()
"#;

/// A broker connection for the display commands.
async fn display_client(broker: Option<&str>) -> Result<tinker::display::DisplayClient, CtlError> {
    let url = tinker::display::broker_url(broker).ok_or_else(|| CtlError::Failed(
        "no broker: pass --broker, or set TINKER_BROKER (or AWSIP/AWSPORT)".to_string(),
    ))?;
    tinker::display::DisplayClient::connect(&url, &format!("tinker-ctl-{}", std::process::id()))
        .await
        .map_err(CtlError::Unreachable)
}

/// Who holds a screen: --by, else TINKER_AGENT, else $USER.
fn holder(by: Option<&str>) -> String {
    by.map(str::to_string)
        .or_else(|| std::env::var("TINKER_AGENT").ok())
        .or_else(|| std::env::var("USER").ok())
        .unwrap_or_else(|| "someone".to_string())
}

/// Announce `event` in the current project's Titan voice, if titancall is
/// installed: fire and forget, never failing the command. titancall's own mute
/// (`titancall off`) applies; TINKER_TITANCALL=0 silences Tinker alone.
fn titancall(event: &str) {
    if std::env::var("TINKER_TITANCALL").map_or(false, |v| v == "0") {
        return;
    }
    let _ = std::process::Command::new("titancall")
        .arg(event)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// `scheme://host[:port]` of a URL.
fn origin_of(url: &str) -> Result<String, CtlError> {
    let parsed = url::Url::parse(url).map_err(|e| CtlError::Failed(format!("not a URL: {} ({})", url, e)))?;
    Ok(parsed.origin().ascii_serialization())
}

/// Does the live commit match the expected one? Either may be abbreviated.
fn sha_matches(live: &str, expected: &str) -> bool {
    let (live, expected) = (live.trim().to_ascii_lowercase(), expected.trim().to_ascii_lowercase());
    !live.is_empty() && !expected.is_empty() && (live.starts_with(&expected) || expected.starts_with(&live))
}

/// Run a deploy check in a tab of its own and answer the report; the user's
/// tab is active again afterwards.
async fn deploy_check(
    api: &Api,
    url: &str,
    expect_sha: Option<&str>,
    views: &[String],
    timeout: Duration,
) -> Result<Value, CtlError> {
    let origin = origin_of(url)?;
    let started_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    let tabs = api.get("/api/tabs").await?;
    let previous = tabs.as_array().and_then(|t| t.iter().find(|t| t["active"] == true)).and_then(|t| t["id"].as_u64());
    let known: Vec<u64> = tabs.as_array().map(|t| t.iter().filter_map(|t| t["id"].as_u64()).collect()).unwrap_or_default();
    api.post("/api/tabs", json!({ "url": "about:blank" })).await?;
    // The new tab is the one we haven't seen.
    let mut tab = None;
    for _ in 0..30 {
        let now = api.get("/api/tabs").await?;
        tab = now.as_array().and_then(|t| t.iter().filter_map(|t| t["id"].as_u64()).find(|id| !known.contains(id)));
        if tab.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let result = check_in_tab(api, url, &origin, expect_sha, views, timeout, started_ms).await;
    if let Some(id) = tab {
        let _ = api.call(Method::DELETE, &format!("/api/tabs/{}", id), None, CALL_TIMEOUT).await;
    }
    if let Some(id) = previous {
        let _ = api.post(&format!("/api/tabs/{}/activate", id), json!({})).await;
    }
    result
}

async fn check_in_tab(
    api: &Api,
    url: &str,
    origin: &str,
    expect_sha: Option<&str>,
    views: &[String],
    timeout: Duration,
    started_ms: u64,
) -> Result<Value, CtlError> {
    let dir = default_shot_path().with_file_name(format!("check-{}", chrono::Local::now().format("%Y%m%d-%H%M%S")));
    let mut passed = true;

    // The views: PATH or PATH=TEXT, relative to the site.
    let wanted: Vec<(String, Option<String>)> = if views.is_empty() {
        vec![(url.to_string(), None)]
    } else {
        views.iter().map(|v| {
            let (path, text) = match v.split_once('=') {
                Some((path, text)) => (path, Some(text.to_string())),
                None => (v.as_str(), None),
            };
            let full = if path.starts_with("http") { path.to_string() } else { format!("{}{}", origin, path) };
            (full, text)
        }).collect()
    };

    let mut pages = Vec::new();
    let mut version = Value::Null;
    for (n, (view, text)) in wanted.iter().enumerate() {
        let loaded = open_and_wait(api, view, timeout).await?;
        let mut page = json!({ "url": view, "loaded": loaded.is_some() });
        if let Some((info, elapsed)) = &loaded {
            page["seconds"] = json!(elapsed.as_secs_f64());
            page["title"] = info["title"].clone();
        }
        if let (Some(text), true) = (text, loaded.is_some()) {
            let probe = format!("document.body && document.body.innerText.includes({})", js::literal(&text));
            let found = poll(api, &probe, timeout).await?;
            page["text"] = json!(text);
            page["text_found"] = json!(found.is_some());
            passed &= found.is_some();
        }
        passed &= loaded.is_some();
        // The deployed commit, read in the site's own page (version.json has no CORS headers).
        if n == 0 && loaded.is_some() {
            version = api.js(
                "fetch('/version.json', { cache: 'no-store' }).then(function (r) { return r.ok ? r.json() : null; })",
                CALL_TIMEOUT,
            ).await.unwrap_or(Value::Null);
        }
        // Let the page finish its requests before moving on: leaving mid-fetch
        // makes it log the aborted requests as errors, which aren't the deploy's.
        if loaded.is_some() {
            let quiet = api.js(SETTLE_JS, CALL_TIMEOUT).await.map(|v| v == true).unwrap_or(false);
            page["settled"] = json!(quiet);
        }
        let shot = dir.join(format!("{:02}-{}.png", n + 1, slug(view.trim_start_matches(origin))));
        if save_shot(api, &shot, false).await.is_ok() {
            page["screenshot"] = json!(shot);
        }
        pages.push(page);
    }

    let live_sha = version["commitHash"].as_str().unwrap_or("").to_string();
    let sha_ok = expect_sha.map(|sha| sha_matches(&live_sha, sha));
    if sha_ok == Some(false) {
        passed = false;
    }

    // Errors from this site since the check began (any tab on the origin).
    let logs = api.get("/api/console/logs").await.unwrap_or(Value::Null);
    let mut errors: Vec<Value> = Vec::new();
    for error in logs["errors"].as_array().into_iter().flatten() {
        let from_site = error["filename"].as_str().map_or(true, |f| f.is_empty() || f.starts_with(origin));
        if error["timestamp"].as_u64().unwrap_or(0) >= started_ms && from_site {
            errors.push(json!({ "kind": error["error_type"], "message": error["message"] }));
        }
    }
    for message in logs["messages"].as_array().into_iter().flatten() {
        let from_site = message["source"]["url"].as_str().map_or(true, |u| u.starts_with(origin));
        if message["level"] == "error" && message["timestamp"].as_u64().unwrap_or(0) >= started_ms && from_site {
            errors.push(json!({ "kind": "console.error", "message": message["message"] }));
        }
    }
    passed &= errors.is_empty();

    Ok(json!({
        "site": origin,
        "version": version,
        "expected_sha": expect_sha,
        "sha_matches": sha_ok,
        "pages": pages,
        "console_errors": errors,
        "passed": passed,
    }))
}

fn print_check(report: &Value) {
    let mark = |ok: bool| if ok { "ok  " } else { "FAIL" };
    println!("Deploy check: {}", report["site"].as_str().unwrap_or("?"));
    let version = &report["version"];
    let sha = version["commitHash"].as_str().unwrap_or("?");
    let detail = format!("{} ({}, built {})", sha, version["branch"].as_str().unwrap_or("?"), version["buildDate"].as_str().unwrap_or("?"));
    match (report["sha_matches"].as_bool(), report["expected_sha"].as_str()) {
        (Some(ok), Some(expected)) => println!("  {} version  {}  expected {}", mark(ok), detail, expected),
        _ => println!("       version  {}", if version.is_null() { "no /version.json".to_string() } else { detail }),
    }
    for page in report["pages"].as_array().into_iter().flatten() {
        let loaded = page["loaded"] == true;
        let text_ok = page["text_found"].as_bool().unwrap_or(true);
        let mut line = format!("  {} {}", mark(loaded && text_ok), one_line(page["url"].as_str().unwrap_or("?")));
        if let Some(seconds) = page["seconds"].as_f64() {
            line += &format!("  loaded in {:.1}s", seconds);
        } else {
            line += "  didn't finish loading";
        }
        if let Some(text) = page["text"].as_str() {
            line += &format!("; {:?} {}", text, if text_ok { "shown" } else { "NOT shown" });
        }
        println!("{}", line);
        if let Some(shot) = page["screenshot"].as_str() {
            println!("         {}", shot);
        }
    }
    let errors = report["console_errors"].as_array().map_or(0, |e| e.len());
    println!("  {} console  {} error(s)", mark(errors == 0), errors);
    for error in report["console_errors"].as_array().into_iter().flatten().take(10) {
        println!("         {}: {}", one_line(error["kind"].as_str().unwrap_or("error")), one_line(error["message"].as_str().unwrap_or("")));
    }
    println!("{}", if report["passed"] == true { "PASS" } else { "FAIL" });
}

/// Baselines and diffs live beside the screenshots, ~/.tinker/screenshots.
fn visual_tester_dir() -> std::path::PathBuf {
    default_shot_path().parent().map(|d| d.to_path_buf()).unwrap_or_default()
}

fn visual_tester() -> tinker::browser::VisualTester {
    tinker::browser::VisualTester::new(visual_tester_dir().to_string_lossy().to_string())
}

/// A baseline name becomes part of a file name: letters, digits, - and _ only.
fn baseline_name(name: &str) -> Result<String, CtlError> {
    if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        Ok(name.to_string())
    } else {
        Err(CtlError::Failed(format!("baseline names use letters, digits, - and _ only: {:?}", name)))
    }
}

/// The active tab's page as a screenshot, through the API.
async fn take_shot(api: &Api) -> Result<tinker::browser::ScreenshotResult, CtlError> {
    let shot = api.call(Method::POST, "/api/screenshot", Some(json!({})), CALL_TIMEOUT).await?;
    serde_json::from_value(shot).map_err(|e| CtlError::Failed(format!("bad screenshot reply: {}", e)))
}

/// Most schemes `themes` will step through before deciding the button loops forever.
const MAX_SCHEMES: usize = 40;
const CONTRAST_AUDIT_JS: &str = include_str!("templates/contrast_audit.js");
/// The site's scheme cycler: the `Current: <name>. Tap → <next>` button whose
/// label says Color (its neighbour cycles the wording, Text).
const SCHEME_BUTTON_JS: &str = r#"
function __tinkerSchemeButton() {
    return Array.from(document.querySelectorAll('button[aria-label^="Current:"]'))
        .find(function (b) { return /Color/i.test(b.textContent || ''); }) || null;
}
function __tinkerSchemeName(b) {
    var m = /^Current:\s*([^.]+)\./.exec((b && b.getAttribute('aria-label')) || '');
    return m ? m[1].trim() : null;
}
"#;
/// Click the Color button, wait (3s at most) for its label to change, let the
/// styles settle, and answer with the new scheme's name. Timers only, against
/// a clock: when Tinker's window is behind others WebKit marks the page hidden,
/// pauses requestAnimationFrame and throttles timers to about a second.
const NEXT_SCHEME_JS: &str = r#"
(async function () {
    function sleep(ms) { return new Promise(function (r) { setTimeout(r, ms); }); }
    var button = __tinkerSchemeButton();
    if (!button) throw new Error('no Color scheme button');
    var before = __tinkerSchemeName(button);
    button.click();
    var deadline = Date.now() + 3000;
    while (__tinkerSchemeName(__tinkerSchemeButton()) === before && Date.now() < deadline) {
        await sleep(50);
    }
    await sleep(300);
    return __tinkerSchemeName(__tinkerSchemeButton());
})()
"#;

/// Audit and screenshot each scheme from `first` round to `first` again.
async fn audit_schemes(api: &Api, first: &str, dir: &std::path::Path) -> Result<Vec<Value>, CtlError> {
    let mut schemes: Vec<Value> = Vec::new();
    let mut current = first.to_string();
    for n in 1..=MAX_SCHEMES {
        let audit = api.js(CONTRAST_AUDIT_JS, CALL_TIMEOUT).await?;
        let path = dir.join(format!("{:02}-{}.png", n, slug(&current)));
        save_shot(api, &path, false).await?;
        schemes.push(json!({
            "scheme": current,
            "checked": audit["checked"],
            "failing": audit["failing"],
            "worst": audit["worst"],
            "issues": audit["issues"],
            "screenshot": path,
        }));
        let next = next_scheme(api).await?;
        if next.is_empty() || next == current {
            return Err(CtlError::Failed(format!("the Color button didn't move off {}", current)));
        }
        if next == first {
            return Ok(schemes);
        }
        current = next;
    }
    Err(CtlError::Failed(format!("{} never came round again after {} schemes", first, MAX_SCHEMES)))
}

async fn next_scheme(api: &Api) -> Result<String, CtlError> {
    let next = api.js(&format!("{}{}", SCHEME_BUTTON_JS, NEXT_SCHEME_JS), CALL_TIMEOUT).await?;
    Ok(next.as_str().unwrap_or("").to_string())
}

/// Best effort: step the Color button round until `name` is back.
async fn restore_scheme(api: &Api, name: &str) {
    for _ in 0..MAX_SCHEMES {
        match scheme_name(api).await {
            Ok(Some(current)) if current == name => return,
            Ok(Some(_)) => {}
            _ => return,
        }
        if next_scheme(api).await.is_err() {
            return;
        }
    }
}

async fn scheme_name(api: &Api) -> Result<Option<String>, CtlError> {
    let name = api.js(&format!("{}__tinkerSchemeName(__tinkerSchemeButton())", SCHEME_BUTTON_JS), CALL_TIMEOUT).await?;
    Ok(name.as_str().map(str::to_string))
}

/// Take a screenshot of the active tab and write it to `path`; answers the
/// screenshot's width, height and size.
async fn save_shot(api: &Api, path: &std::path::Path, chrome: bool) -> Result<Value, CtlError> {
    use base64::{engine::general_purpose, Engine as _};
    let request = json!({ "options": { "include_chrome": chrome } });
    let shot = api.call(Method::POST, "/api/screenshot", Some(request), CALL_TIMEOUT).await?;
    let data = shot["data"].as_str()
        .ok_or_else(|| CtlError::Failed("the screenshot reply has no image".to_string()))?;
    let png = general_purpose::STANDARD.decode(data)
        .map_err(|e| CtlError::Failed(format!("bad screenshot data: {}", e)))?;
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)
            .map_err(|e| CtlError::Failed(format!("creating {}: {}", dir.display(), e)))?;
    }
    std::fs::write(path, &png)
        .map_err(|e| CtlError::Failed(format!("writing {}: {}", path.display(), e)))?;
    Ok(json!({ "width": shot["width"], "height": shot["height"], "bytes": png.len() }))
}

fn slug(name: &str) -> String {
    let slug: String = name.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
        .collect();
    slug.split('-').filter(|s| !s.is_empty()).collect::<Vec<_>>().join("-")
}

/// One row per scheme, then the worst offenders across them.
fn print_themes(first: &str, schemes: &[Value]) {
    println!("{} color scheme(s), back on {}", schemes.len(), first);
    println!("  #  {:<22} {:>7} {:>9} {:>7}  screenshot", "scheme", "checked", "below AA", "worst");
    for (i, s) in schemes.iter().enumerate() {
        let worst = s["worst"].as_f64().map_or("-".to_string(), |w| format!("{:.2}:1", w));
        println!(
            "{:>3}  {:<22} {:>7} {:>9} {:>7}  {}",
            i + 1,
            s["scheme"].as_str().unwrap_or("?"),
            s["checked"].as_u64().unwrap_or(0),
            s["failing"].as_u64().unwrap_or(0),
            worst,
            s["screenshot"].as_str().unwrap_or(""),
        );
    }
    let mut issues: Vec<(f64, String)> = schemes.iter()
        .flat_map(|s| s["issues"].as_array().into_iter().flatten().map(move |i| {
            let line = format!(
                "{:<20} {:.2}:1 (needs {})  {:?}  {}  {} on {}{}",
                s["scheme"].as_str().unwrap_or("?"),
                i["ratio"].as_f64().unwrap_or(0.0),
                i["needed"],
                i["text"].as_str().unwrap_or(""),
                i["where"].as_str().unwrap_or(""),
                i["fg"].as_str().unwrap_or(""),
                i["bg"].as_str().unwrap_or(""),
                if i["bgGuessed"] == true { " (over a gradient: approximate)" } else { "" },
            );
            (i["ratio"].as_f64().unwrap_or(0.0), line)
        }))
        .collect();
    if issues.is_empty() {
        println!("No text below WCAG AA in any scheme.");
        return;
    }
    issues.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    println!("\nWorst offenders:");
    for (_, line) in issues.iter().take(15) {
        println!("  {}", line);
    }
}

/// `~/.tinker/screenshots/themes-<local time>/`.
fn default_themes_dir() -> std::path::PathBuf {
    default_shot_path()
        .with_file_name(format!("themes-{}", chrono::Local::now().format("%Y%m%d-%H%M%S")))
}

/// `~/.tinker/screenshots/shot-<local time>.png`.
fn default_shot_path() -> std::path::PathBuf {
    let home = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).unwrap_or_else(|_| ".".to_string());
    std::path::PathBuf::from(home)
        .join(".tinker")
        .join("screenshots")
        .join(format!("shot-{}.png", chrono::Local::now().format("%Y%m%d-%H%M%S")))
}

/// One line per console message, then the uncaught errors.
fn print_console(logs: &Value) {
    for message in logs["messages"].as_array().into_iter().flatten() {
        println!(
            "{:<5}  {}  ({})",
            one_line(message["level"].as_str().unwrap_or("?")),
            one_line(message["message"].as_str().unwrap_or("")),
            one_line(message["source"]["url"].as_str().unwrap_or("?")),
        );
    }
    for error in logs["errors"].as_array().into_iter().flatten() {
        println!(
            "THROW  {}: {}  ({}:{})",
            one_line(error["error_type"].as_str().unwrap_or("Error")),
            one_line(error["message"].as_str().unwrap_or("")),
            one_line(error["filename"].as_str().unwrap_or("?")),
            error["line"],
        );
    }
}

/// One line per tab: active marker, id, title, URL.
fn print_jars(reply: &Value) {
    let Some(jars) = reply["jars"].as_array() else {
        return print_value(reply);
    };
    println!("This window: {}", reply["window"]["label"].as_str().unwrap_or("?"));
    if jars.is_empty() {
        println!("No jars yet: tinker ctl tab new URL --jar NAME");
    }
    for jar in jars {
        let open = jar["open"].as_u64().unwrap_or(0);
        println!(
            "  {:<20} {}  {:<8} {}",
            jar["name"].as_str().unwrap_or(""),
            jar["colour"].as_str().unwrap_or(""),
            if open == 0 { String::new() } else { format!("{} open", open) },
            if jar["throwaway"] == json!(true) { "throwaway" } else { "" },
        );
    }
}

fn print_tabs(tabs: &Value) {
    let Some(tabs) = tabs.as_array() else {
        return print_value(tabs);
    };
    // Several windows: each window's tabs under its number.
    let mut windows: Vec<u64> = tabs.iter().filter_map(|t| t["window"].as_u64()).collect();
    windows.dedup();
    let several = { let mut all = windows.clone(); all.sort(); all.dedup(); all.len() > 1 };
    let mut tabs: Vec<&Value> = tabs.iter().collect();
    if several {
        tabs.sort_by_key(|t| windows.iter().position(|w| Some(*w) == t["window"].as_u64()));
    }
    let mut last_window = None;
    for tab in tabs {
        if several && tab["window"].as_u64() != last_window {
            last_window = tab["window"].as_u64();
            println!("Window {}:", tab["window"]);
        }
        let title: String = one_line(tab["title"].as_str().unwrap_or("")).chars().take(40).collect();
        let jar = tab["jar"].as_str().map(|jar| format!("[{}] ", jar)).unwrap_or_default();
        println!(
            "{} {:>3}  {:<40}  {}{}",
            if tab["active"].as_bool() == Some(true) { "*" } else { " " },
            tab["id"],
            title,
            jar,
            one_line(tab["url"].as_str().unwrap_or("")),
        );
    }
}

/// One line per action: keys, label, and `*` where the user changed it;
/// problems with the keybindings file first.
fn print_keys(keys: &Value) {
    let Some(shortcuts) = keys["shortcuts"].as_array() else {
        return print_value(keys);
    };
    for problem in keys["problems"].as_array().into_iter().flatten() {
        println!("! {}", problem.as_str().unwrap_or_default());
    }
    for shortcut in shortcuts {
        // Where it's set: Tinker's own file (*), the shared one every Madness
        // app reads (~), or nowhere (the default).
        let mark = match shortcut["source"].as_str() {
            Some("app") => "*",
            Some("shared") => "~",
            _ if shortcut["changed"].as_bool() == Some(true) => "*",
            _ => " ",
        };
        println!(
            "{} {:<10}  {}",
            mark,
            shortcut["keys"].as_str().unwrap_or("-"),
            shortcut["label"].as_str().unwrap_or_default(),
        );
    }
    println!("\n* set in {}", keys["file"].as_str().unwrap_or("~/.tinker/keybindings.json"));
    if let Some(shared) = keys["shared_file"].as_str() {
        println!("~ set in {} (every Madness app)", shared);
    }
}

fn print_page(page: &Value) {
    println!("  url    {}", one_line(page["url"].as_str().unwrap_or("?")));
    println!("  title  {}", one_line(page["title"].as_str().unwrap_or("")));
    let viewport = match (page["viewport"]["width"].as_u64(), page["viewport"]["height"].as_u64()) {
        (Some(w), Some(h)) => format!(" · {}x{} viewport", w, h),
        _ => String::new(),
    };
    println!(
        "  state  {} · {} elements{}",
        page["readyState"].as_str().unwrap_or("?"),
        page["elementCount"].as_u64().map(|n| n.to_string()).unwrap_or_else(|| "?".into()),
        viewport
    );
}

fn print_element(element: &Value) {
    let tag = element["tagName"].as_str().unwrap_or("?").to_lowercase();
    let text: String = element["textContent"].as_str().unwrap_or("")
        .split_whitespace().collect::<Vec<_>>().join(" ");
    let text = if text.chars().count() > 60 { format!("{}…", text.chars().take(60).collect::<String>()) } else { text };
    let b = &element["bounds"];
    println!(
        "<{}> {:?} at ({:.0}, {:.0}) {:.0}x{:.0}",
        tag, text,
        b["x"].as_f64().unwrap_or(0.0), b["y"].as_f64().unwrap_or(0.0),
        b["width"].as_f64().unwrap_or(0.0), b["height"].as_f64().unwrap_or(0.0)
    );
    if let Some(path) = element["cssPath"].as_str() {
        println!("  css  {}", path);
    }
}

/// Poll `probe` (a JS expression) until it yields something other than
/// false / null / "" or the deadline passes. Transient failures (the page
/// mid-navigation, a probe timing out) keep polling; an unreachable Tinker
/// stops at once.
/// Navigate the active tab and wait for the new document to finish loading;
/// answers `{url, title}` and how long it took, or None on timeout.
async fn open_and_wait(api: &Api, url: &str, timeout: Duration) -> Result<Option<(Value, Duration)>, CtlError> {
    // Mark the current document so the wait can tell the new page from the old
    // one (a fresh document won't carry the marker).
    let nonce = format!("{:x}", std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
    let marked = api.js(&format!("window.__tinkerCtlNav = {}; true", js::literal(&nonce)), POLL_TIMEOUT).await.is_ok();
    api.post("/api/navigate", json!({ "url": url })).await?;
    if !marked {
        eprintln!("tinker ctl: couldn't mark the current page; the load wait may return early");
    }
    let probe = format!(
        "(window.__tinkerCtlNav !== {} && document.readyState === 'complete') \
         ? JSON.stringify({{ url: location.href, title: document.title }}) : ''",
        js::literal(&nonce)
    );
    poll(api, &probe, timeout).await
}

async fn poll(api: &Api, probe: &str, timeout: Duration) -> Result<Option<(Value, Duration)>, CtlError> {
    let start = Instant::now();
    loop {
        match api.js(probe, POLL_TIMEOUT).await {
            Ok(Value::Bool(false)) | Ok(Value::Null) => {}
            Ok(Value::String(s)) if s.is_empty() => {}
            Ok(value) => return Ok(Some((value, start.elapsed()))),
            Err(e @ CtlError::Unreachable(_)) => return Err(e),
            Err(CtlError::Failed(_)) => {}
        }
        if start.elapsed() >= timeout {
            return Ok(None);
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

async fn find(api: &Api, target: &Target) -> Result<Value, CtlError> {
    let element = api.post("/api/element/find", json!({ "selector": selector(target) })).await?;
    if element.is_null() || element == json!({}) {
        return Err(CtlError::Failed(format!("no element matches {}", describe(target))));
    }
    Ok(element)
}

async fn interact(api: &Api, target: &Target, interaction: Value) -> Result<Value, CtlError> {
    let result = api.post(
        "/api/element/interact",
        json!({ "selector": selector(target), "interaction": interaction }),
    ).await?;
    // The page reports misses inside a successful envelope.
    if result["success"] == Value::Bool(false) {
        let reason = result["error"].as_str().unwrap_or("interaction failed");
        return Err(CtlError::Failed(format!("{} ({})", reason, describe(target))));
    }
    Ok(result)
}

async fn dispatch(api: &Api, args: &CtlArgs) -> Result<(), CtlError> {
    let as_json = args.json;
    match &args.command {
        CtlCommand::Status => {
            let health = api.call(Method::GET, "/health", None, Duration::from_secs(5)).await?;
            let version = health["version"].as_str().unwrap_or("?").to_string();
            let page = api.get("/api/page/info").await;
            if as_json {
                let page_json = page.as_ref().map(Clone::clone).unwrap_or(Value::Null);
                print_value(&json!({ "endpoint": api.endpoint, "health": health, "page": page_json }));
            } else {
                println!("Tinker {} at {}", version, api.endpoint);
                if let Ok(ref page) = page {
                    print_page(page);
                }
            }
            page.map(|_| ()).map_err(|e| CtlError::Failed(format!("API is up but the page isn't answering: {}", e)))
        }

        CtlCommand::Open { url, no_wait, timeout } => {
            if *no_wait {
                api.post("/api/navigate", json!({ "url": url })).await?;
                println!("Navigating to {}", url);
                return Ok(());
            }
            match open_and_wait(api, url, Duration::from_secs_f64(*timeout)).await? {
                Some((page, elapsed)) => {
                    if as_json {
                        print_value(&page);
                    } else {
                        println!("Loaded {} in {:.1}s", page["url"].as_str().unwrap_or(url), elapsed.as_secs_f64());
                        println!("  title  {}", page["title"].as_str().unwrap_or(""));
                    }
                    Ok(())
                }
                None => Err(CtlError::Failed(format!("{} didn't finish loading within {}s", url, timeout))),
            }
        }

        CtlCommand::Info => {
            let page = api.get("/api/page/info").await?;
            if as_json { print_value(&page) } else { print_page(&page) }
            Ok(())
        }

        CtlCommand::Js { script, is_async, chrome } => {
            let script = if script == "-" {
                let mut buf = String::new();
                std::io::stdin().read_to_string(&mut buf)
                    .map_err(|e| CtlError::Failed(format!("reading script from stdin: {}", e)))?;
                buf
            } else {
                script.clone()
            };
            // The page awaits a returned Promise, so an async IIFE is all --async needs.
            let script = if *is_async { format!("(async () => {{\n{}\n}})()", script) } else { script };
            let value = if *chrome {
                api.call(Method::POST, "/api/javascript/execute", Some(json!({ "script": script, "chrome": true })), CALL_TIMEOUT).await?
            } else {
                api.js(&script, CALL_TIMEOUT).await?
            };
            print_value(&value);
            Ok(())
        }

        CtlCommand::Find { target } => {
            let element = find(api, target).await?;
            if as_json { print_value(&element) } else { print_element(&element) }
            Ok(())
        }

        CtlCommand::Click { target } => {
            let result = interact(api, target, json!({ "type": "click" })).await?;
            if as_json {
                print_value(&result);
            } else {
                print!("Clicked ");
                print_element(&result["elementInfo"]);
            }
            Ok(())
        }

        CtlCommand::Type { target, text } => {
            let result = interact(api, target, json!({ "type": "type", "text": text })).await?;
            if as_json {
                print_value(&result);
            } else {
                print!("Typed {} chars into ", text.chars().count());
                print_element(&result["elementInfo"]);
            }
            Ok(())
        }

        CtlCommand::Highlight { target, color } => {
            // The highlight endpoint is fire-and-forget, so check the target
            // exists first; otherwise a typo would "succeed" silently.
            let element = find(api, target).await?;
            let mut payload = json!({ "selector": selector(target) });
            if let Some(color) = color {
                payload["color"] = json!(color);
            }
            api.post("/api/element/highlight", payload).await?;
            if as_json {
                print_value(&element);
            } else {
                print!("Highlighted ");
                print_element(&element);
            }
            Ok(())
        }

        CtlCommand::Wait { until, timeout } => {
            let (probe, what) = if let Some(text) = &until.text {
                (
                    format!(
                        "!!document.body && (document.body.innerText.includes({0}) || document.body.textContent.includes({0}))",
                        js::literal(&text)
                    ),
                    format!("text {:?}", text),
                )
            } else if let Some(css) = &until.css {
                (format!("!!document.querySelector({})", js::literal(&css)), format!("css {:?}", css))
            } else if let Some(url) = &until.url {
                (format!("location.href.includes({})", js::literal(&url)), format!("url containing {:?}", url))
            } else if let Some(title) = &until.title {
                (format!("document.title.includes({})", js::literal(&title)), format!("title containing {:?}", title))
            } else if let Some(expr) = &until.js {
                (format!("!!({})", expr), format!("js {:?}", expr))
            } else {
                unreachable!("clap requires one wait condition")
            };
            match poll(api, &probe, Duration::from_secs_f64(*timeout)).await? {
                Some((_, elapsed)) => {
                    if as_json {
                        print_value(&json!({ "met": true, "condition": what, "seconds": elapsed.as_secs_f64() }));
                    } else {
                        println!("{} after {:.1}s", what, elapsed.as_secs_f64());
                    }
                    Ok(())
                }
                None => Err(CtlError::Failed(format!("timed out after {}s waiting for {}", timeout, what))),
            }
        }

        CtlCommand::Shot { path, chrome } => {
            let path = path.clone().unwrap_or_else(default_shot_path);
            let shot = save_shot(api, &path, *chrome).await?;
            if as_json {
                print_value(&json!({ "path": path, "width": shot["width"], "height": shot["height"], "bytes": shot["bytes"] }));
            } else {
                println!("{}  ({}x{})", path.display(), shot["width"], shot["height"]);
            }
            Ok(())
        }

        CtlCommand::Displays { site, broker } => {
            let client = display_client(broker.as_deref()).await?;
            let now = tinker::display::now_secs();
            let screens: Vec<_> = client.screens().into_iter()
                .filter(|s| site.as_deref().map_or(true, |site| s.screen == site || s.screen.starts_with(&format!("{}/", site))))
                .collect();
            if as_json {
                print_value(&json!(screens));
            } else if screens.is_empty() {
                println!("no screens{}", site.as_deref().map(|s| format!(" under {}", s)).unwrap_or_default());
            } else {
                for screen in &screens {
                    println!("{}", screen.summary(now));
                }
            }
            Ok(())
        }

        CtlCommand::Show { view, site, screen, minutes, alarm, by, broker } => {
            let client = display_client(broker.as_deref()).await?;
            let priority = if *alarm { tinker::display::Priority::Alarm } else { tinker::display::Priority::Routine };
            let by = holder(by.as_deref());
            let used = client.show(site, screen.as_deref(), view, *minutes, priority, &by).await
                .map_err(CtlError::Failed)?;
            if as_json {
                print_value(&json!({ "screen": used, "view": view, "by": by }));
            } else {
                println!("showing {} on {} (held by {}; release with `tinker ctl release {} --by {}`)", view, used, by, used, by);
            }
            Ok(())
        }

        CtlCommand::Release { screen, by, broker } => {
            let client = display_client(broker.as_deref()).await?;
            let by = holder(by.as_deref());
            let command = tinker::display::ScreenCommand::Release { by: by.clone(), request: None };
            let event = client.command(screen, command).await.map_err(CtlError::Failed)?;
            if event["accepted"] != true {
                return Err(CtlError::Failed(format!("{} refused: {}", screen, event["reason"].as_str().unwrap_or("?"))));
            }
            println!("released {}", screen);
            Ok(())
        }

        CtlCommand::Check { url, expect_sha, views, timeout, quiet } => {
            let report = deploy_check(api, url, expect_sha.as_deref(), views, Duration::from_secs_f64(*timeout)).await?;
            if as_json {
                print_value(&report);
            } else {
                print_check(&report);
            }
            if !*quiet {
                titancall(if report["passed"] == true { "success" } else { "error" });
            }
            if report["passed"] == true {
                Ok(())
            } else {
                Err(CtlError::Failed(format!("deploy check failed for {}", url)))
            }
        }

        CtlCommand::Baseline { name } => {
            let name = baseline_name(name)?;
            let shot = take_shot(api).await?;
            let path = visual_tester().create_baseline(&shot, &name)
                .map_err(|e| CtlError::Failed(format!("saving baseline: {}", e)))?;
            if as_json {
                print_value(&json!({ "name": name, "path": path, "width": shot.width, "height": shot.height }));
            } else {
                println!("baseline {}: {}  ({}x{})", name, path, shot.width, shot.height);
            }
            Ok(())
        }

        CtlCommand::Diff { name, tolerance, max } => {
            let name = baseline_name(name)?;
            let tester = visual_tester();
            let baseline = tester.load_baseline(&name)
                .map_err(|e| CtlError::Failed(format!("no baseline {:?} (make one with `tinker ctl baseline {}`): {}", name, name, e)))?;
            let shot = take_shot(api).await?;
            let result = tester.compare_screenshots(&baseline, &shot, *tolerance)
                .map_err(|e| CtlError::Failed(format!("comparing with baseline {}: {}", name, e)))?;
            let percent = result.difference_percentage * 100.0;
            let diff_path = match &result.diff_image {
                Some(data) => {
                    use base64::{engine::general_purpose, Engine as _};
                    let png = general_purpose::STANDARD.decode(data)
                        .map_err(|e| CtlError::Failed(format!("bad diff image: {}", e)))?;
                    let path = default_shot_path().with_file_name(format!("diff_{}.png", name));
                    std::fs::write(&path, png)
                        .map_err(|e| CtlError::Failed(format!("writing {}: {}", path.display(), e)))?;
                    Some(path)
                }
                None => None,
            };
            if as_json {
                print_value(&json!({
                    "name": name,
                    "percent": percent,
                    "differing_pixels": result.differing_pixels,
                    "total_pixels": result.total_pixels,
                    "diff": diff_path,
                    "passed": percent <= *max,
                }));
            } else {
                println!(
                    "{}: {:.3}% changed ({} of {} pixels){}",
                    name,
                    percent,
                    result.differing_pixels,
                    result.total_pixels,
                    diff_path.as_ref().map(|p| format!("; diff in {}", p.display())).unwrap_or_default(),
                );
            }
            if percent > *max {
                return Err(CtlError::Failed(format!("{:.3}% of {} changed (max {}%)", percent, name, max)));
            }
            Ok(())
        }

        CtlCommand::Themes { dir, check } => {
            let dir = dir.clone().unwrap_or_else(default_themes_dir);
            let first = scheme_name(api).await?
                .ok_or_else(|| CtlError::Failed("no Color scheme button on this page".to_string()))?;
            let schemes = match audit_schemes(api, &first, &dir).await {
                Ok(schemes) => schemes,
                Err(e) => {
                    // The site saves the scheme; don't leave it on a stranger one.
                    restore_scheme(api, &first).await;
                    return Err(e);
                }
            };
            if as_json {
                print_value(&json!(schemes));
            } else {
                print_themes(&first, &schemes);
            }
            let failing: u64 = schemes.iter().filter_map(|s| s["failing"].as_u64()).sum();
            if *check && failing > 0 {
                return Err(CtlError::Failed(format!("{} text element(s) below WCAG AA across the schemes", failing)));
            }
            Ok(())
        }

        CtlCommand::Console { level, check } => {
            let path = match level {
                Some(level) => format!("/api/console/logs?level={}", level),
                None => "/api/console/logs".to_string(),
            };
            let logs = api.get(&path).await?;
            if as_json {
                print_value(&logs);
            } else {
                print_console(&logs);
            }
            let errors = logs["errors"].as_array().map_or(0, |e| e.len())
                + logs["messages"].as_array().map_or(0, |m| m.iter().filter(|m| m["level"] == "error").count());
            if *check && errors > 0 {
                return Err(CtlError::Failed(format!("{} error(s) in the console", errors)));
            }
            Ok(())
        }

        step @ (CtlCommand::Back | CtlCommand::Forward | CtlCommand::Reload) => {
            let path = match step {
                CtlCommand::Back => "/api/back",
                CtlCommand::Forward => "/api/forward",
                _ => "/api/reload",
            };
            print_value(&api.post(path, json!({})).await?);
            Ok(())
        }

        CtlCommand::Keys => {
            let keys = api.get("/api/keys").await?;
            if as_json {
                print_value(&keys);
            } else {
                print_keys(&keys);
            }
            Ok(())
        }

        CtlCommand::Cookies { jar, command } => cookies(api, command, jar.as_deref(), as_json).await,
        CtlCommand::Window(WindowCommand::List) => {
            let windows = api.get("/api/windows").await?;
            if as_json {
                print_value(&windows);
                return Ok(());
            }
            for w in windows.as_array().into_iter().flatten() {
                let frame = &w["frame"];
                let place = if frame.is_object() {
                    format!("{:.0},{:.0} {:.0}x{:.0}", frame["x"].as_f64().unwrap_or(0.0), frame["y"].as_f64().unwrap_or(0.0), frame["width"].as_f64().unwrap_or(0.0), frame["height"].as_f64().unwrap_or(0.0))
                } else {
                    "not open".to_string()
                };
                let tabs = w["tabs"].as_array().map(|t| t.len()).unwrap_or(0);
                println!(
                    "{} {:>2}  {:<22} {} tab{}  {}",
                    if w["focused"] == json!(true) { "*" } else { " " },
                    w["window"],
                    place,
                    tabs,
                    if tabs == 1 { " " } else { "s" },
                    w["title"].as_str().unwrap_or("").chars().take(50).collect::<String>(),
                );
            }
            Ok(())
        }
        CtlCommand::Split { panes, rows, tabs, window } => {
            let mut request = match panes.as_str() {
                "off" | "0" | "1" => json!({ "off": true }),
                n => match n.parse::<u64>() {
                    Ok(count) if tabs.is_empty() => json!({ "count": count, "rows": rows }),
                    Ok(_) => json!({ "tabs": tabs, "rows": rows }),
                    Err(_) => return Err(CtlError::Failed(format!("panes is 2, 3 or off, not {:?}", n))),
                },
            };
            if let Some(window) = window {
                request["window"] = json!(window);
            }
            let reply = api.post("/api/split", request).await?;
            if as_json {
                print_value(&reply);
            } else {
                print_split(&reply);
            }
            Ok(())
        }
        CtlCommand::Mirror { state, hover, delay, spread_px, spread_ms, seed, window } => {
            let mut request = match state.as_str() {
                "on" => json!({ "on": true }),
                "off" => json!({ "on": false }),
                "status" => json!({}),
                other => return Err(CtlError::Failed(format!("mirror takes on, off or status, not {:?}", other))),
            };
            match hover.as_deref() {
                None => {}
                Some("on") => request["hover"] = json!(true),
                Some("off") => request["hover"] = json!(false),
                Some(other) => return Err(CtlError::Failed(format!("--hover takes on or off, not {:?}", other))),
            }
            if let Some(delay) = delay {
                request["delay_ms"] = json!(delay);
            }
            if let Some(px) = spread_px {
                request["spread_px"] = json!(px);
            }
            if let Some(ms) = spread_ms {
                request["spread_ms"] = json!(ms);
            }
            if let Some(seed) = seed {
                request["seed"] = json!(seed);
            }
            if let Some(window) = window {
                request["window"] = json!(window);
            }
            let reply = if request.as_object().is_some_and(|o| o.is_empty()) {
                api.get("/api/mirror").await?
            } else {
                api.post("/api/mirror", request).await?
            };
            if as_json {
                print_value(&reply);
            } else {
                print_mirror(&reply);
            }
            Ok(())
        }
        CtlCommand::Compare(command) => compare_command(api, command, as_json).await,
        CtlCommand::Jar(JarCommand::List) => {
            let reply = api.post("/api/cookies", json!({ "op": "jars" })).await?;
            if as_json {
                print_value(&reply);
            } else {
                print_jars(&reply);
            }
            Ok(())
        }
        CtlCommand::Jar(JarCommand::Rename { name, new_name }) => {
            let reply = api.post("/api/cookies", json!({ "op": "rename_jar", "jar": name, "to": new_name })).await?;
            if as_json {
                print_value(&reply);
            } else {
                let tabs = reply["open_tabs"].as_u64().unwrap_or(0);
                println!(
                    "Renamed jar {} to {}: same sign-ins{}",
                    name,
                    new_name,
                    if tabs > 0 { format!(", {} open tab{} moved with it", tabs, if tabs == 1 { "" } else { "s" }) } else { String::new() }
                );
            }
            Ok(())
        }
        CtlCommand::Jar(JarCommand::Delete { name, yes: _ }) => {
            let reply = api.post("/api/cookies", json!({ "op": "delete_jar", "jar": name })).await?;
            if as_json {
                print_value(&reply);
            } else if reply["store_removed_at_next_launch"] == json!(true) {
                println!("Deleted jar {}; WebKit still holds its store, so that goes when Tinker next starts", name);
            } else {
                println!("Deleted jar {}: its cookies and site data are gone", name);
            }
            Ok(())
        }

        CtlCommand::Start { background, binary, timeout } => {
            let want = want_for(args, *background, *binary)?;
            let (health, took) = ensure_running(api, want, Duration::from_secs(*timeout)).await?;
            report_running(api, &health, took, as_json);
            Ok(())
        }

        CtlCommand::Restart { background, timeout } => {
            let health = match api.call(Method::GET, "/health", None, Duration::from_secs(5)).await {
                Ok(health) => health,
                // Not running: restarting it is starting it.
                Err(CtlError::Unreachable(_)) => {
                    let want = want_for(args, *background, false)?;
                    let (health, took) = ensure_running(api, want, Duration::from_secs(*timeout)).await?;
                    report_running(api, &health, took, as_json);
                    return Ok(());
                }
                Err(e) => return Err(e),
            };
            // The same profile it runs on now; an --ephemeral one can't come
            // back as itself.
            let profile = match health["profile"].as_str() {
                None | Some("default") => None,
                Some("ephemeral") => {
                    return Err(CtlError::Failed(
                        "this Tinker runs --ephemeral: its jar goes when it quits, so it can't come back as itself. \
                         Quit it, then tinker --ephemeral --api"
                            .to_string(),
                    ))
                }
                Some(name) => Some(name.to_string()),
            };
            let port = crate::launch::local_port(&api.endpoint).map_err(CtlError::Failed)?;
            quit_and_wait(api).await?;
            let want = crate::launch::Want { port, profile, background: *background, binary: false };
            let (health, took) = ensure_running(api, want, Duration::from_secs(*timeout)).await?;
            report_running(api, &health, took, as_json);
            Ok(())
        }

        CtlCommand::Autostart { state } => autostart(state.as_deref(), as_json),

        CtlCommand::Quit { no_wait } => {
            if *no_wait {
                api.post("/api/quit", json!({})).await?;
                println!("Quitting");
                return Ok(());
            }
            match quit_and_wait(api).await {
                Ok(took) => println!("Tinker quit after {:.1}s", took.as_secs_f64()),
                // Gone already: what quitting is for.
                Err(CtlError::Unreachable(_)) => println!("Tinker isn't running at {}", api.endpoint),
                Err(e) => return Err(e),
            }
            Ok(())
        }

        CtlCommand::Tab(TabCommand::List) => {
            let tabs = api.get("/api/tabs").await?;
            if as_json {
                print_value(&tabs);
            } else {
                print_tabs(&tabs);
            }
            Ok(())
        }

        CtlCommand::Tab(tab) => {
            // The tab endpoints only queue the command; they can't report
            // whether it worked (e.g. a tab id that doesn't exist).
            let reply = match tab {
                TabCommand::List => unreachable!("handled above"),
                TabCommand::New { url, jar, seed, window } => {
                    let mut body = json!({ "url": url.as_deref().unwrap_or("") });
                    if let Some(jar) = jar {
                        body["jar"] = json!(jar);
                    }
                    if let Some(seed) = seed {
                        body["seed"] = json!(seed);
                    }
                    if let Some(window) = window {
                        body["window"] = json!(window);
                    }
                    let tab = api.post("/api/tabs", body).await?;
                    if !as_json && tab["id"].is_u64() {
                        let jar = tab["jar"].as_str().map(|jar| format!(" in jar {}", jar)).unwrap_or_default();
                        let window = tab["window"].as_u64().map(|w| format!(" (window {})", w)).unwrap_or_default();
                        println!("Opened tab {}{}{}: {}", tab["id"], jar, window, tab["url"].as_str().unwrap_or(""));
                        return Ok(());
                    }
                    tab
                }
                TabCommand::Move { id, window } => {
                    let moved = api.post(&format!("/api/tabs/{}/move", id), json!({ "window": window })).await?;
                    if !as_json {
                        println!("Moved tab {} to window {}", id, moved["window"]);
                        return Ok(());
                    }
                    moved
                }
                TabCommand::Switch { id } => api.post(&format!("/api/tabs/{}/activate", id), json!({})).await?,
                TabCommand::Close { id } => {
                    api.call(Method::DELETE, &format!("/api/tabs/{}", id), None, CALL_TIMEOUT).await?
                }
            };
            print_value(&reply);
            Ok(())
        }
    }
}

/// Was a connection refused (nothing listening)? Somewhere in the error's
/// sources is the OS's io::Error.
fn refused(e: &(dyn std::error::Error + 'static)) -> bool {
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(err) = cause {
        if let Some(io) = err.downcast_ref::<std::io::Error>() {
            if io.kind() == std::io::ErrorKind::ConnectionRefused {
                return true;
            }
        }
        cause = err.source();
    }
    false
}

/// Ask Tinker to quit, and wait (15s at most) until it stops answering.
async fn quit_and_wait(api: &Api) -> Result<Duration, CtlError> {
    api.post("/api/quit", json!({})).await?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(15) {
        tokio::time::sleep(POLL_INTERVAL).await;
        if let Err(CtlError::Unreachable(_)) = api.call(Method::GET, "/health", None, POLL_TIMEOUT).await {
            return Ok(start.elapsed());
        }
    }
    Err(CtlError::Failed("Tinker is still answering 15s after being asked to quit".to_string()))
}

/// Does this command talk to the browser? `status` is the question "is it
/// up?", so it only starts it with --start; the display commands go through
/// the broker; start, restart, quit and autostart see to it themselves.
/// `window 0: 3 | 4 | 7 side by side` or `window 0: one tab at a time`.
fn print_split(reply: &Value) {
    let window = &reply["window"];
    let split = &reply["split"];
    let Some(tabs) = split["tabs"].as_array() else {
        println!("window {}: one tab at a time", window);
        return;
    };
    let ids: Vec<String> = tabs.iter().map(|t| t.to_string()).collect();
    let how = if split["axis"] == json!("rows") { "stacked" } else { "side by side" };
    println!("window {}: tabs {} {}", window, ids.join(" | "), how);
}

async fn compare_command(api: &Api, command: &CompareCommand, as_json: bool) -> Result<(), CtlError> {
    let request = match command {
        CompareCommand::Start { users, url, spec, name, baseline, window } | CompareCommand::Replay { users, url, spec, name, baseline, window, .. } => {
            let mut request = json!({ "op": if matches!(command, CompareCommand::Replay { .. }) { "replay" } else { "start" } });
            if let CompareCommand::Replay { id: Some(id), .. } = command {
                request["id"] = json!(id);
            }
            if let Some(path) = spec {
                let text = std::fs::read_to_string(path).map_err(|e| CtlError::Failed(format!("{}: {}", path.display(), e)))?;
                let parsed = crate::browser::compare::spec::parse_spec(&text).map_err(|e| CtlError::Failed(format!("{}: {}", path.display(), e)))?;
                request["spec"] = serde_json::to_value(parsed).map_err(|e| CtlError::Failed(e.to_string()))?;
            }
            if !users.is_empty() {
                request["users"] = json!(users);
            }
            for (key, value) in [("url", url), ("name", name), ("baseline", baseline)] {
                if let Some(value) = value {
                    request[key] = json!(value);
                }
            }
            if let Some(window) = window {
                request["window"] = json!(window);
            }
            request
        }
        CompareCommand::Checkpoint { label } => json!({ "op": "checkpoint", "label": label.as_deref().unwrap_or("checkpoint") }),
        CompareCommand::Stop => json!({ "op": "stop" }),
        CompareCommand::Status => json!({ "op": "status" }),
        CompareCommand::List { limit } => json!({ "op": "list", "limit": limit }),
        CompareCommand::Report { id } => json!({ "op": "report", "id": id }),
        CompareCommand::Open { id } => json!({ "op": "open", "id": id }),
    };
    let reply = match command {
        // A run's last steps are written after it stops: wait for them, so
        // a `report` right after sees the whole run.
        CompareCommand::Stop => {
            let reply = decode(api.post("/api/compare", request).await?);
            compare_wait_written(api, reply).await?
        }
        CompareCommand::Report { .. } => compare_report_when_written(api, request).await?,
        _ => decode(api.post("/api/compare", request).await?),
    };
    if as_json {
        print_value(&reply);
    } else {
        match command {
            CompareCommand::List { .. } => print_compare_list(&reply),
            CompareCommand::Report { .. } => print_compare_report(&reply),
            CompareCommand::Open { .. } => println!("opened {} in tab {}", reply["url"].as_str().unwrap_or("?"), reply["tab"]),
            _ => print_compare_status(&reply),
        }
    }
    if let CompareCommand::Report { .. } = command {
        let counts = &reply["summary"]["counts"];
        let (unexpected, error) = (counts["unexpected"].as_u64().unwrap_or(0), counts["error"].as_u64().unwrap_or(0));
        if unexpected + error > 0 {
            return Err(CtlError::Failed(format!("{} step(s) differed unexpectedly, {} couldn't be compared", unexpected, error)));
        }
    }
    Ok(())
}

/// How long `compare stop` and `report` wait for a run to be written.
const COMPARE_WRITE_WAIT: Duration = Duration::from_secs(120);

/// The status once the run `reply` names is written (or nothing was going).
async fn compare_wait_written(api: &Api, mut reply: Value) -> Result<Value, CtlError> {
    let deadline = std::time::Instant::now() + COMPARE_WRITE_WAIT;
    let mut said = false;
    while reply["id"].is_string() && !(reply["state"] == json!("idle") && reply["written"] == json!(true)) {
        if std::time::Instant::now() >= deadline {
            return Err(CtlError::Failed(format!("run {} wasn't written within {} s", reply["id"].as_str().unwrap_or("?"), COMPARE_WRITE_WAIT.as_secs())));
        }
        if !said {
            eprintln!("waiting for the run's last step to be written...");
            said = true;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        reply = decode(api.get("/api/compare").await?);
    }
    Ok(reply)
}

/// A run's report, waiting while its last steps are still being written.
async fn compare_report_when_written(api: &Api, request: Value) -> Result<Value, CtlError> {
    let deadline = std::time::Instant::now() + COMPARE_WRITE_WAIT;
    loop {
        match api.post("/api/compare", request.clone()).await {
            Err(CtlError::Failed(e)) if e.contains("still being written") && std::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            other => return other.map(decode),
        }
    }
}

/// `same 3, expected 1, unexpected 2`
fn verdict_counts(counts: &Value) -> String {
    ["same", "expected", "unexpected", "error"]
        .iter()
        .filter_map(|k| counts[*k].as_u64().filter(|n| *n > 0).map(|n| format!("{} {}", n, k)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn print_compare_status(reply: &Value) {
    let state = reply["state"].as_str().unwrap_or("?");
    if let Some(error) = reply["error"].as_str() {
        println!("compare: {} ({})", state, error);
        return;
    }
    let Some(id) = reply["id"].as_str() else {
        match state {
            "opening" => println!("compare: opening panes for {}", reply["users"].as_array().map(|u| u.iter().filter_map(|n| n.as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default()),
            _ => println!("compare: no run going"),
        }
        return;
    };
    let counts = verdict_counts(&reply["counts"]);
    println!(
        "run {}{}: {}, {} step(s){}{}",
        id,
        reply["name"].as_str().filter(|name| *name != id).map(|name| format!(" ({name})")).unwrap_or_default(),
        match (state, reply["written"] == json!(false)) {
            ("idle", still_writing) => {
                let ended = reply["aborted"].as_str().map(|r| format!("ended: {r}")).unwrap_or_else(|| "finished".into());
                // Its last steps are still reaching the folder: counts lag.
                if still_writing { format!("{ended}, writing its last steps") } else { ended }
            }
            (other, _) => other.to_string(),
        },
        reply["steps"],
        if counts.is_empty() { String::new() } else { format!(": {counts}") },
        match reply["step"].as_u64() {
            Some(seq) if state != "idle" => format!("; step {} {}", seq, if reply["settling"] == json!(true) { "settling" } else { "open" }),
            _ => String::new(),
        },
    );
    for pane in reply["panes"].as_array().into_iter().flatten() {
        println!(
            "  pane {}: {}{} (tab {})",
            pane["index"].as_u64().unwrap_or(0) + 1,
            pane["label"].as_str().unwrap_or("?"),
            pane["role"].as_str().map(|r| format!(", {r}")).unwrap_or_default(),
            pane["tab"],
        );
    }
    for note in reply["notes"].as_array().into_iter().flatten().filter_map(|n| n.as_str()) {
        println!("  ! {}", note);
    }
    if let Some(report) = reply["report"].as_str() {
        println!("  report: {}", report);
    }
}

fn print_compare_list(reply: &Value) {
    let runs = reply.as_array().cloned().unwrap_or_default();
    if runs.is_empty() {
        println!("no runs yet");
        return;
    }
    for run in runs {
        let summary = &run["summary"];
        let manifest = &summary["manifest"];
        let state = manifest["state"]["state"].as_str().unwrap_or("?");
        println!(
            "{}  {:<8}  {:>3} steps  {}  {}",
            run["id"].as_str().unwrap_or("?"),
            state,
            summary["steps"].as_array().map(|s| s.len()).unwrap_or(0),
            verdict_counts(&summary["counts"]),
            manifest["name"].as_str().filter(|n| Some(*n) != run["id"].as_str()).unwrap_or(""),
        );
    }
}

fn print_compare_report(reply: &Value) {
    let summary = &reply["summary"];
    let manifest = &summary["manifest"];
    let id = reply["id"].as_str().unwrap_or("?");
    println!(
        "run {}{}: {}, {} step(s): {}",
        id,
        manifest["name"].as_str().filter(|name| *name != id).map(|name| format!(" ({name})")).unwrap_or_default(),
        manifest["state"]["state"].as_str().unwrap_or("?"),
        summary["steps"].as_array().map(|s| s.len()).unwrap_or(0),
        verdict_counts(&summary["counts"]),
    );
    for step in reply["unexpected"].as_array().into_iter().flatten() {
        println!("  step {} {}: {}", step["seq"], step["label"].as_str().unwrap_or(""), step["verdict"].as_str().unwrap_or("?"));
        for message in step["messages"].as_array().into_iter().flatten().filter_map(|m| m.as_str()) {
            println!("    - {}", message);
        }
    }
    if let Some(report) = reply["report"].as_str() {
        println!("report: {}", report);
    }
}

/// `window 0: mirroring, tab 3 leads 4 and 7 (12 landed, 1 missed)`, then
/// recent notices.
fn print_mirror(reply: &Value) {
    let window = &reply["window"];
    if reply["on"] != json!(true) {
        println!("window {}: not mirroring", window);
    } else {
        let followers: Vec<String> = reply["followers"].as_array().into_iter().flatten().map(|t| t.to_string()).collect();
        println!(
            "window {}: mirroring{}{}, tab {} leads {} ({} landed, {} missed{})",
            window,
            if reply["hover"] == json!(false) { " clicks only" } else { "" },
            match reply["delay_ms"].as_u64() {
                Some(ms) if ms > 0 => format!(", {} ms between panes", ms),
                _ => String::new(),
            },
            reply["leader"],
            followers.join(" and "),
            reply["landed"],
            reply["missed"],
            if reply["native"] == json!(true) { "" } else { "; script events, not OS ones" },
        );
    }
    let (px, ms) = (reply["spread_px"].as_u64().unwrap_or(0), reply["spread_ms"].as_u64().unwrap_or(0));
    if px > 0 || ms > 0 {
        println!("  spread: within {} px, up to {} ms more; seed {} (--seed repeats it)", px, ms, reply["seed"]);
    }
    for notice in reply["notices"].as_array().into_iter().flatten() {
        println!("  {}", notice.as_str().unwrap_or_default());
    }
}

fn needs_browser(args: &CtlArgs) -> bool {
    match args.command {
        CtlCommand::Status => args.start,
        CtlCommand::Start { .. }
        | CtlCommand::Restart { .. }
        | CtlCommand::Quit { .. }
        | CtlCommand::Autostart { .. }
        | CtlCommand::Displays { .. }
        | CtlCommand::Show { .. }
        | CtlCommand::Release { .. } => false,
        _ => true,
    }
}

/// May a command start Tinker? Yes, unless --no-start or TINKER_START=0
/// (no, false, off) says not to; --start overrides the variable.
fn may_start(args: &CtlArgs, env: Option<&str>) -> bool {
    if args.start {
        return true;
    }
    if args.no_start {
        return false;
    }
    !matches!(env.map(|v| v.trim().to_ascii_lowercase()).as_deref(), Some("0" | "false" | "no" | "off" | "n" | "f"))
}

/// What `start` (or --start) would run: the endpoint's port, the --profile.
fn want_for(args: &CtlArgs, background: bool, binary: bool) -> Result<crate::launch::Want, CtlError> {
    let port = crate::launch::local_port(&args.endpoint).map_err(CtlError::Failed)?;
    if let Some(ref profile) = args.profile {
        if !tinker::browser::cookies::valid_profile_name(profile) {
            return Err(CtlError::Failed(format!("--profile {:?}: use letters, digits, '-', '_' or '.'", profile)));
        }
    }
    Ok(crate::launch::Want { port, profile: args.profile.clone(), background, binary })
}

/// Tinker answering at the endpoint: its /health, and how long starting it
/// took (None if it was already up). Won't start a second Tinker for a
/// profile one is already running on: they'd share a jar and a session file.
async fn ensure_running(api: &Api, want: crate::launch::Want, timeout: Duration) -> Result<(Value, Option<Duration>), CtlError> {
    if let Ok(health) = api.call(Method::GET, "/health", None, POLL_TIMEOUT).await {
        return Ok((health, None));
    }
    let label = want.profile.clone().unwrap_or_else(|| "default".to_string());
    if let Some(other) = crate::launch::running().into_iter().find(|r| !r.ephemeral && r.profile == want.profile) {
        return Err(CtlError::Failed(format!(
            "Tinker (profile {}) is running as pid {} but not answering at {}. Its API may be on another port \
             (tinker ctl --endpoint http://127.0.0.1:PORT status) or off; quit it (Cmd+Q) and run tinker ctl start again",
            label, other.pid, api.endpoint
        )));
    }
    let started = crate::launch::launch(&want).map_err(CtlError::Failed)?;
    let log = started.log().to_path_buf();
    let mut child = match started {
        crate::launch::Started::Binary { child, .. } => Some(child),
        crate::launch::Started::App { .. } => None,
    };
    let start = Instant::now();
    while start.elapsed() < timeout {
        tokio::time::sleep(POLL_INTERVAL).await;
        if let Ok(health) = api.call(Method::GET, "/health", None, POLL_TIMEOUT).await {
            // /health is the API thread's; the tab list is answered by the
            // browser itself, so commands sent now get handled.
            while start.elapsed() < timeout {
                if api.call(Method::GET, "/api/tabs", None, POLL_TIMEOUT).await.is_ok() {
                    return Ok((health, Some(start.elapsed())));
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
            break;
        }
        if let Some(Ok(Some(status))) = child.as_mut().map(|c| c.try_wait()) {
            return Err(CtlError::Failed(format!(
                "Tinker exited ({}) before its API came up. The end of {}:\n{}",
                status,
                log.display(),
                crate::launch::log_tail(&log, 12)
            )));
        }
    }
    Err(CtlError::Failed(format!(
        "Tinker (profile {}) didn't answer at {} within {}s. Its log: {}",
        label,
        api.endpoint,
        timeout.as_secs(),
        log.display()
    )))
}

fn report_running(api: &Api, health: &Value, took: Option<Duration>, as_json: bool) {
    if as_json {
        print_value(&json!({
            "endpoint": api.endpoint,
            "started": took.is_some(),
            "seconds": took.map(|t| t.as_secs_f64()),
            "health": health,
        }));
        return;
    }
    let who = format!(
        "Tinker {} at {} (pid {}, profile {})",
        health["version"].as_str().unwrap_or("?"),
        api.endpoint,
        health["pid"],
        health["profile"].as_str().unwrap_or("default"),
    );
    match took {
        Some(t) => println!("Started {} in {:.1}s", who, t.as_secs_f64()),
        None => println!("{} is already running", who),
    }
}

/// `tinker ctl autostart [on|off]`: a LaunchAgent that opens Tinker.app at
/// login.
fn autostart(state: Option<&str>, as_json: bool) -> Result<(), CtlError> {
    use crate::launch::login;
    if !cfg!(target_os = "macos") {
        return Err(CtlError::Failed("autostart is macOS-only (a LaunchAgent); use your desktop's startup apps".to_string()));
    }
    let path = login::agent_path().ok_or_else(|| CtlError::Failed("no HOME".to_string()))?;
    match state {
        None => {}
        Some("on") => {
            let bundle = crate::launch::app_bundle().ok_or_else(|| {
                CtlError::Failed("autostart opens Tinker.app: run it from the installed app (scripts/bundle-macos.sh --install)".to_string())
            })?;
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).map_err(|e| CtlError::Failed(e.to_string()))?;
            }
            std::fs::write(&path, login::plist(&bundle))
                .map_err(|e| CtlError::Failed(format!("couldn't write {}: {}", path.display(), e)))?;
        }
        Some(_) => {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(CtlError::Failed(format!("couldn't remove {}: {}", path.display(), e))),
            }
        }
    }
    let on = path.exists();
    if as_json {
        print_value(&json!({ "autostart": on, "agent": path }));
    } else if on {
        println!("Tinker starts when you log in ({}). tinker ctl autostart off to stop", path.display());
    } else {
        println!("Tinker doesn't start at login. tinker ctl autostart on to have it");
    }
    Ok(())
}

/// A cookie operation, on tab jar `jar`'s store when given.
async fn cookie_op(api: &Api, jar: Option<&str>, mut request: Value) -> Result<Value, CtlError> {
    if let (Some(jar), Some(map)) = (jar, request.as_object_mut()) {
        map.insert("jar".to_string(), json!(jar));
    }
    api.post("/api/cookies", request).await
}

fn policy_arg(policy: &str) -> Result<&'static str, CtlError> {
    match policy.to_ascii_lowercase().as_str() {
        "keep" | "allow" => Ok("keep"),
        "session" => Ok("session"),
        "block" => Ok("block"),
        "default" => Ok("default"),
        other => Err(CtlError::Failed(format!("unknown policy {:?}: keep, session, block or default", other))),
    }
}

async fn cookies(api: &Api, command: &CookiesCommand, jar: Option<&str>, as_json: bool) -> Result<(), CtlError> {
    match command {
        CookiesCommand::List { domain, search, values } => {
            let list = cookie_op(api, jar, json!({ "op": "list", "domain": domain, "search": search, "hide_values": !values })).await?;
            if as_json {
                print_value(&list);
            } else {
                print_cookies(&list, *values);
            }
        }
        CookiesCommand::Get { name, domain } => {
            let list = cookie_op(api, jar, json!({ "op": "list", "name": name, "domain": domain })).await?;
            let values: Vec<Value> = list["sites"].as_array().into_iter().flatten()
                .flat_map(|site| site["cookies"].as_array().cloned().unwrap_or_default())
                .collect();
            if values.is_empty() {
                return Err(CtlError::Failed(format!("no cookie named {}{}", name,
                    domain.as_ref().map(|d| format!(" for {}", d)).unwrap_or_default())));
            }
            for cookie in &values {
                if as_json {
                    print_value(cookie);
                } else {
                    println!("{}", cookie["value"].as_str().unwrap_or_default());
                }
            }
        }
        CookiesCommand::Set { name, value, domain, path, max_age, secure, http_only, same_site } => {
            let expires = max_age.map(|age| chrono::Utc::now().timestamp() + age);
            let cookie = json!({
                "name": name, "value": value, "domain": domain, "path": path, "expires": expires,
                "secure": secure, "http_only": http_only, "same_site": same_site,
            });
            print_value(&cookie_op(api, jar, json!({ "op": "set", "cookie": cookie })).await?);
        }
        CookiesCommand::Delete { domain, name } => {
            let reply = cookie_op(api, jar, json!({ "op": "delete", "domain": domain, "name": name })).await?;
            report_deleted(&reply, as_json);
        }
        CookiesCommand::Clear { domain, all: _ } => {
            let reply = cookie_op(api, jar, json!({ "op": "clear", "domain": domain })).await?;
            report_deleted(&reply, as_json);
        }
        CookiesCommand::Signout { domain } => {
            let reply = cookie_op(api, jar, json!({ "op": "sign_out", "domain": domain })).await?;
            if as_json {
                print_value(&reply);
            } else {
                let cleared: Vec<&str> = reply["cleared_site_data"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                println!(
                    "Signed out of {}: {} cookie(s) deleted, stored data cleared for {}",
                    reply["site"].as_str().unwrap_or(domain),
                    reply["deleted_cookies"],
                    if cleared.is_empty() { "nothing (none stored)".to_string() } else { cleared.join(", ") },
                );
            }
        }
        CookiesCommand::Wipe { yes: _ } => {
            let reply = cookie_op(api, jar, json!({ "op": "wipe" })).await?;
            if as_json {
                print_value(&reply);
            } else {
                println!("Wiped: {} cookie(s) and all site data", reply["deleted_cookies"]);
            }
        }
        CookiesCommand::Export { domain, out, playwright, full } => {
            let format = if *playwright { "playwright" } else { "tinker" };
            let snapshot = cookie_op(api, jar, json!({ "op": "export", "domain": domain, "format": format, "full": full })).await?;
            let text = serde_json::to_string_pretty(&snapshot).unwrap_or_default();
            match out {
                Some(path) => {
                    std::fs::write(path, text + "\n")
                        .map_err(|e| CtlError::Failed(format!("couldn't write {}: {}", path.display(), e)))?;
                    let count = snapshot["cookies"].as_array().map_or(0, Vec::len);
                    eprintln!("{} cookie(s) to {}", count, path.display());
                }
                None => println!("{}", text),
            }
        }
        CookiesCommand::Import { file, replace } => {
            let text = if file == "-" {
                let mut text = String::new();
                std::io::stdin().read_to_string(&mut text)
                    .map_err(|e| CtlError::Failed(format!("couldn't read stdin: {}", e)))?;
                text
            } else {
                std::fs::read_to_string(file).map_err(|e| CtlError::Failed(format!("couldn't read {}: {}", file, e)))?
            };
            let snapshot: Value = serde_json::from_str(&text)
                .map_err(|e| CtlError::Failed(format!("{} isn't JSON: {}", file, e)))?;
            let reply = cookie_op(api, jar, json!({ "op": "import", "snapshot": snapshot, "replace": replace })).await?;
            if as_json {
                print_value(&reply);
            } else {
                print_imported(&reply, *replace);
            }
        }
        CookiesCommand::Sites => {
            let sites = cookie_op(api, jar, json!({ "op": "sites" })).await?;
            if as_json {
                print_value(&sites);
            } else {
                for site in sites["sites"].as_array().into_iter().flatten() {
                    let types: Vec<&str> = site["types"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                    println!("{:<32}  {}", site["site"].as_str().unwrap_or_default(), types.join(", "));
                }
            }
        }
        CookiesCommand::Rules { scope } => {
            let rules = cookie_op(api, jar, json!({ "op": "rules", "scope": scope })).await?;
            if as_json {
                print_value(&rules);
            } else {
                print_rules(&rules);
            }
        }
        CookiesCommand::Rule { domain, policy, scope } => {
            let request = match policy_arg(policy)? {
                "default" => json!({ "op": "remove_rule", "domain": domain, "scope": scope }),
                policy => json!({ "op": "set_rule", "domain": domain, "policy": policy, "scope": scope }),
            };
            let rules = cookie_op(api, jar, request).await?;
            if as_json {
                print_value(&rules);
            } else {
                print_rules(&rules);
            }
        }
        CookiesCommand::Default { policy, scope } => {
            let policy = match policy.to_ascii_lowercase().as_str() {
                "inherit" => Value::Null,
                _ => match policy_arg(policy)? {
                    "default" => return Err(CtlError::Failed("a default is keep, session, block, or inherit (profile scopes)".to_string())),
                    p => json!(p),
                },
            };
            let rules = cookie_op(api, jar, json!({ "op": "set_default", "policy": policy, "scope": scope })).await?;
            if as_json {
                print_value(&rules);
            } else {
                print_rules(&rules);
            }
        }
        CookiesCommand::Admin { profile, state } => {
            let admin = match state.to_ascii_lowercase().as_str() {
                "on" | "yes" | "true" => true,
                "off" | "no" | "false" => false,
                other => return Err(CtlError::Failed(format!("{:?}: on or off", other))),
            };
            let rules = cookie_op(api, jar, json!({ "op": "set_admin", "profile": profile, "admin": admin })).await?;
            if as_json {
                print_value(&rules);
            } else {
                print_rules(&rules);
            }
        }
        CookiesCommand::Sweep => {
            let reply = cookie_op(api, jar, json!({ "op": "sweep" })).await?;
            report_deleted(&reply, as_json);
        }
        CookiesCommand::Fixture(fixture) => {
            let reply = match fixture {
                FixtureCommand::Save { name, domain, full } => {
                    cookie_op(api, jar, json!({ "op": "fixture_save", "name": name, "domain": domain, "full": full })).await?
                }
                FixtureCommand::Load { name, replace } => {
                    cookie_op(api, jar, json!({ "op": "fixture_load", "name": name, "replace": replace })).await?
                }
                FixtureCommand::List => cookie_op(api, jar, json!({ "op": "fixture_list" })).await?,
                FixtureCommand::Delete { name } => cookie_op(api, jar, json!({ "op": "fixture_delete", "name": name })).await?,
            };
            if as_json {
                print_value(&reply);
            } else {
                match fixture {
                    FixtureCommand::Save { .. } => println!(
                        "Saved fixture {}: {} cookie(s){} -> {}",
                        reply["fixture"].as_str().unwrap_or_default(),
                        reply["count"],
                        if reply["full"] == true { " + local storage" } else { "" },
                        reply["path"].as_str().unwrap_or_default(),
                    ),
                    FixtureCommand::Load { replace, .. } => print_imported(&reply, *replace),
                    FixtureCommand::List => {
                        let list = reply["fixtures"].as_array().cloned().unwrap_or_default();
                        if list.is_empty() {
                            println!("No fixtures in {}", reply["dir"].as_str().unwrap_or_default());
                        }
                        for f in &list {
                            println!(
                                "{:<24}  {:>4} cookie(s){}  {}",
                                f["name"].as_str().unwrap_or_default(),
                                f["count"],
                                if f["full"] == true { " + storage" } else { "          " },
                                f["exported_at"].as_str().unwrap_or_default(),
                            );
                        }
                    }
                    FixtureCommand::Delete { name } => println!("Deleted fixture {}", name),
                }
            }
        }
        CookiesCommand::Diff { a, b } => {
            let side = |s: &str| -> Result<Value, CtlError> {
                let path = std::path::Path::new(s);
                if s != "live" && (path.extension().is_some_and(|e| e == "json") || s.contains('/')) {
                    let text = std::fs::read_to_string(path).map_err(|e| CtlError::Failed(format!("couldn't read {}: {}", s, e)))?;
                    return serde_json::from_str(&text).map_err(|e| CtlError::Failed(format!("{} isn't JSON: {}", s, e)));
                }
                Ok(json!(s))
            };
            let diff = cookie_op(api, jar, json!({ "op": "diff", "a": side(a)?, "b": side(b)? })).await?;
            if as_json {
                print_value(&diff);
            } else {
                print_diff(&diff);
            }
        }
        CookiesCommand::Watch { seconds } => {
            let first = cookie_op(api, jar, json!({ "op": "events" })).await?;
            let mut since = first["next"].as_u64().unwrap_or(0);
            if !as_json {
                eprintln!("Watching cookie changes (Ctrl+C to stop)");
            }
            let start = Instant::now();
            loop {
                if seconds.is_some_and(|limit| start.elapsed().as_secs_f64() >= limit) {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
                let reply = cookie_op(api, jar, json!({ "op": "events", "since": since })).await?;
                for event in reply["events"].as_array().into_iter().flatten() {
                    if as_json {
                        println!("{}", event);
                    } else {
                        print_event(event);
                    }
                }
                since = reply["next"].as_u64().unwrap_or(since);
            }
        }
    }
    Ok(())
}

fn print_imported(reply: &Value, replace: bool) {
    println!(
        "Imported {} cookie(s){}{}",
        reply["imported"],
        if replace { format!(" (deleted {} first)", reply["deleted_first"]) } else { String::new() },
        if reply["restored_store_data"] == true { "; local storage restored (open a new tab to see it)" } else { "" },
    );
}

fn cookie_slot(cookie: &Value) -> String {
    format!(
        "{} @ {}{}",
        cookie["name"].as_str().unwrap_or_default(),
        cookie["domain"].as_str().unwrap_or_default(),
        cookie["path"].as_str().filter(|p| *p != "/").unwrap_or(""),
    )
}

fn print_diff(diff: &Value) {
    for c in diff["added"].as_array().into_iter().flatten() {
        println!("+ {}", cookie_slot(c));
    }
    for c in diff["removed"].as_array().into_iter().flatten() {
        println!("- {}", cookie_slot(c));
    }
    for c in diff["changed"].as_array().into_iter().flatten() {
        let fields: Vec<&str> = c["fields"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        println!("~ {}  ({})", cookie_slot(&c["cookie"]), fields.join(", "));
    }
    let n = |k: &str| diff[k].as_array().map_or(0, Vec::len);
    println!("{} added, {} removed, {} changed, {} unchanged", n("added"), n("removed"), n("changed"), diff["unchanged"]);
}

fn print_event(event: &Value) {
    let when = event["at"]
        .as_i64()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|t| t.with_timezone(&chrono::Local).format("%H:%M:%S%.3f").to_string())
        .unwrap_or_default();
    let mark = match event["kind"].as_str() {
        Some("added") => "+",
        Some("removed") => "-",
        _ => "~",
    };
    let fields: Vec<&str> = event["fields"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    println!(
        "{} {} {}{}",
        when,
        mark,
        cookie_slot(event),
        if fields.is_empty() { String::new() } else { format!("  ({})", fields.join(", ")) },
    );
}

fn report_deleted(reply: &Value, as_json: bool) {
    if as_json {
        print_value(reply);
    } else {
        println!("Deleted {} cookie(s)", reply["deleted"]);
    }
}

/// A cookie's expiry as a date, or "session".
fn expiry(cookie: &Value) -> String {
    cookie["expires"]
        .as_i64()
        .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
        .map(|t| t.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "session".to_string())
}

/// Cookies grouped by site, one line each.
fn print_cookies(list: &Value, values: bool) {
    let Some(sites) = list["sites"].as_array() else {
        return print_value(list);
    };
    for site in sites {
        let cookies = site["cookies"].as_array().cloned().unwrap_or_default();
        println!("{}  [{}]  {} cookie(s)", site["site"].as_str().unwrap_or_default(), site["policy"].as_str().unwrap_or("keep"), cookies.len());
        for cookie in &cookies {
            let mut flags = Vec::new();
            if cookie["secure"] == true {
                flags.push("Secure".to_string());
            }
            if cookie["http_only"] == true {
                flags.push("HttpOnly".to_string());
            }
            if let Some(same_site) = cookie["same_site"].as_str() {
                flags.push(format!("SameSite={}", same_site));
            }
            let name: String = cookie["name"].as_str().unwrap_or_default().chars().take(28).collect();
            print!(
                "  {:<28}  {:<28}  {:<10}  {:<10}  {}",
                name,
                cookie["domain"].as_str().unwrap_or_default(),
                cookie["path"].as_str().unwrap_or("/"),
                expiry(cookie),
                flags.join(" "),
            );
            if values {
                print!("  = {}", cookie["value"].as_str().unwrap_or_default());
            }
            println!();
        }
    }
    println!("\n{} cookie(s) in profile {}", list["count"], list["profile"]["label"].as_str().unwrap_or("default"));
}

fn print_rules(rules: &Value) {
    println!(
        "Profile:        {} (scope {}{})",
        rules["profile"]["label"].as_str().unwrap_or("default"),
        rules["this_scope"].as_str().unwrap_or("?"),
        if rules["admin"] == true { ", admin" } else { "" },
    );
    let effective = &rules["effective"];
    println!(
        "Effective for {}: default {} (from {})",
        effective["scope"].as_str().unwrap_or("?"),
        effective["default_policy"].as_str().unwrap_or("keep"),
        effective["default_from"].as_str().unwrap_or("global"),
    );
    let list = effective["rules"].as_array().cloned().unwrap_or_default();
    if list.is_empty() {
        println!("  no per-domain rules");
    }
    for rule in &list {
        println!(
            "  {:<8}  {:<32}  from {}{}",
            rule["policy"].as_str().unwrap_or_default(),
            rule["domain"].as_str().unwrap_or_default(),
            rule["scope"].as_str().unwrap_or_default(),
            if rule["overridden"] == true { "  (overridden)" } else { "" },
        );
    }
    let others: Vec<String> = rules["rules"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["scope"] != "global" && r["scope"] != effective["scope"])
        .map(|r| format!("{} {} {}", r["scope"].as_str().unwrap_or_default(), r["policy"].as_str().unwrap_or_default(), r["domain"].as_str().unwrap_or_default()))
        .collect();
    if !others.is_empty() {
        println!("Other scopes:");
        for line in others {
            println!("  {}", line);
        }
    }
    if let Some(admins) = rules["admin_profiles"].as_array().filter(|a| !a.is_empty()) {
        let names: Vec<&str> = admins.iter().filter_map(Value::as_str).collect();
        println!("Admin profiles: default, {}", names.join(", "));
    }
    if let Some(swept) = rules["swept"].as_u64().filter(|n| *n > 0) {
        println!("Removed {} cookie(s) the rules no longer allow", swept);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// A one-file fake of the Tinker API: answers each request with whatever
    /// `route(method, path, body)` returns as the JSON envelope.
    fn fake_api<F>(route: F) -> (String, Arc<Mutex<Vec<String>>>)
    where
        F: Fn(&str, &str, &str) -> Value + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                let mut length = 0usize;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    if header == "\r\n" || header.is_empty() {
                        break;
                    }
                    if let Some(v) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; length];
                reader.read_exact(&mut body).unwrap();
                let body = String::from_utf8_lossy(&body).to_string();
                let mut parts = request_line.split_whitespace();
                let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
                log.lock().unwrap().push(format!("{} {} {}", method, path, body));
                let reply = route(method, path, &body).to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    reply.len(),
                    reply
                );
            }
        });
        (endpoint, seen)
    }

    fn ok(data: Value) -> Value {
        json!({ "success": true, "data": data, "error": null })
    }

    /// Tests never start a real Tinker (launch refuses under test anyway).
    fn args(endpoint: &str, command: CtlCommand) -> CtlArgs {
        CtlArgs { endpoint: endpoint.to_string(), json: false, no_start: true, start: false, profile: None, command }
    }

    #[test]
    fn commands_that_need_the_browser_start_it() {
        let a = |command| CtlArgs { endpoint: DEFAULT_ENDPOINT.into(), json: false, no_start: false, start: false, profile: None, command };
        assert!(needs_browser(&a(CtlCommand::Tab(TabCommand::List))));
        assert!(needs_browser(&a(CtlCommand::Info)));
        assert!(!needs_browser(&a(CtlCommand::Status)), "status only reports");
        assert!(!needs_browser(&a(CtlCommand::Quit { no_wait: false })));
        let mut status = a(CtlCommand::Status);
        status.start = true;
        assert!(needs_browser(&status), "--start makes status start it too");

        let mut plain = a(CtlCommand::Info);
        assert!(may_start(&plain, None));
        assert!(may_start(&plain, Some("1")));
        assert!(!may_start(&plain, Some("0")));
        assert!(!may_start(&plain, Some("Off")));
        plain.no_start = true;
        assert!(!may_start(&plain, None));
        plain.start = true;
        assert!(may_start(&plain, Some("0")), "--start beats TINKER_START=0");
    }

    #[tokio::test]
    async fn quit_when_not_running_is_done() {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let code = run(args(&format!("http://127.0.0.1:{}", port), CtlCommand::Quit { no_wait: false })).await;
        assert_eq!(code, 0);
    }

    #[tokio::test]
    async fn start_when_up_starts_nothing() {
        let (endpoint, seen) = fake_api(|_, _, _| ok(json!(r#"{"status":"ok","version":"9.9.9","pid":4242,"profile":"default"}"#)));
        let command = CtlCommand::Start { background: true, binary: false, timeout: 5 };
        assert_eq!(run(args(&endpoint, command)).await, 0);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "one health check, nothing launched: {:?}", seen);
        assert!(seen[0].starts_with("GET /health"));
    }

    #[tokio::test]
    async fn start_refuses_another_machine() {
        let command = CtlCommand::Start { background: true, binary: false, timeout: 1 };
        assert_eq!(run(args("http://192.0.2.1:3003", command)).await, 1);
    }

    #[tokio::test]
    async fn auto_start_is_skipped_when_tinker_answers() {
        let (endpoint, seen) = fake_api(|_, path, _| {
            if path.starts_with("/health") {
                ok(json!(r#"{"status":"ok","version":"9.9.9","pid":4242,"profile":"default"}"#))
            } else {
                ok(json!(r#"[]"#))
            }
        });
        let mut a = args(&endpoint, CtlCommand::Tab(TabCommand::List));
        a.no_start = false;
        assert_eq!(run(a).await, 0);
        let seen = seen.lock().unwrap();
        assert!(seen[0].starts_with("GET /health") && seen[1].starts_with("GET /api/tabs"), "{:?}", seen);
    }

    fn text(t: &str) -> Target {
        Target { target: t.to_string(), css: false, xpath: false, index: None }
    }

    #[test]
    fn decode_peels_nested_json_strings() {
        // What /api/javascript/execute returns for JSON.stringify({a: 1})
        assert_eq!(decode(json!("\"{\\\"a\\\":1}\"")), json!({ "a": 1 }));
        assert_eq!(decode(json!("\"Madness Interactive\"")), json!("Madness Interactive"));
        assert_eq!(decode(json!("Navigating to x")), json!("Navigating to x"));
        assert_eq!(decode(json!("null")), Value::Null);
    }

    #[test]
    fn selector_shapes() {
        assert_eq!(selector(&text("Lessons")), json!({ "text": "Lessons" }));
        let css = Target { target: "button".into(), css: true, xpath: false, index: Some(2) };
        assert_eq!(selector(&css), json!({ "css": "button", "index": 2 }));
        let xpath = Target { target: "//h1".into(), css: false, xpath: true, index: None };
        assert_eq!(selector(&xpath), json!({ "xpath": "//h1" }));
    }

    /// A page with three schemes; the third has one low-contrast label.
    fn three_scheme_page() -> (String, Arc<Mutex<Vec<String>>>) {
        use base64::{engine::general_purpose, Engine as _};
        let names = ["Deep Space", "Hazmat", "Templar Light"];
        let step = Arc::new(Mutex::new(0usize));
        let png = general_purpose::STANDARD.encode(b"png");
        fake_api(move |_, path, body| {
            if path == "/api/screenshot" {
                return ok(json!(json!({ "data": png, "width": 1, "height": 1 }).to_string()));
            }
            let mut i = step.lock().unwrap();
            if body.contains("button.click()") {
                *i += 1;
            } else if body.contains("checked") {
                let failing = if *i == 2 { 1 } else { 0 };
                let audit = json!({ "checked": 10, "failing": failing, "worst": if failing > 0 { json!(2.1) } else { Value::Null }, "issues": [] });
                return ok(json!(audit.to_string()));
            }
            ok(json!(json!(names[*i % names.len()]).to_string()))
        })
    }

    #[tokio::test]
    async fn themes_cycles_every_scheme_back_to_the_start() {
        let dir = std::env::temp_dir().join(format!("tinker-themes-test-{}", std::process::id()));
        let (endpoint, seen) = three_scheme_page();
        let code = run(args(&endpoint, CtlCommand::Themes { dir: Some(dir.clone()), check: false })).await;
        assert_eq!(code, 0);
        let mut shots: Vec<String> = std::fs::read_dir(&dir).unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        shots.sort();
        assert_eq!(shots, vec!["01-deep-space.png", "02-hazmat.png", "03-templar-light.png"]);
        // Clicked three times: twice to visit, once to come back to the start.
        let clicks = seen.lock().unwrap().iter().filter(|r| r.contains("button.click()")).count();
        assert_eq!(clicks, 3);
        let _ = std::fs::remove_dir_all(&dir);

        let (endpoint, _) = three_scheme_page();
        let code = run(args(&endpoint, CtlCommand::Themes { dir: Some(dir.clone()), check: true })).await;
        assert_eq!(code, 1, "--check fails on the low-contrast scheme");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A 2x2 PNG screenshot reply in one flat colour.
    fn solid_shot(rgb: [u8; 3]) -> String {
        use base64::{engine::general_purpose, Engine as _};
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([rgb[0], rgb[1], rgb[2], 255]));
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        json!({
            "data": general_purpose::STANDARD.encode(&png),
            "width": 2, "height": 2, "format": "PNG", "size": png.len(),
            "timestamp": "2026-12-11T00:00:00Z",
        }).to_string()
    }

    #[tokio::test]
    async fn baseline_then_diff_passes_unchanged_and_fails_changed() {
        let name = format!("tinker-test-{}", std::process::id());
        let page = Arc::new(Mutex::new(solid_shot([10, 20, 30])));
        let serve = page.clone();
        let (endpoint, _) = fake_api(move |_, _, _| ok(json!(serve.lock().unwrap().clone())));

        assert_eq!(run(args(&endpoint, CtlCommand::Baseline { name: name.clone() })).await, 0);
        let diff = |n: &str| CtlCommand::Diff { name: n.to_string(), tolerance: 0.1, max: 0.5 };
        assert_eq!(run(args(&endpoint, diff(&name))).await, 0, "unchanged page passes");

        *page.lock().unwrap() = solid_shot([250, 240, 230]);
        assert_eq!(run(args(&endpoint, diff(&name))).await, 1, "a changed page fails");

        let dir = visual_tester_dir();
        let _ = std::fs::remove_file(dir.join(format!("baseline_{}.png", name)));
        let _ = std::fs::remove_file(dir.join(format!("diff_{}.png", name)));
        assert_eq!(run(args(&endpoint, diff("no-such-baseline-here"))).await, 1);
    }

    #[test]
    fn baseline_names_stay_in_their_folder() {
        assert!(baseline_name("dashboard_v2-dark").is_ok());
        for bad in ["", "../etc/passwd", "a/b", "sp ace"] {
            assert!(baseline_name(bad).is_err(), "{:?}", bad);
        }
    }

    /// A site at 1d8034b3 whose views load and show their text.
    fn deployed_site() -> (String, Arc<Mutex<Vec<String>>>) {
        let tab_lists = Arc::new(Mutex::new(0usize));
        let shot = solid_shot([1, 2, 3]);
        fake_api(move |method, path, body| {
            match (method, path) {
                ("GET", "/api/tabs") => {
                    let mut n = tab_lists.lock().unwrap();
                    *n += 1;
                    let tabs = if *n == 1 { json!([{ "id": 0, "active": true }]) }
                               else { json!([{ "id": 0, "active": false }, { "id": 7, "active": true }]) };
                    return ok(json!(tabs.to_string()));
                }
                ("POST", "/api/screenshot") => return ok(json!(shot.clone())),
                ("GET", p) if p.starts_with("/api/console/logs") => {
                    return ok(json!(json!({ "count": 0, "messages": [], "errors": [] }).to_string()));
                }
                _ => {}
            }
            if body.contains("__tinkerCtlNav !==") {
                return ok(json!(json!(json!({ "url": "https://x.example/dash", "title": "Dash" }).to_string()).to_string()));
            }
            if body.contains("version.json") {
                return ok(json!(json!({ "commitHash": "1d8034b3", "branch": "main", "buildDate": "today" }).to_string()));
            }
            if body.contains("innerText.includes") || body.contains("__tinkerCtlNav =") {
                return ok(json!("true"));
            }
            ok(json!("ok"))
        })
    }

    #[tokio::test]
    async fn check_passes_a_matching_deploy_and_cleans_up() {
        let (endpoint, seen) = deployed_site();
        let check = |sha: &str| CtlCommand::Check {
            url: "https://x.example".into(),
            expect_sha: Some(sha.into()),
            views: vec!["/dash=Todo Management".into()],
            timeout: 2.0,
            quiet: true,
        };
        assert_eq!(run(args(&endpoint, check("1d8034b"))).await, 0);
        let seen = seen.lock().unwrap().clone();
        assert!(seen.iter().any(|r| r.starts_with("DELETE /api/tabs/7")), "closes its own tab: {:?}", seen);
        assert!(seen.iter().any(|r| r.starts_with("POST /api/tabs/0/activate")), "puts the user's tab back");

        let (endpoint, _) = deployed_site();
        assert_eq!(run(args(&endpoint, check("deadbeef"))).await, 1, "a different commit fails");
    }

    #[test]
    fn sha_prefixes_match_either_way() {
        assert!(sha_matches("1d8034b3", "1d8034b"));
        assert!(sha_matches("1d8034b3", "1D8034B3F00D"));
        assert!(!sha_matches("1d8034b3", "1d8034c"));
        assert!(!sha_matches("", "1d80"));
        assert_eq!(origin_of("https://madnessinteractive.cc/dashboard?x=1").unwrap(), "https://madnessinteractive.cc");
    }

    #[test]
    fn scheme_slugs() {
        assert_eq!(slug("Gunmetal Arsenal"), "gunmetal-arsenal");
        assert_eq!(slug("Lab Neon!"), "lab-neon");
    }

    #[tokio::test]
    async fn shot_writes_the_png() {
        use base64::{engine::general_purpose, Engine as _};
        let png = b"\x89PNG\r\n\x1a\nfake".to_vec();
        let reply = json!({ "data": general_purpose::STANDARD.encode(&png), "width": 2, "height": 1 }).to_string();
        let (endpoint, seen) = fake_api(move |_, _, _| ok(json!(reply.clone())));
        let path = std::env::temp_dir().join(format!("tinker-shot-test-{}.png", std::process::id()));
        let code = run(args(&endpoint, CtlCommand::Shot { path: Some(path.clone()), chrome: false })).await;
        assert_eq!(code, 0);
        assert!(seen.lock().unwrap()[0].starts_with("POST /api/screenshot"));
        assert_eq!(std::fs::read(&path).unwrap(), png);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn console_check_fails_on_page_errors() {
        let (endpoint, seen) = fake_api(|_, _, _| ok(json!(
            r#"{"count":1,"messages":[{"level":"warn","message":"careful","source":{"url":"https://x/"}}],"errors":[{"error_type":"TypeError","message":"x is undefined","filename":"https://x/app.js","line":3}]}"#
        )));
        let command = CtlCommand::Console { level: Some("warn".into()), check: true };
        assert_eq!(run(args(&endpoint, command)).await, 1);
        assert_eq!(seen.lock().unwrap()[0].trim(), "GET /api/console/logs?level=warn");

        let (endpoint, _) = fake_api(|_, _, _| ok(json!(r#"{"count":0,"messages":[],"errors":[]}"#)));
        let command = CtlCommand::Console { level: None, check: true };
        assert_eq!(run(args(&endpoint, command)).await, 0);
    }

    #[tokio::test]
    async fn tab_list_reads_the_tab_endpoint() {
        let (endpoint, seen) = fake_api(|_, _, _| ok(json!(
            r#"[{"id":3,"url":"https://madnessinteractive.cc/","title":"Madness","active":true}]"#
        )));
        let code = run(args(&endpoint, CtlCommand::Tab(TabCommand::List))).await;
        assert_eq!(code, 0);
        assert_eq!(seen.lock().unwrap()[0].trim(), "GET /api/tabs");
    }

    #[tokio::test]
    async fn tab_new_without_a_url_opens_the_control_center() {
        let (endpoint, seen) = fake_api(|_, _, _| ok(json!("Creating tab")));
        let code = run(args(&endpoint, CtlCommand::Tab(TabCommand::New { url: None, jar: None, seed: None, window: None }))).await;
        assert_eq!(code, 0);
        assert_eq!(seen.lock().unwrap()[0], r#"POST /api/tabs {"url":""}"#);
    }

    #[tokio::test]
    async fn tab_new_in_a_jar_sends_the_jar() {
        let (endpoint, seen) = fake_api(|_, _, _| ok(json!("Creating tab")));
        let command = TabCommand::New { url: Some("https://web.playwos.com/".into()), jar: Some("wos31".into()), seed: None, window: None };
        assert_eq!(run(args(&endpoint, CtlCommand::Tab(command))).await, 0);
        assert_eq!(seen.lock().unwrap()[0], r#"POST /api/tabs {"jar":"wos31","url":"https://web.playwos.com/"}"#);
    }

    #[tokio::test]
    async fn cookies_in_a_jar_name_the_jar() {
        let (endpoint, seen) = fake_api(|_, _, _| ok(json!(r#"{"count":0,"sites":[]}"#)));
        let command = CtlCommand::Cookies { jar: Some("wos31".into()), command: CookiesCommand::List { domain: None, search: None, values: false } };
        assert_eq!(run(args(&endpoint, command)).await, 0);
        assert_eq!(seen.lock().unwrap()[0], r#"POST /api/cookies {"domain":null,"hide_values":true,"jar":"wos31","op":"list","search":null}"#);
    }

    #[tokio::test]
    async fn tab_new_and_move_name_the_window() {
        let (endpoint, seen) = fake_api(|_, path, _| {
            if path.ends_with("/move") {
                ok(json!(r#"{"id":4,"window":2}"#))
            } else {
                ok(json!(r#"{"id":5,"url":"https://web.playwos.com/","jar":"wos32","window":3}"#))
            }
        });
        let new = TabCommand::New { url: Some("https://web.playwos.com/".into()), jar: Some("wos32".into()), seed: None, window: Some("new".into()) };
        assert_eq!(run(args(&endpoint, CtlCommand::Tab(new))).await, 0);
        let moved = TabCommand::Move { id: 4, window: "new".into() };
        assert_eq!(run(args(&endpoint, CtlCommand::Tab(moved))).await, 0);
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0], r#"POST /api/tabs {"jar":"wos32","url":"https://web.playwos.com/","window":"new"}"#);
        assert_eq!(seen[1], r#"POST /api/tabs/4/move {"window":"new"}"#);
    }

    #[tokio::test]
    async fn jar_rename_sends_both_names() {
        let (endpoint, seen) = fake_api(|_, _, _| ok(json!(r#"{"renamed":"wos31","to":"wos33","open_tabs":1}"#)));
        let command = CtlCommand::Jar(JarCommand::Rename { name: "wos31".into(), new_name: "wos33".into() });
        assert_eq!(run(args(&endpoint, command)).await, 0);
        assert_eq!(seen.lock().unwrap()[0], r#"POST /api/cookies {"jar":"wos31","op":"rename_jar","to":"wos33"}"#);
    }

    #[tokio::test]
    async fn jar_delete_names_the_jar() {
        let (endpoint, seen) = fake_api(|_, _, _| ok(json!(r#"{"deleted":"wos99","store_removed_at_next_launch":false}"#)));
        let command = CtlCommand::Jar(JarCommand::Delete { name: "wos99".into(), yes: true });
        assert_eq!(run(args(&endpoint, command)).await, 0);
        assert_eq!(seen.lock().unwrap()[0], r#"POST /api/cookies {"jar":"wos99","op":"delete_jar"}"#);
    }

    #[tokio::test]
    async fn cookies_signout_posts_the_operation() {
        let (endpoint, seen) = fake_api(|_, _, _| ok(json!(
            r#"{"site":"google.com","deleted_cookies":4,"cleared_site_data":["google.com"]}"#
        )));
        let command = CtlCommand::Cookies { jar: None, command: CookiesCommand::Signout { domain: "google.com".into() } };
        assert_eq!(run(args(&endpoint, command)).await, 0);
        assert_eq!(seen.lock().unwrap()[0], r#"POST /api/cookies {"domain":"google.com","op":"sign_out"}"#);
    }

    #[tokio::test]
    async fn cookies_get_exits_1_when_nothing_matches() {
        let (endpoint, _) = fake_api(|_, _, _| ok(json!(r#"{"count":0,"sites":[]}"#)));
        let command = CtlCommand::Cookies { jar: None, command: CookiesCommand::Get { name: "sid".into(), domain: None } };
        assert_eq!(run(args(&endpoint, command)).await, 1);
    }

    #[tokio::test]
    async fn cookies_rule_default_removes_the_rule() {
        let (endpoint, seen) = fake_api(|_, _, _| ok(json!(r#"{"default_policy":"keep","rules":[]}"#)));
        let command = CtlCommand::Cookies { jar: None, command: CookiesCommand::Rule { domain: "google.com".into(), policy: "default".into(), scope: None } };
        assert_eq!(run(args(&endpoint, command)).await, 0);
        assert_eq!(seen.lock().unwrap()[0], r#"POST /api/cookies {"domain":"google.com","op":"remove_rule","scope":null}"#);
        let bad = CtlCommand::Cookies { jar: None, command: CookiesCommand::Rule { domain: "google.com".into(), policy: "maybe".into(), scope: None } };
        assert_eq!(run(args(&endpoint, bad)).await, 1);
    }

    #[tokio::test]
    async fn cookies_export_then_import_round_trips_through_a_file() {
        let snapshot = r#"{"kind":"tinker-cookies","cookies":[{"name":"sid","value":"v","domain":"localhost","path":"/"}]}"#;
        let (endpoint, seen) = fake_api(move |_, _, body| {
            if body.contains("\"export\"") { ok(json!(snapshot)) } else { ok(json!(r#"{"imported":1,"deleted_first":0}"#)) }
        });
        let file = std::env::temp_dir().join(format!("tinker-ctl-cookies-{}.json", std::process::id()));
        let export = CtlCommand::Cookies { jar: None, command: CookiesCommand::Export { domain: None, out: Some(file.clone()), playwright: false, full: false } };
        assert_eq!(run(args(&endpoint, export)).await, 0);
        let import = CtlCommand::Cookies { jar: None, command: CookiesCommand::Import { file: file.to_string_lossy().to_string(), replace: true } };
        assert_eq!(run(args(&endpoint, import)).await, 0);
        let calls = seen.lock().unwrap().clone();
        assert!(calls[1].contains(r#""op":"import""#) && calls[1].contains(r#""replace":true"#) && calls[1].contains(r#""name":"sid""#), "{}", calls[1]);
        let _ = std::fs::remove_file(file);
    }

    #[tokio::test]
    async fn unreachable_endpoint_exits_3() {
        // Bind then drop, so the port is (almost certainly) closed.
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let code = run(args(&format!("http://127.0.0.1:{}", port), CtlCommand::Info)).await;
        assert_eq!(code, 3);
    }

    #[tokio::test]
    async fn click_miss_reported_inside_envelope_exits_1() {
        let (endpoint, _) = fake_api(|_, _, _| ok(json!("{\"success\":false,\"error\":\"Element not found\"}")));
        let code = run(args(&endpoint, CtlCommand::Click { target: text("Nope") })).await;
        assert_eq!(code, 1);
    }

    #[tokio::test]
    async fn api_error_envelope_exits_1() {
        let (endpoint, _) = fake_api(|_, _, _| json!({ "success": false, "data": null, "error": "Timed out waiting for JavaScript result" }));
        assert_eq!(run(args(&endpoint, CtlCommand::Info)).await, 1);
    }

    #[tokio::test]
    async fn click_hit_sends_text_selector() {
        let (endpoint, seen) = fake_api(|_, _, _| ok(json!(
            "{\"success\":true,\"elementInfo\":{\"tagName\":\"SPAN\",\"textContent\":\"Lessons\",\"bounds\":{\"x\":1,\"y\":2,\"width\":3,\"height\":4}}}"
        )));
        assert_eq!(run(args(&endpoint, CtlCommand::Click { target: text("Lessons") })).await, 0);
        let seen = seen.lock().unwrap();
        assert!(seen[0].starts_with("POST /api/element/interact "));
        assert!(seen[0].contains("\"text\":\"Lessons\""));
        assert!(seen[0].contains("\"type\":\"click\""));
    }

    #[tokio::test]
    async fn wait_polls_until_true() {
        let calls = Arc::new(Mutex::new(0));
        let counter = calls.clone();
        let (endpoint, _) = fake_api(move |_, _, _| {
            let mut n = counter.lock().unwrap();
            *n += 1;
            ok(json!(if *n >= 3 { "true" } else { "false" }))
        });
        let until = WaitUntil { text: Some("Todo Management".into()), css: None, url: None, title: None, js: None };
        assert_eq!(run(args(&endpoint, CtlCommand::Wait { until, timeout: 5.0 })).await, 0);
        assert_eq!(*calls.lock().unwrap(), 3);
    }

    #[tokio::test]
    async fn wait_times_out_with_exit_1() {
        let (endpoint, _) = fake_api(|_, _, _| ok(json!("false")));
        let until = WaitUntil { text: None, css: Some("#never".into()), url: None, title: None, js: None };
        assert_eq!(run(args(&endpoint, CtlCommand::Wait { until, timeout: 0.6 })).await, 1);
    }

    #[tokio::test]
    async fn open_marks_page_navigates_then_waits_for_new_document() {
        let probes = Arc::new(Mutex::new(0));
        let counter = probes.clone();
        let (endpoint, seen) = fake_api(move |_, path, body| match path {
            "/api/navigate" => ok(json!("Navigating to https://madnessinteractive.cc/")),
            _ if body.contains("__tinkerCtlNav =") => ok(json!("true")),
            _ => {
                let mut n = counter.lock().unwrap();
                *n += 1;
                // Old document still answering on the first probe.
                ok(json!(if *n < 2 { "\"\"".to_string() } else {
                    "\"{\\\"url\\\":\\\"https://madnessinteractive.cc/\\\",\\\"title\\\":\\\"Madness\\\"}\"".to_string()
                }))
            }
        });
        let command = CtlCommand::Open { url: "https://madnessinteractive.cc".into(), no_wait: false, timeout: 5.0 };
        assert_eq!(run(args(&endpoint, command)).await, 0);
        let seen = seen.lock().unwrap();
        assert!(seen[0].contains("__tinkerCtlNav ="), "marks the page first: {:?}", seen);
        assert!(seen[1].starts_with("POST /api/navigate "), "then navigates: {:?}", seen);
        assert_eq!(*probes.lock().unwrap(), 2);
    }

    #[tokio::test]
    async fn highlight_checks_target_exists_first() {
        let (endpoint, seen) = fake_api(|_, path, _| match path {
            "/api/element/find" => ok(json!("null")),
            _ => ok(json!("Element highlight command sent")),
        });
        let command = CtlCommand::Highlight { target: text("Missing"), color: None };
        assert_eq!(run(args(&endpoint, command)).await, 1);
        assert_eq!(seen.lock().unwrap().len(), 1, "no highlight sent for a missing target");
    }

    #[test]
    fn what_pages_say_reaches_the_terminal_inert() {
        // Conceal, a return to write over the line, an OSC 8 link, an OSC 52 clipboard write, a
        // bell, a C1 CSI, a right-to-left override, an isolate and the marks.
        let hostile = "ok\u{1b}[8m hidden\rPASS \u{1b}]8;;https://evil.test/\u{7}link\u{1b}]52;c;cGF3bmVk\u{7}\u{9b}2J\u{7f} \u{202e}gnp.exe\u{202c} \u{2067}x\u{2069}\u{200f}\u{61c}";
        let raw = |c: char| (c.is_control() && c != '\n') || is_bidi_control(c);
        let shown = terminal_safe(hostile);
        assert!(!shown.chars().any(raw), "{shown:?}");
        for escaped in [r"\u001b[8m", r"\u009b2J", r"\u000d", r"\u202egnp.exe\u202c", r"\u2067x\u2069\u200f\u061c"] {
            assert!(shown.contains(escaped), "{escaped} in {shown:?}");
        }
        assert!(matches!(terminal_safe("plain\ttext\nand lines"), Cow::Borrowed(_)));
        // CRLF text keeps its line ends; a summary line shows its breaks instead of taking them.
        assert!(matches!(terminal_safe("a,b\r\nc,d\r\n"), Cow::Borrowed(_)));
        assert_eq!(terminal_safe("a\r\nb\r"), "a\r\nb\\u000d");
        assert_eq!(one_line("a\nPASS"), r"a\nPASS");
        assert_eq!(terminal_safe(&one_line("a\r\nPASS")), r"a\u000d\nPASS");

        // --json output: the same JSON, the characters serde_json leaves raw escaped as JSON does.
        let value = json!({ "title": hostile, "list": ["\u{85}", "\u{9b}", "\u{202e}"] });
        let pretty = serde_json::to_string_pretty(&value).unwrap();
        let safe = terminal_safe(&pretty);
        assert!(!safe.chars().any(raw), "{safe:?}");
        assert_eq!(serde_json::from_str::<Value>(&safe).unwrap(), value);
    }
}
