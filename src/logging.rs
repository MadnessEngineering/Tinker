//! Tinker's logs: what reaches them, in what shape, and how much of it.
//!
//! They keep the compare runs' rule for customer data: tab and window ids, counts, sizes and
//! durations, never page text. Every sink goes through [`Redacting`], which takes the secrets
//! out of any URL a line carries and holds a run's log to a size cap.

use std::borrow::Cow;
use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};

use regex::{Captures, Regex};
use tracing::{Level, Metadata};
use tracing_subscriber::filter::{EnvFilter, LevelFilter};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::util::SubscriberInitExt;

/// The filter when RUST_LOG is unset or empty: Tinker's own info, and warnings from the rest
/// (wry, tao, rmcp, hyper).
pub const DEFAULT_FILTER: &str = "warn,tinker=info";

/// A run's log cap, in MB, when TINKER_LOG_MAX_MB is unset or not a whole number above 0.
pub const DEFAULT_MAX_MB: u64 = 50;

const MB: u64 = 1024 * 1024;

/// Start logging for this run. RUST_LOG, when set, is the whole filter; TINKER_LOG_MAX_MB caps
/// the log. Lines go to stderr in MCP mode, where stdout carries the protocol, else to stdout
/// (`tinker ctl start` points it at ~/.tinker/logs). Colours only on a terminal.
pub fn init(mcp: bool) {
    let rust_log = std::env::var("RUST_LOG").ok();
    let max_mb = std::env::var("TINKER_LOG_MAX_MB").ok();
    if mcp {
        let sink = Redacting::new(io::stderr, max_mb.as_deref());
        subscriber(rust_log.as_deref(), sink, io::stderr().is_terminal()).init();
    } else {
        let sink = Redacting::new(io::stdout, max_mb.as_deref());
        subscriber(rust_log.as_deref(), sink, io::stdout().is_terminal()).init();
    }
}

/// The subscriber [`init`] installs, writing to `sink`.
fn subscriber<M>(rust_log: Option<&str>, sink: Redacting<M>, ansi: bool) -> impl tracing::Subscriber + Send + Sync + 'static
where
    M: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    tracing_subscriber::fmt()
        .with_env_filter(filter(rust_log))
        .with_file(true)
        .with_line_number(true)
        .with_thread_ids(true)
        .with_target(true)
        .with_ansi(ansi)
        .with_writer(sink)
        .finish()
}

/// The filter for a RUST_LOG value. Set and not blank, it decides alone: directives that don't
/// parse are skipped (with a note on stderr), and if none parses, everything logs at WARN.
/// Otherwise [`DEFAULT_FILTER`].
pub fn filter(rust_log: Option<&str>) -> EnvFilter {
    let directives = rust_log.map(str::trim).filter(|d| !d.is_empty()).unwrap_or(DEFAULT_FILTER);
    EnvFilter::builder().with_default_directive(LevelFilter::WARN.into()).parse_lossy(directives)
}

/// A TINKER_LOG_MAX_MB value, in bytes.
fn cap_bytes(max_mb: Option<&str>) -> u64 {
    max_mb
        .and_then(|mb| mb.trim().parse::<u64>().ok())
        .filter(|mb| *mb > 0)
        .unwrap_or(DEFAULT_MAX_MB)
        .saturating_mul(MB)
}

/// A log sink, redacted and capped: each event's line goes through [`redact`] and counts
/// against the run's cap before it reaches the sink.
pub struct Redacting<M> {
    sink: M,
    budget: Arc<Budget>,
}

impl<M> Redacting<M> {
    /// `sink`, capped at `max_mb` MB (a TINKER_LOG_MAX_MB value).
    pub fn new(sink: M, max_mb: Option<&str>) -> Self {
        Self::capped(sink, cap_bytes(max_mb))
    }

    fn capped(sink: M, cap: u64) -> Self {
        Self { sink, budget: Arc::new(Budget::new(cap)) }
    }

    fn event_writer<W: Write>(&self, inner: W, level: Level) -> EventWriter<W> {
        EventWriter { inner, level, budget: self.budget.clone(), line: Vec::new() }
    }
}

impl<'a, M: MakeWriter<'a>> MakeWriter<'a> for Redacting<M> {
    type Writer = EventWriter<M::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        // No event to go by: held to INFO's share of the cap.
        self.event_writer(self.sink.make_writer(), Level::INFO)
    }

    fn make_writer_for(&'a self, meta: &Metadata<'_>) -> Self::Writer {
        self.event_writer(self.sink.make_writer_for(meta), *meta.level())
    }
}

/// How much of a run's log may still be written.
#[derive(Debug)]
struct Budget {
    /// Bytes past which only WARN and ERROR get through, and past twice this, nothing.
    cap: u64,
    written: AtomicU64,
    /// Whether the line saying the cap was passed has gone out.
    noticed: AtomicBool,
}

impl Budget {
    fn new(cap: u64) -> Self {
        Self { cap, written: AtomicU64::new(0), noticed: AtomicBool::new(false) }
    }

    /// What goes out for an event at `level` whose line is `len` bytes: the notice (once, with
    /// the first event past the cap), and whether the line itself.
    fn admit(&self, level: Level, len: usize) -> (Option<String>, bool) {
        let written = self.written.load(Ordering::Relaxed);
        if written < self.cap {
            self.written.fetch_add(len as u64, Ordering::Relaxed);
            return (None, true);
        }
        let notice = (!self.noticed.swap(true, Ordering::Relaxed)).then(|| self.notice());
        let write = level <= Level::WARN && written < self.cap.saturating_mul(2);
        let added = notice.as_ref().map_or(0, String::len) + if write { len } else { 0 };
        self.written.fetch_add(added as u64, Ordering::Relaxed);
        (notice, write)
    }

    /// Written by the log writer itself, in the formatter's shape: it can't log through
    /// tracing, which would come back here.
    fn notice(&self) -> String {
        format!(
            "{}  WARN tinker::logging: this run's log passed {} (TINKER_LOG_MAX_MB): only WARN and ERROR from here, and nothing past {}\n",
            chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.6fZ"),
            size(self.cap),
            size(self.cap.saturating_mul(2)),
        )
    }
}

fn size(bytes: u64) -> String {
    if bytes % MB == 0 {
        format!("{} MB", bytes / MB)
    } else {
        format!("{bytes} bytes")
    }
}

/// One event's writer: keeps what the formatter writes and passes it on, redacted and counted,
/// once the line is complete (or the writer is dropped).
pub struct EventWriter<W: Write> {
    inner: W,
    level: Level,
    budget: Arc<Budget>,
    line: Vec<u8>,
}

impl<W: Write> EventWriter<W> {
    fn emit(&mut self) -> io::Result<()> {
        if self.line.is_empty() {
            return Ok(());
        }
        let line = std::mem::take(&mut self.line);
        let text = String::from_utf8_lossy(&line);
        let text = redact(&text);
        let (notice, write) = self.budget.admit(self.level, text.len());
        let mut out = notice.unwrap_or_default();
        if write {
            out.push_str(&text);
        }
        if out.is_empty() {
            return Ok(());
        }
        self.inner.write_all(out.as_bytes())
    }
}

impl<W: Write> Write for EventWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.line.extend_from_slice(bytes);
        if self.line.ends_with(b"\n") {
            self.emit()?;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.emit()?;
        self.inner.flush()
    }
}

impl<W: Write> Drop for EventWriter<W> {
    fn drop(&mut self) {
        let _ = self.emit();
    }
}

/// Whether text can hold anything [`redact`] takes out: a query or fragment, a user:password,
/// an opaque URL.
static MAY_CARRY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)[?#@]|data:|javascript:|blob:").expect("valid regex"));

/// A terminal's colour code: the formatter colours the level and target.
static ANSI: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*[A-Za-z]").expect("valid regex"));

/// A run of characters that may belong to a URL: anything but whitespace, control characters,
/// quotes and angle brackets. A backslash escape (`\/`, `\u0026`) stays in it; an escaped quote
/// or backslash (`\"`, `\\`) ends it, as it ends a string in JSON and Debug output.
static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:[^\s\x00-\x1f\x7f"<>\\]|\\[^\s\x00-\x1f\x7f"<>\\])+"#).expect("valid regex")
});

/// Where a URL with a scheme starts: `https://`, or `https:\/\/` as some JSON writers put it.
static SCHEME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z][A-Za-z0-9+.\-]*:(?://|\\/\\/)").expect("valid regex"));

/// Where a scheme-relative URL (`//cdn.example.com/x.js`) starts, in the capture.
static SCHEME_RELATIVE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|[^A-Za-z0-9:/\\])(//|\\/\\/)").expect("valid regex"));

/// Where a `data:` or `javascript:` URL starts. Its payload may hold anything, spaces and
/// quotes included, so the rest of the line goes with it. A data: URL has a comma before any
/// space (`data:text/html;base64,`), which "raw data: 640x480" hasn't.
static OPAQUE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:data:[^\s,]*,|javascript:\S)").expect("valid regex"));

/// A `blob:` URL, to the end of its token.
static BLOB: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bblob:.+").expect("valid regex"));

/// `text` without the secrets URLs carry, wherever a URL sits in it: bare, quoted, in JSON
/// (`https:\/\/` escapes too) or Debug output; with a scheme, scheme-relative (`//`), or
/// relative or a bare host with a query. User:password and fragments go, and a query keeps its
/// keys (`?org&token`, as compare runs record URLs). A `data:` or `javascript:` URL becomes
/// its scheme and takes the rest of its line; a `blob:` URL becomes its scheme. Text without
/// any of that comes back untouched, and redacting twice changes nothing more.
pub fn redact(text: &str) -> Cow<'_, str> {
    if !MAY_CARRY.is_match(text) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let (body, end) = line.strip_suffix('\n').map_or((line, ""), |body| (body, "\n"));
        redact_line(body, &mut out);
        out.push_str(end);
    }
    if out == text {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(out)
    }
}

/// One line, its colour codes kept where they are.
fn redact_line(line: &str, out: &mut String) {
    let mut start = 0;
    let mut cut = false;
    for code in ANSI.find_iter(line) {
        if !cut {
            cut = redact_span(&line[start..code.start()], out);
        }
        out.push_str(code.as_str());
        start = code.end();
    }
    if !cut {
        redact_span(&line[start..], out);
    }
}

/// Text between colour codes. True when it ended inside a `data:` or `javascript:` URL, which
/// takes the rest of the line.
fn redact_span(span: &str, out: &mut String) -> bool {
    let (mut text, mut cut) = rewrite_span(span);
    // A stray escape character (one starting no colour code) could make a colour code of what
    // a token leaves when it loses its secrets (`\x1b[9:@m` → `\x1b[m`), which a second pass
    // would read differently. Where anything changed, they go.
    if span.contains('\x1b') && text != span {
        (text, cut) = rewrite_span(&span.replace('\x1b', ""));
    }
    out.push_str(&text);
    cut
}

fn rewrite_span(span: &str) -> (String, bool) {
    // The cut before the tokens, so none is read once with the payload and again without it.
    let (kept, cut) = match OPAQUE.find(span) {
        Some(url) => (Cow::Owned(format!("{}{}", &span[..url.start()], scheme_of(url.as_str()))), true),
        None => (Cow::Borrowed(span), false),
    };
    (TOKEN.replace_all(&kept, |token: &Captures| rewrite_token(&token[0])).into_owned(), cut)
}

/// `data:` of `data:text/plain,hi`.
fn scheme_of(url: &str) -> &str {
    url.find(':').map_or(url, |colon| &url[..=colon])
}

/// One token: a URL in it loses its secrets; anything else comes back as it was.
fn rewrite_token(token: &str) -> String {
    // The blob: cut first, as the data: one, so what's left reads the same a second time.
    let token = match BLOB.find(token) {
        Some(blob) => Cow::Owned(format!("{}{}", &token[..blob.start()], scheme_of(blob.as_str()))),
        None => Cow::Borrowed(token),
    };
    // A URL that starts after the token's first `?` or `#` is in a query value or fragment,
    // which go anyway.
    let delimiter = token.find(['?', '#']).unwrap_or(token.len());
    let scheme = SCHEME.find(&token).map(|head| (head.start(), head.len()));
    let relative = SCHEME_RELATIVE.captures(&token).and_then(|c| c.get(1)).map(|head| (head.start(), head.len()));
    match [scheme, relative].into_iter().flatten().filter(|(start, _)| *start < delimiter).min() {
        Some((start, len)) => format!("{}{}", &token[..start], rewrite_url(&token[start..], len)),
        None => cut_to_keys(drop_userinfo(&token)).into_owned(),
    }
}

/// A URL whose first `head` bytes are its `scheme://` (`//`, `https:\/\/`), without
/// user:password, query values or fragment.
fn rewrite_url(url: &str, head: usize) -> String {
    let (head, rest) = url.split_at(head);
    let (authority, rest) = rest.split_at(rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len()));
    let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    format!("{head}{host}{}", keys_only(rest))
}

/// A path with its query cut to the keys (`?org&token`) and its fragment dropped.
fn keys_only(rest: &str) -> Cow<'_, str> {
    let Some(at) = rest.find(['?', '#']) else {
        return Cow::Borrowed(rest);
    };
    let (path, tail) = rest.split_at(at);
    let query = tail.strip_prefix('?').map(|query| query.split('#').next().unwrap_or_default());
    // A key's trailing backslash was half of an escape (`\&`), and it would end the token.
    let keys: Vec<&str> = query
        .into_iter()
        .flat_map(|query| query.split('&'))
        .map(|pair| pair.split('=').next().unwrap_or_default().trim_end_matches('\\'))
        .filter(|key| !key.is_empty())
        .collect();
    if keys.is_empty() {
        Cow::Borrowed(path)
    } else {
        Cow::Owned(format!("{path}?{}", keys.join("&")))
    }
}

/// A broker-style `user:password@host` without the user:password. Only with a `:` before the
/// `@`, so `git@github.com` and email addresses stay.
fn drop_userinfo(token: &str) -> Cow<'_, str> {
    let authority = &token[..token.find(['/', '\\', '?', '#']).unwrap_or(token.len())];
    match authority.rfind('@') {
        Some(at) if authority[..at].contains(':') => {
            // What opens the token stays: `(user:pw@host)`.
            let start = authority.find(|c| !matches!(c, '(' | '[' | '{' | '\'')).unwrap_or(0);
            Cow::Owned(format!("{}{}", &token[..start], &token[at + 1..]))
        }
        _ => Cow::Borrowed(token),
    }
}

/// A relative URL or bare host whose query or fragment holds values, cut to the query's keys.
/// A lone `?` or `#` with no `=` after it is left alone: it's text more often than a URL.
fn cut_to_keys(token: Cow<'_, str>) -> Cow<'_, str> {
    match token.find(['?', '#']) {
        Some(at) if token[at..].contains('=') => Cow::Owned(keys_only(&token).into_owned()),
        _ => token,
    }
}

/// `value`'s enum variant, without its fields: `KeyboardInput` for a key press, whose Debug
/// output would carry what was typed.
pub fn variant_name(value: &impl std::fmt::Debug) -> String {
    let debug = format!("{value:?}");
    debug.split(|c: char| !(c.is_alphanumeric() || c == '_')).next().unwrap_or_default().to_string()
}

/// What `f` logs under `rust_log` (unset when None), as Tinker writes it: filtered, formatted
/// and redacted, with no colour codes. For tests that check what reaches the log.
#[cfg(test)]
pub(crate) fn capture_logs(rust_log: Option<&str>, f: impl FnOnce()) -> String {
    let sink = Captured::default();
    tracing::subscriber::with_default(subscriber(rust_log, Redacting::capped(sink.clone(), DEFAULT_MAX_MB * MB), false), f);
    sink.text()
}

/// A sink that keeps what it's given, for tests.
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct Captured(Arc<std::sync::Mutex<Vec<u8>>>);

#[cfg(test)]
impl Captured {
    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

#[cfg(test)]
impl Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
impl<'a> MakeWriter<'a> for Captured {
    type Writer = Captured;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Input, and what the log gets.
    const REDACTED: &[(&str, &str)] = &[
        // Schemes, user:password, query values, fragments.
        (
            "https://u:p@app.example.com:8443/devices/42?org=7&token=x#top",
            "https://app.example.com:8443/devices/42?org&token",
        ),
        ("http://x.test/a?b=1", "http://x.test/a?b"),
        ("ws://127.0.0.1:3003/ws?token=abc", "ws://127.0.0.1:3003/ws?token"),
        ("wss://x.test/socket?session=abc#frame", "wss://x.test/socket?session"),
        ("mqtt://user:hunter2@broker.local:1883", "mqtt://broker.local:1883"),
        ("file:///Users/dan/report.html?run=7#step-3", "file:///Users/dan/report.html?run"),
        ("HTTPS://X.TEST/P?T=1", "HTTPS://X.TEST/P?T"),
        ("http://[::1]:3003/?a=1", "http://[::1]:3003/?a"),
        ("tinker://newtab/?jar=wos31#jars=ZXhhbXBsZQ", "tinker://newtab/?jar"),
        // Keys without values stay; a query of no keys goes.
        ("https://x.test/?flag&other=1", "https://x.test/?flag&other"),
        ("https://x.test/?", "https://x.test/"),
        ("https://x.test/?=hunter2&&", "https://x.test/"),
        ("https://x.test/cb#access_token=hunter2", "https://x.test/cb"),
        (
            "https://auth.test/login?redirect_uri=https://app.test/cb?code=hunter2&state=abc",
            "https://auth.test/login?redirect_uri&state",
        ),
        // Several in a line, and around them.
        (
            "Tab 3 https://a.test/?t=1 then http://b.test/x?y=2#z done",
            "Tab 3 https://a.test/?t then http://b.test/x?y done",
        ),
        ("url=https://x.test/?t=hunter2 next", "url=https://x.test/?t next"),
        ("<https://x.test/?t=hunter2>", "<https://x.test/?t>"),
        // A closing mark inside the token is part of the value it ends.
        ("(see https://x.test/?t=hunter2)", "(see https://x.test/?t"),
        ("'https://x.test/?t=hunter2'", "'https://x.test/?t"),
        // Quoted, Debug output, JSON.
        ("\"https://x.test/?t=hunter2\"", "\"https://x.test/?t\""),
        (
            "TabCreated { id: 1, url: \"https://x.test/p?token=hunter2\" }",
            "TabCreated { id: 1, url: \"https://x.test/p?token\" }",
        ),
        (
            "CommandReceived { command: \"{\\\"navigate\\\":{\\\"url\\\":\\\"https://x.test/?t=hunter2\\\"}}\" }",
            "CommandReceived { command: \"{\\\"navigate\\\":{\\\"url\\\":\\\"https://x.test/?t\\\"}}\" }",
        ),
        (
            r#"{"url":"https://x.test/p?token=hunter2","id":3}"#,
            r#"{"url":"https://x.test/p?token","id":3}"#,
        ),
        (
            r#"{"url":"https:\/\/u:p@x.test\/p?token=hunter2#f"}"#,
            r#"{"url":"https:\/\/x.test\/p?token"}"#,
        ),
        // \u0026 doesn't split the query: the value takes the rest, keys and all.
        (r#"{"url":"https://x.test/?a=1\u0026token=hunter2"}"#, r#"{"url":"https://x.test/?a"}"#),
        // Opaque URLs.
        ("Tab 2 navigates to data:text/html,<h1>Hello customer</h1> (3 ms)", "Tab 2 navigates to data:"),
        ("url: \"data:text/plain;base64,aHVudGVyMg==\" }", "url: \"data:"),
        ("DATA:,hunter2", "DATA:"),
        ("go javascript:alert(document.cookie) now", "go javascript:"),
        ("blob:https://x.test/550e8400-e29b-41d4-a716-446655440000 loaded", "blob: loaded"),
        // A data: URL in a query takes the rest of the line, later keys too.
        ("https://x.test/?img=data:image/png;base64,aHVudGVy&t=1 more", "https://x.test/?img"),
        // Relative, bare hosts, scheme-relative.
        ("GET /api/devices?org=7&token=abc 200", "GET /api/devices?org&token 200"),
        ("?token=hunter2", "?token"),
        ("app.example.com/login?token=hunter2", "app.example.com/login?token"),
        ("/callback#access_token=hunter2", "/callback"),
        ("//cdn.example.com/x.js?sig=hunter2#f", "//cdn.example.com/x.js?sig"),
        ("src=//u:p@cdn.example.com/x.js", "src=//cdn.example.com/x.js"),
        ("url(//cdn.example.com/a.png?v=1)", "url(//cdn.example.com/a.png?v"),
        (r#""\/\/cdn.example.com\/x.js?sig=hunter2""#, r#""\/\/cdn.example.com\/x.js?sig""#),
        // A broker written without a scheme.
        ("broker u:hunter2@broker.local:1883 down", "broker broker.local:1883 down"),
        ("(u:hunter2@broker.local)", "(broker.local)"),
        // Lines: each one on its own.
        (
            "a https://x/?t=1\nb data:,hunter2 c https://y/?u=2\nd https://z/?v=3\n",
            "a https://x/?t\nb data:\nd https://z/?v\n",
        ),
        // Colour codes stay, and don't hide what follows them.
        (
            "\x1b[2m2027\x1b[0m \x1b[32m INFO\x1b[0m \x1b[3murl\x1b[0m\x1b[2m=\x1b[0mhttps://x.test/?t=hunter2",
            "\x1b[2m2027\x1b[0m \x1b[32m INFO\x1b[0m \x1b[3murl\x1b[0m\x1b[2m=\x1b[0mhttps://x.test/?t",
        ),
        (
            "\x1b[3msrc\x1b[0m\x1b[2m=\x1b[0mdata:text/html,hunter2 \x1b[3mid\x1b[0m\x1b[2m=\x1b[0m3",
            "\x1b[3msrc\x1b[0m\x1b[2m=\x1b[0mdata:\x1b[3m\x1b[0m\x1b[2m\x1b[0m",
        ),
        ("\x1b[0m//u:p@cdn.example.com/x", "\x1b[0m//cdn.example.com/x"),
    ];

    /// Lines with nothing to take out.
    const UNTOUCHED: &[&str] = &[
        "",
        "2027-01-02T10:00:00.123456Z  INFO ThreadId(01) tinker::browser: src/browser/mod.rs:280: Navigating tab 3",
        "🚀 Tinker API server listening on http://127.0.0.1:3003",
        "https://example.com/path/to/page",
        "Is it up? yes, tab #3 of 5 (50%)",
        "git@github.com:MadnessEngineering/Tinker.git",
        "dan@example.com wrote 3 lines",
        "Capturing screenshot from raw data: 640x480",
        "Recording metadata: 12 events",
        "Debug { a: Some(1), b: [2, 3], c: \"x\" }",
        "regex (?i)^abc$ matched",
        r"C:\Users\dan\tinker.log",
        "key=value other=1",
        "héllo wörld 😀 — ok? #1",
        "Window 1 split 2 ways: [3, 4]",
        "blob: and data: and javascript: as words",
        "a stray \x1b(B escape, ok? #2",
    ];

    #[test]
    fn urls_lose_their_secrets() {
        for (input, expected) in REDACTED {
            assert_eq!(redact(input), *expected, "input: {input:?}");
        }
    }

    #[test]
    fn text_without_urls_is_untouched() {
        for text in UNTOUCHED {
            assert!(matches!(redact(text), Cow::Borrowed(same) if same == *text), "{text:?}");
        }
    }

    #[test]
    fn redacting_twice_changes_nothing_more() {
        for text in REDACTED.iter().map(|(input, _)| *input).chain(UNTOUCHED.iter().copied()) {
            let once = redact(text).into_owned();
            assert_eq!(redact(&once), once, "input: {text:?}");
        }
    }

    /// Random text from the pieces URLs and log lines are made of: redact never panics, and a
    /// second pass changes nothing.
    #[test]
    fn redact_holds_up_on_random_text() {
        const PIECES: &[&str] = &[
            "https://", "http:\\/\\/", "//", "mqtt://", "data:,", "data:text/html,", "javascript:", "blob:", "u:p@",
            "@", ":", "/", "\\/", "\\", "\\\"", "\"", "'", "?", "#", "=", "&", "\\u0026", " ", "\n", "\t", "(", ")",
            "<", ">", "x", "ab", "9", "%20", ".", "-", "é", "😀", "\x1b[0m", "\x1b[2m", "\x1b", "[", "]",
        ];
        let mut seed: u64 = 0x5eed_7147_0000_0001;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..50_000 {
            let len = (next() % 24) as usize;
            let text: String = (0..len).map(|_| PIECES[(next() % PIECES.len() as u64) as usize]).collect();
            let once = redact(&text).into_owned();
            assert_eq!(redact(&once), once, "input: {text:?}");
        }
    }

    #[test]
    fn secrets_in_a_formatted_line_never_reach_the_log() {
        let out = capture_logs(Some("trace"), || {
            tracing::trace!("Tab 1 navigates to {}", "https://u:pw@x.test/start?token=hunter2#frag");
            tracing::debug!("payload {:?}", serde_json::json!({ "src": "data:text/html,hunter2" }));
        });
        assert!(out.contains("Tab 1 navigates to https://x.test/start?token"), "{out}");
        assert!(out.contains("payload Object {\"src\": String(\"data:"), "{out}");
        assert!(!out.contains("hunter2") && !out.contains("pw@"), "{out}");
    }

    #[test]
    fn lines_keep_the_formatter_s_shape() {
        let out = capture_logs(None, || tracing::info!("Navigating tab {}", 3));
        assert!(out.contains(" INFO ThreadId("), "{out}");
        assert!(out.contains(" tinker::logging::tests: src/logging.rs:"), "{out}");
        assert!(out.ends_with(": Navigating tab 3\n"), "{out}");
        assert!(!out.contains('\x1b'), "no colour off a terminal: {out:?}");
    }

    /// Lines from each target and level, to see which a filter lets through.
    fn log_one_of_each() {
        tracing::info!(target: "tinker::browser", "tinker-info");
        tracing::debug!(target: "tinker::browser", "tinker-debug");
        tracing::info!(target: "wry", "wry-info");
        tracing::warn!(target: "wry", "wry-warn");
    }

    #[test]
    fn by_default_tinker_logs_info_and_the_rest_warnings() {
        for rust_log in [None, Some(""), Some("  ")] {
            let out = capture_logs(rust_log, log_one_of_each);
            assert!(out.contains("tinker-info") && out.contains("wry-warn"), "{rust_log:?}: {out}");
            assert!(!out.contains("tinker-debug") && !out.contains("wry-info"), "{rust_log:?}: {out}");
        }
    }

    #[test]
    fn rust_log_alone_decides_when_set() {
        let out = capture_logs(Some("tinker=debug"), log_one_of_each);
        assert!(out.contains("tinker-debug") && out.contains("tinker-info"), "{out}");
        assert!(!out.contains("wry-info") && !out.contains("wry-warn"), "nothing forced on top: {out}");

        let out = capture_logs(Some("wry=info"), log_one_of_each);
        assert!(out.contains("wry-info") && !out.contains("tinker-info"), "{out}");
    }

    #[test]
    fn a_rust_log_of_nothing_that_parses_logs_warnings() {
        let out = capture_logs(Some("tinker=loud"), log_one_of_each);
        assert!(out.contains("wry-warn") && !out.contains("tinker-info"), "{out}");
    }

    #[test]
    fn the_cap_comes_from_tinker_log_max_mb() {
        assert_eq!(cap_bytes(None), 50 * MB);
        assert_eq!(cap_bytes(Some("5")), 5 * MB);
        assert_eq!(cap_bytes(Some(" 7 ")), 7 * MB);
        for bad in ["0", "-3", "1.5", "lots", ""] {
            assert_eq!(cap_bytes(Some(bad)), 50 * MB, "{bad:?}");
        }
    }

    /// A line of `len` bytes, newline included, starting with `mark`.
    fn line(mark: &str, len: usize) -> String {
        format!("{mark}{}\n", "x".repeat(len - mark.len() - 1))
    }

    fn write_line(sink: &Redacting<Captured>, level: Level, text: &str) {
        let mut writer = sink.event_writer(sink.sink.make_writer(), level);
        writer.write_all(text.as_bytes()).unwrap();
    }

    #[test]
    fn the_writer_redacts_each_line() {
        let sink = Redacting::capped(Captured::default(), MB);
        write_line(&sink, Level::INFO, "Tab 1 at https://x.test/?token=hunter2#f\n");
        assert_eq!(sink.sink.text(), "Tab 1 at https://x.test/?token\n");
    }

    #[test]
    fn past_the_cap_only_warnings_and_errors_then_nothing() {
        let sink = Redacting::capped(Captured::default(), 1000);
        // 1000 bytes of info: all of it, the last line reaching the cap.
        for _ in 0..10 {
            write_line(&sink, Level::INFO, &line("info", 100));
        }
        // Past the cap: one notice, and no more info or debug.
        write_line(&sink, Level::INFO, &line("late-info", 100));
        write_line(&sink, Level::DEBUG, &line("late-debug", 100));
        write_line(&sink, Level::TRACE, &line("late-trace", 100));
        // Warnings and errors until twice the cap; then nothing.
        for _ in 0..20 {
            write_line(&sink, Level::WARN, &line("warn", 100));
            write_line(&sink, Level::ERROR, &line("error", 100));
        }

        let out = sink.sink.text();
        let lines: Vec<&str> = out.lines().collect();
        let notices: Vec<usize> = (0..lines.len()).filter(|&i| lines[i].contains("passed 1000 bytes")).collect();
        assert_eq!(notices.len(), 1, "{out}");
        let notice = notices[0];
        assert!(lines[notice].contains("WARN tinker::logging: this run's log passed 1000 bytes (TINKER_LOG_MAX_MB)"), "{out}");
        assert!(lines[..notice].iter().all(|l| l.starts_with("info")) && notice == 10, "{out}");
        assert!(!out.contains("late-"), "{out}");
        let after = &lines[notice + 1..];
        assert!(!after.is_empty() && after.iter().all(|l| l.starts_with("warn") || l.starts_with("error")), "{out}");
        // Each line goes in whole: the last one in started under twice the cap.
        assert!(out.len() <= 2000 + 100 && out.len() > 2000 - 100, "{} bytes", out.len());

        write_line(&sink, Level::ERROR, &line("final-error", 100));
        assert!(!sink.sink.text().contains("final-error"));
    }

    #[test]
    fn enum_variants_without_their_fields() {
        #[derive(Debug)]
        #[allow(dead_code)]
        enum Input {
            Typed { text: &'static str },
            Dropped(&'static str),
            Moved,
        }
        assert_eq!(variant_name(&Input::Typed { text: "hunter2" }), "Typed");
        assert_eq!(variant_name(&Input::Dropped("/x/customer.csv")), "Dropped");
        assert_eq!(variant_name(&Input::Moved), "Moved");
    }
}
