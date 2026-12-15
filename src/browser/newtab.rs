//! The new-tab page: a themed "workshop control center" served by Tinker
//! itself at tinker://newtab/ (http://tinker.newtab/ on Windows, where wry
//! maps custom schemes onto http). Rendered per request from the engine's
//! live state: theme, settings, status and recent pages.

use std::borrow::Cow;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use wry::http::{header::CONTENT_TYPE, Request, Response};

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

const TEMPLATE: &str = include_str!("../templates/newtab.html");
const RECENT_LIMIT: usize = 8;

pub fn is_newtab_url(url: &str) -> bool {
    url.starts_with("tinker://newtab") || url.starts_with("http://tinker.newtab")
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
}

impl PageState {
    /// Call once the engine's API port and broker are known (before `run`).
    pub fn new(engine: &BrowserEngine) -> Self {
        Self {
            chrome_theme: engine.chrome_theme.clone(),
            settings: engine.settings.clone(),
            shortcuts: engine.shortcuts.clone(),
            tabs: engine.tabs.clone(),
            api_port: engine.api_port,
            broker_url: engine.broker_url.clone(),
        }
    }
}

/// Serve a tinker:// request.
pub fn handle(state: &PageState, request: &Request<Vec<u8>>) -> Response<Cow<'static, [u8]>> {
    let (status, content_type, body): (u16, &str, Cow<'static, [u8]>) = match request.uri().path() {
        "" | "/" => (200, "text/html; charset=utf-8", Cow::Owned(render(state).into_bytes())),
        "/icon.png" => (200, "image/png", Cow::Borrowed(super::app_icon::ICON_PNG)),
        _ => (404, "text/plain; charset=utf-8", Cow::Borrowed(b"not found".as_slice())),
    };
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, content_type)
        .body(body)
        .unwrap_or_else(|_| Response::new(Cow::Borrowed(b"".as_slice())))
}

fn render(state: &PageState) -> String {
    // A JS literal inside <script>: "</" must not be able to close it early.
    let data = serde_json::to_string(&page_data(state))
        .unwrap_or_else(|_| "null".to_string())
        .replace("</", "<\\/");
    TEMPLATE.replacen("/*TINKER_DATA*/null", &data, 1)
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
    let session = super::session::default_session_path();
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
        "session_path": tilde(&session.to_string_lossy()),
        "config_dir": tilde(&session.parent().map(|p| p.to_string_lossy().to_string()).unwrap_or_default()),
        "platform": std::env::consts::OS,
    })
}

/// Pages worth going back to: each tab's current page, then its history
/// newest first, without repeats, Tinker's own pages or blanks.
fn recent_pages(tabs: &[&Tab]) -> Vec<Value> {
    let mut seen = std::collections::HashSet::new();
    let mut pages = Vec::new();
    for tab in tabs {
        let current = std::iter::once((tab.url.as_str(), tab.title.as_str()));
        let history = tab.history.iter().rev().map(|url| (url.as_str(), if *url == tab.url { tab.title.as_str() } else { "" }));
        for (url, title) in current.chain(history) {
            if url.is_empty() || url == "about:blank" || is_newtab_url(url) || !seen.insert(url.to_string()) {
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
        handle(&PageState::new(engine), &Request::builder().uri(uri).body(Vec::new()).unwrap())
    }

    #[test]
    fn newtab_urls() {
        assert!(is_newtab_url(NEWTAB_URL));
        assert!(is_newtab_url(SETTINGS_URL));
        assert!(SETTINGS_URL.starts_with(NEWTAB_URL));
        assert!(is_newtab_url("tinker://newtab"));
        assert!(is_newtab_url("http://tinker.newtab/"));
        assert!(!is_newtab_url("https://madnessinteractive.cc/"));
        assert!(!is_newtab_url("about:blank"));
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
    fn page_titles_cannot_break_out_of_the_script() {
        let engine = engine_with_pages(&[("https://evil.example/", "</script><script>alert(1)</script>")]);
        let html = String::from_utf8_lossy(get(&engine, "tinker://newtab/").body()).to_string();
        assert!(!html.contains("</script><script>alert(1)"));
        assert!(html.contains("<\\/script><script>alert(1)<\\/script>"));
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
