//! Tinker's logs: what reaches them, in what shape, and how much of it.
//!
//! They keep the compare runs' rule for customer data: tab and window ids, counts, sizes and
//! durations, never page text. Every sink goes through [`Redacting`], which takes the secrets
//! out of any URL a line carries and holds a run's log to a size cap. Panics go through it too.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::borrow::Cow;
use std::io::{self, IsTerminal, Write};
use std::panic::Location;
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

/// The filter `--debug` asks for when RUST_LOG is unset or empty.
pub const DEBUG_FILTER: &str = "warn,tinker=debug";

/// A run's log cap, in MB, when TINKER_LOG_MAX_MB is unset or not a whole number above 0.
pub const DEFAULT_MAX_MB: u64 = 50;

const MB: u64 = 1024 * 1024;

/// Start logging for this run. RUST_LOG, when set, is the whole filter, else `debug` asks for
/// [`DEBUG_FILTER`]; TINKER_LOG_MAX_MB caps the log. Lines go to stderr in MCP mode, where
/// stdout carries the protocol, else to stdout (`tinker ctl start` points it at
/// ~/.tinker/logs), and panics go with them. Colours only on a terminal.
pub fn init(mcp: bool, debug: bool) {
    let rust_log = directives(std::env::var("RUST_LOG").ok(), debug);
    let max_mb = std::env::var("TINKER_LOG_MAX_MB").ok();
    if mcp {
        let sink = Redacting::new(io::stderr, max_mb.as_deref());
        log_panics(sink.clone());
        subscriber(rust_log.as_deref(), sink, io::stderr().is_terminal()).init();
    } else {
        let sink = Redacting::new(io::stdout, max_mb.as_deref());
        log_panics(sink.clone());
        subscriber(rust_log.as_deref(), sink, io::stdout().is_terminal()).init();
    }
}

/// Panics into `sink`, redacted and counted as any line is: the default hook writes them to
/// stderr as they are, and `tinker ctl start` points stderr at the log too. Past the filter, so
/// a RUST_LOG that leaves Tinker out still shows them.
fn log_panics<M>(sink: Redacting<M>)
where
    M: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    std::panic::set_hook(Box::new(move |info| {
        let payload = info.payload();
        let message = payload.downcast_ref::<&str>().copied().or_else(|| payload.downcast_ref::<String>().map(String::as_str));
        let line = panic_line(std::thread::current().name(), info.location(), message, &Backtrace::capture());
        let mut writer = sink.event_writer(sink.sink.make_writer(), Level::ERROR);
        let _ = writer.write_all(line.as_bytes());
    }));
}

/// A panic in the formatter's shape, with its backtrace when RUST_BACKTRACE asks for one.
fn panic_line(thread: Option<&str>, location: Option<&Location<'_>>, message: Option<&str>, backtrace: &Backtrace) -> String {
    let at = location.map(|at| format!("{}:{}: ", at.file(), at.line())).unwrap_or_default();
    let mut line = format!(
        "{} ERROR {:0>2?} tinker::panic: {at}thread '{}' panicked: {}\n",
        timestamp(),
        std::thread::current().id(),
        thread.unwrap_or("<unnamed>"),
        message.unwrap_or("Box<dyn Any>"),
    );
    if backtrace.status() == BacktraceStatus::Captured {
        line.push_str(backtrace.to_string().trim_end());
        line.push('\n');
    }
    line
}

/// Now, as the formatter writes the time.
fn timestamp() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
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

/// The directives a run logs with: RUST_LOG when set and not blank, else [`DEBUG_FILTER`] for
/// `--debug`, else none, which [`filter`] reads as [`DEFAULT_FILTER`].
fn directives(rust_log: Option<String>, debug: bool) -> Option<String> {
    rust_log.filter(|d| !d.trim().is_empty()).or_else(|| debug.then(|| DEBUG_FILTER.to_string()))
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
#[derive(Clone)]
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
            timestamp(),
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
/// a path parameter's value, an opaque URL.
static MAY_CARRY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)[?#@]|data:|javascript:|blob:|;[^\s;=]*=").expect("valid regex"));

/// A terminal's colour code: the formatter colours the level and target.
static ANSI: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*[A-Za-z]").expect("valid regex"));

/// A character that may belong to a URL: anything but whitespace, control characters, quotes
/// and angle brackets. A backslash escape (`\/`, `\u0026`) is one; an escaped quote or
/// backslash (`\"`, `\\`) isn't, as it ends a string in JSON and Debug output.
const URL_CHAR: &str = r#"(?:[^\s\x00-\x1f\x7f"<>\\]|\\[^\s\x00-\x1f\x7f"<>\\])"#;

/// A run of [`URL_CHAR`]s.
static TOKEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!("{URL_CHAR}+")).expect("valid regex"));

/// Where a URL with a scheme starts: `https://`, or `https:\/\/` and `https:\u002F\u002F` as
/// some JSON writers put it.
static SCHEME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[A-Za-z][A-Za-z0-9+.\-]*:(?://|\\/\\/|\\u002[fF]\\u002[fF])").expect("valid regex")
});

/// Where a scheme-relative URL (`//cdn.example.com/x.js`) starts, in the capture.
static SCHEME_RELATIVE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|[^A-Za-z0-9:/\\])(//|\\/\\/)").expect("valid regex"));

/// A user:password after any `scheme://` or `//`, what comes before it in the capture: a URL
/// nested in another's path, one of several in a token, or one after a `?` in text. Up to the
/// last `@`, as for a URL's own.
static NESTED_USERINFO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)([a-z][a-z0-9+.\-]*:(?://|\\/\\/|\\u002f\\u002f)|(?:^|[^A-Za-z0-9:/\\])(?://|\\/\\/))[^/\\?#\s]*@")
        .expect("valid regex")
});

/// A path's `;name=value` parameter (`;jsessionid=…`), `;name` in the capture.
static PATH_PARAM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(;[^;/?#=\\\s]*)=[^;/?#\\\s]*").expect("valid regex"));

/// Where a `data:` or `javascript:` URL starts. Its payload may hold anything, spaces, quotes
/// and newlines included, so the rest of the event goes with it. A data: URL's media type may
/// have spaces around a `;` (`data:text/html; charset=utf-8,`) but has its comma right after,
/// which "raw data: 640x480, 24-bit" and a Debug `data: None,` haven't.
static OPAQUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:data:(?:[a-z0-9.+\-]+/[a-z0-9.+\-]+)?(?:\s*;\s*[a-z0-9.+\-]+(?:=[^,;\s]*)?)*,|javascript:\s*\S)")
        .expect("valid regex")
});

/// A `blob:` URL, to the end of its token.
static BLOB: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(r"(?i)\bblob:{URL_CHAR}+")).expect("valid regex"));

/// `text`, one event's line or lines, without the secrets URLs carry, wherever a URL sits in
/// it: bare, quoted, in JSON (`https:\/\/` escapes too) or Debug output; with a scheme,
/// scheme-relative (`//`), or relative or a bare host with a query. Every URL loses its
/// user:password and fragment; a query keeps only its keys (`?org&token`, as compare runs
/// record URLs), and only those that look like a parameter's name; a path's parameters keep
/// their names (`;jsessionid`). A query runs to the quote or bracket that opened the URL,
/// spaces and quotes on the way included, and with nothing to close it to the end of the event.
/// A `data:` or `javascript:` URL becomes its scheme and takes the rest of the event too; a
/// `blob:` URL becomes its scheme. Colour codes stay. Text without any of that comes back
/// untouched, and redacting twice changes nothing more.
pub fn redact(text: &str) -> Cow<'_, str> {
    if !MAY_CARRY.is_match(text) {
        return Cow::Borrowed(text);
    }
    let (body, end) = text.strip_suffix('\n').map_or((text, ""), |body| (body, "\n"));
    let mut out = String::with_capacity(text.len());
    let mut start = 0;
    let mut cut = false;
    for code in ANSI.find_iter(body) {
        if !cut {
            cut = redact_span(&body[start..code.start()], &mut out);
        }
        out.push_str(code.as_str());
        start = code.end();
    }
    if !cut {
        redact_span(&body[start..], &mut out);
    }
    out.push_str(end);
    if out == text {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(out)
    }
}

/// Text between colour codes. True when a cut in it took the rest of the event.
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
    // The cuts before the tokens, so none is read once with the payload and again without it.
    let (kept, cut) = match OPAQUE.find(span) {
        Some(url) => (Cow::Owned(format!("{}{}", &span[..url.start()], scheme_of(url.as_str()))), true),
        None => (Cow::Borrowed(span), false),
    };
    let kept = BLOB.replace_all(&kept, |blob: &Captures| scheme_of(&blob[0]).to_string());
    let mut out = String::with_capacity(kept.len());
    let mut at = 0;
    while let Some(token) = TOKEN.find_at(&kept, at) {
        out.push_str(&kept[at..token.start()]);
        let (text, next) = rewrite_token(&kept, token.start(), token.end());
        out.push_str(&text);
        match next {
            Some(next) => at = next.max(token.end()),
            None => return (out, true),
        }
    }
    out.push_str(&kept[at..]);
    (out, cut)
}

/// `data:` of `data:text/plain,hi`.
fn scheme_of(url: &str) -> &str {
    url.find(':').map_or(url, |colon| &url[..=colon])
}

/// The token at `start..end` of `span`, a URL in it without its secrets, and where the span
/// goes on from: the token's end, or the mark closing a query that ran past it. None when a
/// query took the rest of the event.
fn rewrite_token(span: &str, start: usize, end: usize) -> (String, Option<usize>) {
    let token = &span[start..end];
    // A URL that starts after the token's first `?` or `#` is in a query value or fragment,
    // which go anyway.
    let delimiter = token.find(['?', '#']).unwrap_or(token.len());
    let scheme = SCHEME.find(token).map(|head| (head.start(), head.len()));
    let relative = SCHEME_RELATIVE.captures(token).and_then(|c| c.get(1)).map(|head| (head.start(), head.len()));
    let Some((at, head)) = [scheme, relative].into_iter().flatten().filter(|(at, _)| *at < delimiter).min() else {
        return relative_url(span, start, end);
    };
    let (scheme, rest) = token[at..].split_at(head);
    let (authority, rest) = rest.split_at(rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len()));
    let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    let query = rest.find(['?', '#']);
    let url = format!("{}{scheme}{host}{}", drop_userinfo(&token[..at]), clean_path(&rest[..query.unwrap_or(rest.len())]));
    match query {
        // `rest` ends the token.
        Some(query) => with_query(url, span, start, end - rest.len() + query),
        None => (url, Some(end)),
    }
}

/// A token without a URL before its query: a relative URL or bare host (`/api?org=7`,
/// `app.example.com/login?token=…`), a broker's `user:password@host`, or text. A `?` or `#`
/// with no `=` after it is text more often than a URL, unless the token is a path (`/…`,
/// `about:…`).
fn relative_url(span: &str, start: usize, end: usize) -> (String, Option<usize>) {
    // Read as what it leaves, so a second pass reads it the same.
    let token = drop_userinfo(&span[start..end]);
    // What it lost came before any query.
    let offset = end - token.len();
    let path = token.starts_with('/') || token.get(..6).is_some_and(|head| head.eq_ignore_ascii_case("about:"));
    let query = token.find(['?', '#']).filter(|at| path || token[*at..].contains('='));
    let head = &token[..query.unwrap_or(token.len())];
    let head = if path { clean_path(head) } else { NESTED_USERINFO.replace_all(head, "$1").into_owned() };
    match query {
        Some(query) => with_query(head, span, start, offset + query),
        None => (head, Some(end)),
    }
}

/// A path without its parameters' values or the user:password of a URL nested in it.
fn clean_path(path: &str) -> String {
    let path = PATH_PARAM.replace_all(path, "$1");
    NESTED_USERINFO.replace_all(&path, "$1").into_owned()
}

/// `url` (up to its query) and the query or fragment at `query` in `span`, cut to its keys.
/// Its end is the mark closing the token at `token` (a quote after as many backslashes as
/// opened it, or `>`): a value may hold raw spaces, quotes and brackets. With no mark to close
/// it, the rest of the event goes with it, and the answer's end is None.
fn with_query(url: String, span: &str, token: usize, query: usize) -> (String, Option<usize>) {
    let closing = opener(&span[..token]).and_then(|opener| opener.close(span, query));
    let tail = &span[query..closing.unwrap_or(span.len())];
    (format!("{url}{}", keys_of(tail)), closing)
}

/// What opens a token a URL starts.
enum Opener {
    /// `"`, after this many backslashes: a string in Debug output or JSON, nested as deep.
    Quote(usize),
    Angle,
}

/// The opener `before` (the text before a token) ends with, if any.
fn opener(before: &str) -> Option<Opener> {
    if before.ends_with('<') {
        return Some(Opener::Angle);
    }
    let quoted = before.strip_suffix('"')?;
    Some(Opener::Quote(quoted.len() - quoted.trim_end_matches('\\').len()))
}

impl Opener {
    /// Where the mark closing it starts in `span`, from `from` on.
    fn close(&self, span: &str, from: usize) -> Option<usize> {
        match *self {
            Opener::Angle => span[from..].find('>').map(|at| from + at),
            Opener::Quote(backslashes) => span[from..].match_indices('"').find_map(|(at, _)| {
                let quote = from + at;
                let run = span.as_bytes()[from..quote].iter().rev().take_while(|b| **b == b'\\').count();
                (run == backslashes).then_some(quote - run)
            }),
        }
    }
}

/// A query or fragment, from its `?` or `#`, cut to the query's keys (`?org&token`). A fragment
/// goes whole.
fn keys_of(tail: &str) -> String {
    let query = tail.strip_prefix('?').map(|query| query.split('#').next().unwrap_or_default());
    let keys: Vec<&str> = query.into_iter().flat_map(|query| query.split('&')).filter_map(key_of).collect();
    if keys.is_empty() {
        String::new()
    } else {
        format!("?{}", keys.join("&"))
    }
}

/// A query pair's key, if it looks like a parameter's name. Anything else in it, or a long run
/// with nothing marking words in it (`?8f3a9c1d2e3f4a5b`, a base64 token and its `=`), is more
/// likely a value sent without a key. By the key alone, as the log keeps no values to go by.
fn key_of(pair: &str) -> Option<&str> {
    let key = pair.split('=').next().unwrap_or_default();
    // A trailing backslash was half of an escape (`\&`).
    let key = key.trim_end_matches('\\');
    let named = key.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.[]%$~+*!".contains(&b));
    let words = key.len() < 16 || (key.len() < 32 && key.contains(['_', '-', '.']));
    (!key.is_empty() && named && words).then_some(key)
}

/// A broker-style `user:password@host` without the user:password. Only with a `:` (or `%3A`)
/// before the `@`, so `git@github.com` and email addresses stay.
fn drop_userinfo(token: &str) -> Cow<'_, str> {
    let authority = &token[..token.find(['/', '\\', '?', '#']).unwrap_or(token.len())];
    match authority.rfind('@') {
        Some(at) if authority[..at].contains(':') || authority[..at].to_ascii_lowercase().contains("%3a") => {
            // What opens the token stays: `(user:pw@host)`.
            let start = authority.find(|c| !matches!(c, '(' | '[' | '{' | '\'')).unwrap_or(0);
            Cow::Owned(format!("{}{}", &token[..start], &token[at + 1..]))
        }
        _ => Cow::Borrowed(token),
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
    // tracing caches whether a line is wanted, for every thread at once. While one dispatcher
    // exists it asks the thread that reaches the line first, so a test logging without a
    // capture would switch the line off in one capturing it. With a second for good, it asks
    // every dispatcher there is.
    static EVERY_THREAD: LazyLock<tracing::Dispatch> =
        LazyLock::new(|| tracing::Dispatch::new(tracing_subscriber::registry()));
    LazyLock::force(&EVERY_THREAD);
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
        // A bare URL's query takes the rest of the line: a raw space or quote may be in a value.
        ("Tab 3 https://a.test/?t=1 then http://b.test/x?y=2#z done", "Tab 3 https://a.test/?t"),
        ("url=https://x.test/?t=hunter2 next", "url=https://x.test/?t"),
        ("https://x.test/search?q=john smith&page=2", "https://x.test/search?q&page"),
        ("https://x.test/?q=\"hunter2\"&token=abc", "https://x.test/?q&token"),
        ("https://x.test/?q=<b>hunter2</b>&token=abc", "https://x.test/?q&token"),
        (r"https://x.test/?p=C:\\Users\\hunter2", "https://x.test/?p"),
        (
            "Tab 0 navigates to https://app.test/devices?filter={\"org\":\"acme-7\"}&token=abc123",
            "Tab 0 navigates to https://app.test/devices?filter&token",
        ),
        // A quote or bracket that opens the URL closes its query, whatever the value holds.
        ("<https://x.test/?t=hunter2> next", "<https://x.test/?t> next"),
        ("url: \"https://x.test/?q=a \\\"hunter2\\\" b\" }", "url: \"https://x.test/?q\" }"),
        // A closing mark that opened nothing is part of the value.
        ("(see https://x.test/?t=hunter2)", "(see https://x.test/?t"),
        ("'https://x.test/?t=hunter2'", "'https://x.test/?t"),
        // Every URL in a token loses its user:password: several, nested, after a `?` or `#`.
        ("https://a.test/path,https://u:p@b.test/", "https://a.test/path,https://b.test/"),
        ("https://a.test,https://u:p@b.test/", "https://a.test,https://b.test/"),
        ("urls=https://a.test/,https://u:p@b.test/x", "urls=https://a.test/,https://b.test/x"),
        ("https://web.archive.org/web/2020/https://user:pass@x.test/", "https://web.archive.org/web/2020/https://x.test/"),
        ("ok?https://u:p@x.test/", "ok?https://x.test/"),
        ("tab#https://u:p@x.test/", "tab#https://x.test/"),
        ("#https://u:hunter2@x.test/", "#https://x.test/"),
        ("why?https://u:p@x.test/?t=1", "why"),
        // Path parameters keep their names; a key that can't be a name, or a long run with
        // nothing marking words in it, is a value.
        ("https://x.test/p;jsessionid=ABC123SECRET?x=1", "https://x.test/p;jsessionid?x"),
        ("/p;jsessionid=ABC123SECRET", "/p;jsessionid"),
        ("https://x.test/reset?8f3a9c1d2e3f4a5b", "https://x.test/reset"),
        ("https://x.test/?dGhpcyBpcyBhIHNlY3JldA==", "https://x.test/"),
        ("https://x.test/?e=1&https://u:p@y.test/=2", "https://x.test/?e"),
        // Paths and about: lose their fragments, `=` or not.
        ("/callback#secrettoken", "/callback"),
        ("/app#/org/acme-corp/devices", "/app"),
        ("about:srcdoc#secret", "about:srcdoc"),
        // Other spellings of a user:password.
        (r"https:\u002F\u002Fu:p@x.test\u002Fp?t=1", r"https:\u002F\u002Fx.test\u002Fp?t"),
        ("user%3Apass@broker.local:1883", "broker.local:1883"),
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
        ("data:text/html; charset=utf-8,<h1>hunter2</h1>", "data:"),
        ("go javascript:alert(document.cookie) now", "go javascript:"),
        ("javascript: alert(hunter2)", "javascript:"),
        ("javascript:\talert(hunter2)", "javascript:"),
        ("blob:https://x.test/550e8400-e29b-41d4-a716-446655440000 loaded", "blob: loaded"),
        // A data: URL in a query takes the rest of the line, later keys too.
        ("https://x.test/?img=data:image/png;base64,aHVudGVy&t=1 more", "https://x.test/?img"),
        // Relative, bare hosts, scheme-relative.
        ("GET /api/devices?org=7&token=abc 200", "GET /api/devices?org&token"),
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
        // An event goes as a whole: a cut takes its later lines too...
        ("a https://x/?t=1\nb data:,hunter2 c https://y/?u=2\nd https://z/?v=3\n", "a https://x/?t\n"),
        ("Tab 1 navigates to data:text/html,hello\nhunter2 line\n", "Tab 1 navigates to data:\n"),
        ("Tab 1 navigates to javascript:a()\nhunter2()", "Tab 1 navigates to javascript:"),
        ("Tab 0 navigates to https://x.test/?q=line\nhunter2&token=abc", "Tab 0 navigates to https://x.test/?q&token"),
        // ...and without one, each line keeps its place.
        ("a \"https://x/?t=1\"\nb https://y/\n", "a \"https://x/?t\"\nb https://y/\n"),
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
        // A colour code in a value doesn't end the query's cut.
        ("https://x.test/?t=a\x1b[mhunter2", "https://x.test/?t\x1b[m"),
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
        "Capturing screenshot from raw data: 640x480, 24-bit",
        "Debug { data: None, url: None }",
        "Recording metadata: 12 events",
        "a;b=c and x;y=z",
        "Debug { a: Some(1), b: [2, 3], c: \"x\" }",
        "regex (?i)^abc$ matched",
        r"C:\Users\dan\tinker.log",
        "key=value other=1",
        "héllo wörld 😀 — ok? #1",
        "Window 1 split 2 ways: [3, 4]",
        "blob: and data: as words, and javascript:",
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
            "https://", "http:\\/\\/", "https:\\u002F\\u002F", "//", "mqtt://", "data:,", "data:text/html,",
            "data:text/html; charset=utf-8,", "javascript:", "javascript: ", "blob:", "about:", "u:p@", "u%3Ap@", "@",
            ":", "/", "\\/", "\\", "\\\"", "\"", "'", "?", "#", "=", "&", ";", ";jsessionid=", "\\u0026", " ", "\n",
            "\t", "(", ")", "<", ">", "{", "}", "x", "ab", "9", "%20", ".", "-", "é", "😀", "\x1b[0m", "\x1b[2m",
            "\x1b", "[", "]",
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
        // file!(): `src\logging.rs` on Windows.
        assert!(out.contains(&format!(" tinker::logging::tests: {}:", file!())), "{out}");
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
    fn debug_asks_for_tinker_s_debug_lines_unless_rust_log_decides() {
        assert_eq!(directives(None, false), None);
        assert_eq!(directives(None, true).as_deref(), Some(DEBUG_FILTER));
        assert_eq!(directives(Some("  ".to_string()), true).as_deref(), Some(DEBUG_FILTER));
        assert_eq!(directives(Some("tinker=trace".to_string()), true).as_deref(), Some("tinker=trace"));
        let out = capture_logs(Some(DEBUG_FILTER), log_one_of_each);
        assert!(out.contains("tinker-debug") && out.contains("wry-warn") && !out.contains("wry-info"), "{out}");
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
    fn a_panic_is_a_line_redacted_and_counted() {
        let sink = Redacting::capped(Captured::default(), MB);
        let message = "called `Result::unwrap()` on an `Err` value: \"no tab for https://u:pw@x.test/?t=hunter2\"";
        let line = panic_line(Some("main"), Some(Location::caller()), Some(message), &Backtrace::disabled());
        write_line(&sink, Level::ERROR, &line);
        let out = sink.sink.text();
        assert!(out.contains(" ERROR ThreadId(") && out.contains(&format!(" tinker::panic: {}:", file!())), "{out}");
        // The quote closes a string the URL didn't open, so the query takes the rest.
        assert!(
            out.ends_with(": thread 'main' panicked: called `Result::unwrap()` on an `Err` value: \"no tab for https://x.test/?t\n"),
            "{out}"
        );
        assert_eq!(sink.budget.written.load(Ordering::Relaxed), out.len() as u64);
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
