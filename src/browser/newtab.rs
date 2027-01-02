//! The new-tab page: a themed "workshop control center" served by Tinker
//! itself at tinker://newtab/ (http://tinker.newtab/ on Windows, where wry
//! maps custom schemes onto http). Rendered per request from the engine's
//! live state: theme, settings, status and recent pages.

use std::borrow::Cow;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use wry::http::{header::CONTENT_TYPE, Request, Response};

use super::js;
use super::settings::Settings;
use super::tabs::{Tab, TabManager};
use super::theme::ChromeTheme;
use super::BrowserEngine;

/// Custom URL scheme registered with wry for Tinker's own pages.
pub const SCHEME: &str = "tinker";

#[cfg(not(windows))]
pub const NEWTAB_URL: &str = "tinker://newtab/";
#[cfg(windows)]
pub const NEWTAB_URL: &str = "http://tinker.newtab/";

/// The control center scrolled to its Settings card (the toolbar gear).
#[cfg(not(windows))]
pub const SETTINGS_URL: &str = "tinker://newtab/#settings";
#[cfg(windows)]
pub const SETTINGS_URL: &str = "http://tinker.newtab/#settings";

/// Cookies and site data: the jar, its rules and snapshots.
#[cfg(not(windows))]
pub const COOKIES_URL: &str = "tinker://newtab/cookies";
#[cfg(windows)]
pub const COOKIES_URL: &str = "http://tinker.newtab/cookies";

/// Where Tinker's pages live, as their own scripts see `location`.
#[cfg(not(windows))]
pub const NEWTAB_ORIGIN: &str = "tinker://newtab";
#[cfg(windows)]
pub const NEWTAB_ORIGIN: &str = "http://tinker.newtab";

/// The control center at its Jars card, ready to open `url` in a new jar.
pub fn jars_url(url: &str) -> String {
    let encoded: String = url::form_urlencoded::byte_serialize(url.as_bytes()).collect();
    format!("{}#jars={}", NEWTAB_URL, encoded)
}

const TEMPLATE: &str = include_str!("../templates/newtab.html");
const COOKIES_TEMPLATE: &str = include_str!("../templates/cookies.html");
const RECENT_LIMIT: usize = 8;

/// One of Tinker's own pages, which alone may change settings and cookies. Parsed, not matched
/// as a prefix: `http://tinker.newtab.evil.example/` and `http://tinker.newtab@evil.example/`
/// are anyone's.
pub fn is_newtab_url(url: &str) -> bool {
    own_page(url).is_some()
}

/// Anything Tinker serves itself: its pages and its compare runs' files.
pub fn is_tinker_url(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|url| {
        url.scheme() == SCHEME || (cfg!(windows) && url.scheme() == "http" && matches!(url.host_str(), Some("tinker.newtab" | "tinker.runs")))
    })
}

/// The cookies page, whatever its query or fragment.
pub fn is_cookies_url(url: &str) -> bool {
    own_page(url).is_some_and(|page| page.path() == "/cookies" || page.path().starts_with("/cookies/"))
}

/// `url` parsed, if it's one of Tinker's pages: tinker://newtab/, or on Windows
/// http://tinker.newtab/, as WebView2 serves custom schemes. Elsewhere that one is an ordinary
/// http URL, whatever answers for the name.
fn own_page(url: &str) -> Option<url::Url> {
    let page = url::Url::parse(url).ok()?;
    let host = match page.scheme() {
        "tinker" => "newtab",
        "http" if cfg!(windows) => "tinker.newtab",
        _ => return None,
    };
    (page.host_str() == Some(host) && page.username().is_empty() && page.password().is_none()).then_some(page)
}

/// The engine state the page shows, shared with it. wry requires protocol
/// handlers to be `Send + Sync`, which the engine (it owns the webviews) isn't.
#[derive(Clone)]
pub struct PageState {
    chrome_theme: Arc<Mutex<Option<ChromeTheme>>>,
    settings: Arc<Mutex<Settings>>,
    shortcuts: Arc<Mutex<super::keymap::Shortcuts>>,
    tabs: Arc<Mutex<TabManager>>,
    api_port: Option<u16>,
    broker_url: Option<String>,
    profile: super::cookies::Profile,
    /// Where this run saves its tabs: a profile's own file, or none at all.
    session_path: Option<std::path::PathBuf>,
    throwaway: Arc<Mutex<super::jars::Throwaway>>,
    /// The tab whose view this serves.
    tab: usize,
    page_tokens: Arc<Mutex<std::collections::HashMap<usize, Vec<String>>>>,
}

/// Tokens kept per tab: a page back from the back/forward cache still has its own.
const PAGE_TOKENS_KEPT: usize = 8;

impl PageState {
    /// For tab `tab`'s view. Call once the engine's API port and broker are known (before `run`).
    pub fn new(engine: &BrowserEngine, tab: usize) -> Self {
        Self {
            chrome_theme: engine.chrome_theme.clone(),
            settings: engine.settings.clone(),
            shortcuts: engine.shortcuts.clone(),
            tabs: engine.tabs.clone(),
            api_port: engine.api_port,
            broker_url: engine.broker_url.clone(),
            profile: engine.profile.clone(),
            session_path: engine.session_path.clone(),
            throwaway: engine.throwaway.clone(),
            tab,
            page_tokens: engine.page_tokens.clone(),
        }
    }

    /// A new token for a page served in this tab, which it sends with what only Tinker's pages
    /// may ask for.
    fn page_token(&self) -> String {
        let token = js::unguessable();
        if let Ok(mut tokens) = self.page_tokens.lock() {
            let served = tokens.entry(self.tab).or_default();
            served.push(token.clone());
            if served.len() > PAGE_TOKENS_KEPT {
                served.remove(0);
            }
        }
        token
    }
}

/// A compare run's report page.
pub fn runs_url(id: &str) -> String {
    #[cfg(not(windows))]
    return format!("tinker://runs/{id}/report.html");
    #[cfg(windows)]
    return format!("http://tinker.runs/{id}/report.html");
}

/// Serve a tinker:// request: compare runs' files from a thread (they're
/// files, some large), the rest at once.
pub fn respond(state: &PageState, request: Request<Vec<u8>>, responder: wry::RequestAsyncResponder) {
    if matches!(request.uri().host(), Some("runs" | "tinker.runs")) {
        let path = request.uri().path().to_string();
        let (settings, profile) = (state.settings.clone(), state.profile.clone());
        std::thread::spawn(move || responder.respond(serve_run(&super::compare::store::runs_dir(), &settings, &profile, &path)));
        return;
    }
    responder.respond(handle(state, &request));
}

/// A file of a run this profile may see (its own, or any for an admin), or
/// 404 alike for what isn't there and what isn't its to see.
fn serve_run(root: &std::path::Path, settings: &Mutex<Settings>, profile: &super::cookies::Profile, path: &str) -> Response<Cow<'static, [u8]>> {
    use super::compare::{model::RunManifest, store};
    // `<id>/<file>`: the URI's path less its leading slash.
    let path = path.strip_prefix('/').unwrap_or(path);
    let found = store::resolve_served_path(root, path).and_then(|(file, mime)| {
        let id = path.split('/').next()?;
        let manifest: RunManifest = serde_json::from_slice(&std::fs::read(root.join(id).join("run.json")).ok()?).ok()?;
        let admin = settings.lock().is_ok_and(|s| s.cookies.is_admin(profile));
        if !admin && manifest.profile != profile.label() {
            return None;
        }
        Some((std::fs::read(file).ok()?, mime))
    });
    let (status, mime, body) = match found {
        Some((bytes, mime)) => (200, mime, Cow::Owned(bytes)),
        None => (404, "text/plain; charset=utf-8", Cow::Borrowed(b"not found".as_slice())),
    };
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, mime)
        // Reports are static: no scripts, nothing from elsewhere.
        .header("Content-Security-Policy", "default-src 'none'; img-src 'self'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'")
        .header("X-Content-Type-Options", "nosniff")
        .header("Cache-Control", "no-store")
        .body(body)
        .unwrap_or_else(|_| Response::new(Cow::Borrowed(b"".as_slice())))
}

/// Serve a tinker:// request.
pub fn handle(state: &PageState, request: &Request<Vec<u8>>) -> Response<Cow<'static, [u8]>> {
    let nonce = js::unguessable();
    let (status, content_type, body): (u16, &str, Cow<'static, [u8]>) = match request.uri().path() {
        "" | "/" => (200, "text/html; charset=utf-8", Cow::Owned(render(state, &nonce, &state.page_token()).into_bytes())),
        "/cookies" | "/cookies/" => (200, "text/html; charset=utf-8", Cow::Owned(render_cookies(state, &nonce, &state.page_token()).into_bytes())),
        "/icon.png" => (200, "image/png", Cow::Borrowed(super::app_icon::ICON_PNG)),
        _ => (404, "text/plain; charset=utf-8", Cow::Borrowed(b"not found".as_slice())),
    };
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, content_type)
        .header("Content-Security-Policy", page_csp(&nonce))
        .header("X-Frame-Options", "DENY")
        .body(body)
        .unwrap_or_else(|_| Response::new(Cow::Borrowed(b"".as_slice())))
}

/// What Tinker's pages may do. Their own script runs (it carries the response's nonce), and
/// eval for agents' scripts (tinker ctl js); nothing else does: no `javascript:` link, no
/// handler in markup, no fetch to send what's on the page anywhere, and no web page framing one.
pub(super) fn page_csp(nonce: &str) -> String {
    format!("script-src 'nonce-{nonce}' 'unsafe-eval'; object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'; connect-src 'none'")
}

/// The control center, with `token` (PageState::page_token) for its requests.
fn render(state: &PageState, nonce: &str, token: &str) -> String {
    let mut data = page_data(state);
    data["token"] = json!(token);
    TEMPLATE.replacen("TINKER_NONCE", nonce, 1).replacen("/*TINKER_DATA*/null", &js::literal(&data), 1)
}

/// The cookies page, with `token` for its requests. Its cookies come over IPC once it's up
/// (cookies.rs).
fn render_cookies(state: &PageState, nonce: &str, token: &str) -> String {
    let theme = state.chrome_theme.try_lock().ok().and_then(|t| t.clone());
    let data = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "theme": theme,
        "profile": state.profile.to_json(),
        "available": cfg!(target_os = "macos"),
        "unavailable": super::cookies::UNAVAILABLE,
        "snapshot_dir": tilde(&super::cookies::default_snapshot_dir().to_string_lossy()),
        "platform": std::env::consts::OS,
        "token": token,
    });
    COOKIES_TEMPLATE.replacen("TINKER_NONCE", nonce, 1).replacen("/*TINKER_DATA*/null", &js::literal(&data), 1)
}

/// The data Tinker put into a page it served: the rest of the `const TINKER = …;` line. A JSON
/// literal never holds a raw newline, so the line's end is the data's, whichever ending the
/// template was checked out with (CRLF on Windows runners).
#[cfg(test)]
pub(crate) fn data_island(html: &str) -> &str {
    let rest = html.split("const TINKER = ").nth(1).expect("the page carries its data");
    let line = rest.split('\n').next().unwrap_or(rest);
    line.trim_end_matches('\r').strip_suffix(';').expect("the data line ends with ;")
}

fn page_data(engine: &PageState) -> Value {
    // try_lock throughout: this runs inside a WebKit callback on the UI thread,
    // and a page that renders with less data beats a stalled UI.
    let theme = engine.chrome_theme.try_lock().ok().and_then(|t| t.clone());
    let settings = engine.settings.try_lock().map(|s| s.clone()).unwrap_or_default();
    let shortcuts = engine.shortcuts.try_lock().map(|s| s.to_json()).unwrap_or(Value::Null);
    let (tab_count, recent) = engine
        .tabs
        .try_lock()
        .map(|tabs| {
            let mut all = tabs.get_all_tabs();
            all.sort_by_key(|t| t.id);
            (all.len(), recent_pages(&all))
        })
        .unwrap_or((0, Vec::new()));
    // Settings and keybindings live in ~/.tinker whatever the profile.
    let config_dir = super::session::default_session_path();
    let session_path = match (&engine.session_path, engine.profile.ephemeral) {
        (Some(path), _) => tilde(&path.to_string_lossy()),
        (None, true) => "not saved (--ephemeral)".to_string(),
        (None, false) => "not saved".to_string(),
    };
    let palettes: Vec<Value> = madness_themes::palettes()
        .iter()
        .map(|p| json!({ "id": p.id, "name": p.name, "mode": p.mode }))
        .collect();
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "theme": theme,
        "settings": settings,
        "palettes": palettes,
        "shortcuts": shortcuts,
        "api": engine.api_port.map(|port| format!("http://127.0.0.1:{}", port)),
        "mqtt": engine.broker_url,
        "tabs": tab_count,
        "recent": recent,
        "session_path": session_path,
        "config_dir": tilde(&config_dir.parent().map(|p| p.to_string_lossy().to_string()).unwrap_or_default()),
        "platform": std::env::consts::OS,
        "jars": jars(engine),
        "jars_supported": super::cookies::profiles_supported(),
        "runs": recent_runs(engine, settings.cookies.is_admin(&engine.profile)),
    })
}

/// The newest compare runs this profile may see (its own; any for an admin).
fn recent_runs(engine: &PageState, admin: bool) -> Vec<Value> {
    let own = engine.profile.label();
    super::compare::store::list_runs_where(&super::compare::store::runs_dir(), 5, 200, |run| admin || run.summary.manifest.profile == own)
        .into_iter()
        .map(|run| {
            json!({
                "name": run.summary.manifest.name,
                "url": runs_url(&run.id),
                "started": run.summary.manifest.started,
                "state": run.summary.manifest.state,
                "steps": run.summary.steps.len(),
                "counts": run.summary.counts,
            })
        })
        .collect()
}

/// Jars to offer (jars::jar_list).
fn jars(engine: &PageState) -> Value {
    let open: Vec<String> = engine.tabs.try_lock()
        .map(|tabs| tabs.get_all_tabs().iter().filter_map(|t| t.jar.clone()).collect())
        .unwrap_or_default();
    let alive = engine.throwaway.try_lock().map(|t| t.names()).unwrap_or_default();
    Value::Array(super::jars::jar_list(open, alive, &engine.profile))
}

/// Pages worth going back to: each tab's current page, then its history
/// newest first, without repeats, Tinker's own pages or blanks. Web pages
/// only: each becomes a link in the control center, where a `javascript:`
/// one would run with the control center's say over the cookie jar.
fn recent_pages(tabs: &[&Tab]) -> Vec<Value> {
    let mut seen = std::collections::HashSet::new();
    let mut pages = Vec::new();
    for tab in tabs {
        let current = std::iter::once((tab.url.as_str(), tab.title.as_str()));
        let history = tab.history.iter().rev().map(|url| (url.as_str(), if *url == tab.url { tab.title.as_str() } else { "" }));
        for (url, title) in current.chain(history) {
            if !super::tab_ui::is_web_url(url) || is_newtab_url(url) || !seen.insert(url.to_string()) {
                continue;
            }
            pages.push(json!({ "url": url, "title": title }));
            if pages.len() == RECENT_LIMIT {
                return pages;
            }
        }
    }
    pages
}

fn tilde(path: &str) -> String {
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() && path.starts_with(&home) => format!("~{}", &path[home.len()..]),
        _ => path.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine_with_pages(pages: &[(&str, &str)]) -> BrowserEngine {
        let engine = BrowserEngine::new(false, None, None);
        {
            let mut tabs = engine.tabs.lock().unwrap();
            for (url, title) in pages {
                let id = tabs.create_tab(url.to_string());
                tabs.update_tab_title(id, title.to_string());
            }
        }
        engine
    }

    fn get(engine: &BrowserEngine, uri: &str) -> Response<Cow<'static, [u8]>> {
        handle(&PageState::new(engine, 0), &Request::builder().uri(uri).body(Vec::new()).unwrap())
    }

    #[test]
    fn serves_a_runs_files_to_its_own_profile_only() {
        use super::super::compare::model::{RunManifest, RunMode, RunState};
        use super::super::cookies::Profile;
        let root = std::env::temp_dir().join(format!("tinker-serve-run-{}", std::process::id()));
        let id = "20261231-120000-alice-0001";
        std::fs::create_dir_all(root.join(id).join("shots")).unwrap();
        let manifest = RunManifest {
            id: id.into(),
            name: "r".into(),
            started: String::new(),
            finished: None,
            tinker_version: String::new(),
            profile: "alice".into(),
            window: Default::default(),
            panes: Vec::new(),
            spec: None,
            baseline: None,
            mode: RunMode::Live,
            state: RunState::Finished,
        };
        std::fs::write(root.join(id).join("run.json"), serde_json::to_vec(&manifest).unwrap()).unwrap();
        std::fs::write(root.join(id).join("report.html"), b"<title>r</title>").unwrap();
        std::fs::write(root.join(id).join("shots").join("step-000-p1.png"), b"png").unwrap();
        let settings = Mutex::new(Settings::default());
        let alice = Profile::named("alice");
        let page = serve_run(&root, &settings, &alice, &format!("/{id}/report.html"));
        assert_eq!(page.status(), 200, "the URI's path, leading slash and all");
        assert_eq!(page.body().as_ref(), b"<title>r</title>");
        assert!(page.headers()["content-security-policy"].to_str().unwrap().contains("default-src 'none'"));
        assert_eq!(serve_run(&root, &settings, &alice, &format!("/{id}/shots/step-000-p1.png")).status(), 200);
        assert_eq!(serve_run(&root, &settings, &alice, &format!("/{id}/../{id}/report.html")).status(), 404);
        assert_eq!(serve_run(&root, &settings, &alice, &format!("/{id}/run.json/x")).status(), 404);
        assert_eq!(serve_run(&root, &settings, &Profile::named("bob"), &format!("/{id}/report.html")).status(), 404, "another profile's run");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn newtab_urls() {
        assert!(is_newtab_url(NEWTAB_URL));
        assert!(is_newtab_url(SETTINGS_URL));
        assert!(SETTINGS_URL.starts_with(NEWTAB_URL));
        assert!(is_newtab_url("tinker://newtab"));
        assert!(is_newtab_url("tinker://newtab/cookies?x=1#rules"));
        assert_eq!(is_newtab_url("http://tinker.newtab/"), cfg!(windows), "WebView2's spelling, Windows only");
        assert!(!is_newtab_url("https://madnessinteractive.cc/"));
        assert!(!is_newtab_url("about:blank"));
    }

    #[test]
    fn lookalikes_are_not_tinker_pages() {
        for url in [
            "http://tinker.newtab.evil.example/",
            "http://tinker.newtab@evil.example/steal",
            "http://user:pw@tinker.newtab/",
            "https://tinker.newtab/",
            "tinker://newtab.evil.example/",
            "tinker://newtab@evil.example/",
            "tinker://user:pw@newtab/",
            "tinker://newtabs/",
            "tinker:newtab",
            "https://evil.example/tinker://newtab/",
            "https://evil.example/?tinker://newtab/",
            "",
        ] {
            assert!(!is_newtab_url(url), "{url}");
            assert!(!is_cookies_url(&format!("{url}cookies")), "{url}cookies");
        }
    }

    #[test]
    fn serves_page_icon_and_404() {
        let engine = engine_with_pages(&[]);
        let page = get(&engine, "tinker://newtab/");
        assert_eq!(page.status(), 200);
        let html = String::from_utf8_lossy(page.body());
        assert!(html.contains("Workshop control center"));
        assert!(!html.contains("/*TINKER_DATA*/null"), "data was injected");

        let icon = get(&engine, "tinker://newtab/icon.png");
        assert_eq!(icon.status(), 200);
        assert_eq!(&icon.body()[1..4], b"PNG");

        assert_eq!(get(&engine, "tinker://newtab/../../etc/passwd").status(), 404);
    }

    #[test]
    fn serves_the_cookies_page() {
        let mut engine = engine_with_pages(&[]);
        engine.profile = crate::browser::cookies::Profile::named("agent-a");
        let page = get(&engine, "tinker://newtab/cookies");
        assert_eq!(page.status(), 200);
        let html = String::from_utf8_lossy(page.body());
        assert!(html.contains("Cookies &amp; site data"));
        assert!(!html.contains("/*TINKER_DATA*/null"), "data was injected");
        assert!(html.contains(r#""label":"agent-a""#));
        assert!(is_cookies_url(COOKIES_URL));
        assert!(is_cookies_url("tinker://newtab/cookies#rules"));
        assert!(!is_cookies_url("tinker://newtab/cookiesmonster"));
        assert_eq!(is_cookies_url("http://tinker.newtab/cookies#rules"), cfg!(windows), "the Windows spelling");
        assert!(!is_cookies_url("https://evil.example/tinker://newtab/cookies"));
        assert!(is_newtab_url(COOKIES_URL), "the cookies page counts as Tinker's own");
    }

    #[test]
    fn status_shows_where_this_run_saves_its_tabs() {
        let mut engine = engine_with_pages(&[]);
        engine.profile = crate::browser::cookies::Profile::named("wos31");
        engine.session_path = Some(std::path::PathBuf::from("/tmp/tinker-test/profiles/wos31/session.json"));
        let data = page_data(&PageState::new(&engine, 0));
        assert_eq!(data["session_path"], "/tmp/tinker-test/profiles/wos31/session.json");

        engine.profile = crate::browser::cookies::Profile::ephemeral();
        engine.session_path = None;
        assert_eq!(page_data(&PageState::new(&engine, 0))["session_path"], "not saved (--ephemeral)");
    }

    #[test]
    fn page_titles_cannot_break_out_of_the_script() {
        let hostile = ["</script><script>alert(1)</script>", "<!--<script>", "a\u{2028}b", "\\'); alert(1); //"];
        let pages: Vec<(String, &str)> = hostile.iter().enumerate().map(|(i, title)| (format!("https://evil{i}.example/"), *title)).collect();
        let pages: Vec<(&str, &str)> = pages.iter().map(|(url, title)| (url.as_str(), *title)).collect();
        let engine = engine_with_pages(&pages);
        let html = String::from_utf8_lossy(get(&engine, "tinker://newtab/").body()).to_string();
        // The template's own </script> is the only one, and no <!-- opens in the data.
        assert_eq!(html.matches("</script>").count(), 1, "{html}");
        let data = data_island(&html);
        assert!(!data.contains(['<', '>', '\u{2028}']), "{data}");
        let data: Value = serde_json::from_str(data).unwrap();
        let titles: Vec<&str> = data["recent"].as_array().unwrap().iter().map(|p| p["title"].as_str().unwrap()).collect();
        assert_eq!(titles, hostile, "each title as the page set it");
    }

    #[test]
    fn recent_links_only_web_pages() {
        let engine = engine_with_pages(&[
            ("javascript://madnessinteractive.cc/dashboard%0Aalert(1)", "Dashboard"),
            ("data:text/html,<script>alert(1)</script>", "x"),
            ("file:///etc/passwd", "x"),
            ("tinker://runs/x/report.html", "x"),
            ("https://madnessinteractive.cc/docs/", "Docs"),
            ("http://localhost:3000/", "Local"),
        ]);
        let tabs = engine.tabs.lock().unwrap();
        let mut all = tabs.get_all_tabs();
        all.sort_by_key(|t| t.id);
        let urls: Vec<String> = recent_pages(&all).iter().map(|p| p["url"].as_str().unwrap().to_string()).collect();
        assert_eq!(urls, vec!["https://madnessinteractive.cc/docs/", "http://localhost:3000/"]);
    }

    #[test]
    fn tinker_s_pages_run_only_their_own_script_and_cant_be_framed() {
        let engine = engine_with_pages(&[]);
        let csp = |page: &Response<Cow<'static, [u8]>>| page.headers()["content-security-policy"].to_str().unwrap().to_string();
        for uri in ["tinker://newtab/", "tinker://newtab/cookies"] {
            let page = get(&engine, uri);
            let policy = csp(&page);
            let nonce = policy.split("'nonce-").nth(1).and_then(|rest| rest.split('\'').next()).unwrap();
            assert_eq!(nonce.len(), 32, "{policy}");
            let html = String::from_utf8_lossy(page.body());
            assert_eq!(html.matches("<script").count(), 1, "{uri}");
            assert!(html.contains(&format!("<script nonce=\"{nonce}\">")), "{uri}");
            for part in ["frame-ancestors 'none'", "object-src 'none'", "base-uri 'none'", "connect-src 'none'"] {
                assert!(policy.contains(part), "{policy}");
            }
            assert!(!policy.contains("'unsafe-inline'"), "{policy}");
            assert_eq!(page.headers()["x-frame-options"], "DENY");
        }
        assert_ne!(csp(&get(&engine, "tinker://newtab/")), csp(&get(&engine, "tinker://newtab/")), "a fresh nonce each time");
    }

    #[test]
    fn each_page_served_carries_a_token_kept_for_its_tab() {
        let engine = engine_with_pages(&[]);
        let token_in = |page: Response<Cow<'static, [u8]>>| {
            let html = String::from_utf8_lossy(page.body()).to_string();
            let data: Value = serde_json::from_str(data_island(&html)).unwrap();
            data["token"].as_str().unwrap().to_string()
        };
        let serve = |tab: usize, uri: &str| token_in(handle(&PageState::new(&engine, tab), &Request::builder().uri(uri).body(Vec::new()).unwrap()));
        let (center, cookies, other) = (serve(3, "tinker://newtab/"), serve(3, "tinker://newtab/cookies"), serve(4, "tinker://newtab/"));
        assert_eq!(center.len(), 32);
        let kept = |tab: usize| engine.page_tokens.lock().unwrap().get(&tab).cloned().unwrap_or_default();
        assert_eq!((kept(3), kept(4)), (vec![center.clone(), cookies.clone()], vec![other.clone()]));
        assert!(center != cookies && center != other, "a fresh token for each page");
        // Not for the icon, and only the last few.
        let _ = handle(&PageState::new(&engine, 3), &Request::builder().uri("tinker://newtab/icon.png").body(Vec::new()).unwrap());
        assert_eq!(kept(3).len(), 2);
        for _ in 0..PAGE_TOKENS_KEPT {
            serve(3, "tinker://newtab/");
        }
        assert_eq!(kept(3).len(), PAGE_TOKENS_KEPT);
        assert!(!kept(3).contains(&center), "the oldest goes");
    }

    #[test]
    fn tinker_urls() {
        assert!(is_tinker_url("tinker://newtab/cookies"));
        assert!(is_tinker_url("tinker://runs/20261231-120000-alice-0001/report.html"));
        assert!(!is_tinker_url("https://tinker.newtab/"));
        assert!(!is_tinker_url("https://evil.example/tinker://newtab/"));
        assert_eq!(is_tinker_url("http://tinker.newtab/"), cfg!(windows), "WebView2's spelling, Windows only");
    }

    #[test]
    fn recent_skips_blanks_newtab_and_repeats() {
        let engine = engine_with_pages(&[
            ("https://madnessinteractive.cc/dashboard", "Dashboard"),
            (NEWTAB_URL, "New Tab"),
            ("about:blank", ""),
            ("https://madnessinteractive.cc/dashboard", "Dashboard again"),
            ("https://madnessinteractive.cc/docs/", "Docs"),
        ]);
        let tabs = engine.tabs.lock().unwrap();
        let mut all = tabs.get_all_tabs();
        all.sort_by_key(|t| t.id);
        let urls: Vec<String> = recent_pages(&all).iter().map(|p| p["url"].as_str().unwrap().to_string()).collect();
        assert_eq!(urls, vec!["https://madnessinteractive.cc/dashboard", "https://madnessinteractive.cc/docs/"]);
    }
}
