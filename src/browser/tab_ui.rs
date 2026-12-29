use tao::window::Window;
use std::sync::mpsc::Sender;
use wry::dpi::{LogicalPosition, LogicalSize};
use wry::{WebView, WebViewBuilder};
use std::sync::{Arc, Mutex};
use tracing::{debug, error};

/// Height of the top chrome (address bar + tab strip), in logical points
/// (CSS px at the page's zoom). The content view sits directly below it.
pub const CHROME_HEIGHT: u32 = 76;

static KIOSK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Kiosk mode (a wall monitor): no chrome, the page fills the window.
pub fn set_kiosk(on: bool) {
    KIOSK.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub fn is_kiosk() -> bool {
    KIOSK.load(std::sync::atomic::Ordering::Relaxed)
}

/// Bounds for the chrome and content webviews.
pub fn chrome_and_content_bounds(window: &Window) -> (wry::Rect, wry::Rect) {
    let size = window.inner_size().to_logical::<f64>(window.scale_factor());
    let chrome = if is_kiosk() { 0.0 } else { CHROME_HEIGHT as f64 };
    layout(size.width, size.height, chrome)
}

/// Lay the window out in logical points. wry converts them for each webview at
/// its own scale factor: points for macOS (NSView frame) and GTK, physical
/// pixels for WebView2, so the chrome scales with the page everywhere.
fn layout(width: f64, height: f64, chrome: f64) -> (wry::Rect, wry::Rect) {
    let rect = |y: f64, h: f64| wry::Rect {
        position: LogicalPosition::new(0.0, y).into(),
        size: LogicalSize::new(width, h.max(0.0)).into(),
    };
    (rect(0.0, chrome.min(height)), rect(chrome, height - chrome))
}

#[derive(Clone)]
pub struct TabBar {
    webview: Arc<Mutex<WebView>>,
    cmd_tx: Sender<TabCommand>,
}

impl TabBar {
    pub fn new(window: &Arc<Window>, cmd_tx: Sender<TabCommand>) -> Result<Self, String> {
        debug!("Creating new TabBar");
        
        // build_as_child so with_bounds/set_bounds take effect (a plain build()
        // fills the whole window and ignores bounds).
        let webview = WebViewBuilder::new()
            .with_bounds(chrome_and_content_bounds(window).0)
            .with_visible(true)
            // Inspect the chrome itself (tab_bar.js) like any page.
            .with_devtools(true)
            .with_ipc_handler({
                let cmd_tx = cmd_tx.clone();
                let window = window.clone();
                move |request: wry::http::Request<String>| {
                    let msg = request.body();
                    // Window moves happen right here, while AppKit is still
                    // handling the mouse-down that asked for them; drag_window
                    // works from that event and goes stale if queued.
                    match serde_json::from_str::<serde_json::Value>(msg).ok()
                        .and_then(|v| v["type"].as_str().map(str::to_string)).as_deref()
                    {
                        Some("dragWindow") => {
                            let _ = window.drag_window();
                            return;
                        }
                        Some("zoomWindow") => {
                            window.set_maximized(!window.is_maximized());
                            return;
                        }
                        _ => {}
                    }
                    match serde_json::from_str::<TabCommand>(msg) {
                        Ok(cmd) => {
                            if let Err(e) = cmd_tx.send(cmd) {
                                error!("Failed to forward tab command: {}", e);
                            }
                        }
                        Err(e) => error!("Failed to parse tab command '{}': {}", msg, e),
                    }
                }
            })
            .with_initialization_script(include_str!("../templates/tab_bar.js"))
            .with_html(include_str!("../templates/tab_bar.html"))
            .build_as_child(window.as_ref())
            .map_err(|e| format!("Failed to build tab bar WebView: {}", e))?;

        debug!("TabBar WebView created successfully");
        
        Ok(TabBar {
            webview: Arc::new(Mutex::new(webview)),
            cmd_tx,
        })
    }

    /// Run a script in the chrome page.
    pub fn evaluate(&self, script: &str) -> Result<(), String> {
        let view = self.webview.lock().map_err(|_| "Failed to lock the chrome".to_string())?;
        view.evaluate_script(script).map_err(|e| format!("evaluate_script failed: {}", e))
    }

    /// The chrome's own webview, for screenshots that include it.
    pub(crate) fn webview(&self) -> Arc<Mutex<WebView>> {
        self.webview.clone()
    }

    /// Queue a tab command for the UI thread, as if the chrome had sent it.
    pub fn send(&self, cmd: TabCommand) {
        if let Err(e) = self.cmd_tx.send(cmd) {
            error!("Failed to queue tab command: {}", e);
        }
    }

    /// Put tab `id` on the strip; a tab in a jar wears the jar's name and colour.
    pub fn add_tab(&self, id: u32, title: &str, url: &str, jar: Option<&str>) {
        if let Ok(webview) = self.webview.lock() {
            let jar = jar.map(|name| serde_json::json!({ "name": name, "colour": super::cookies::jar_colour(name) }));
            // JS signature is createTab(id, url, title, jar); JSON quotes them.
            let _ = webview.evaluate_script(&format!(
                "createTab({}, {}, {}, {});",
                id,
                serde_json::Value::from(url),
                serde_json::Value::from(title),
                jar.unwrap_or(serde_json::Value::Null),
            ));
        }
    }

    /// Tab `id`'s jar changed its name (or the tab left its jar).
    pub fn set_tab_jar(&self, id: u32, jar: Option<&str>) {
        if let Ok(webview) = self.webview.lock() {
            let jar = jar.map(|name| serde_json::json!({ "name": name, "colour": super::cookies::jar_colour(name) }));
            let _ = webview.evaluate_script(&format!("setTabJar({}, {});", id, jar.unwrap_or(serde_json::Value::Null)));
        }
    }

    pub fn remove_tab(&self, id: u32) {
        if let Ok(webview) = self.webview.lock() {
            let _ = webview.evaluate_script(&format!("removeTab({});", id));
        }
    }

    pub fn set_active_tab(&self, id: u32) {
        if let Ok(webview) = self.webview.lock() {
            let _ = webview.evaluate_script(&format!("setActiveTab({});", id));
        }
    }

    pub fn update_bounds(&self, window: &Window) {
        if let Ok(view) = self.webview.lock() {
            let _ = view.set_bounds(chrome_and_content_bounds(window).0);
            let _ = view.set_visible(!is_kiosk());
        }
    }

    /// Repaint the chrome in a madnessinteractive.cc color scheme. Scripts sent
    /// before the chrome page has loaded are queued by wry, so this is safe
    /// right after creation.
    pub fn apply_theme(&self, theme: &super::theme::ChromeTheme) {
        if let (Ok(view), Ok(json)) = (self.webview.lock(), serde_json::to_string(theme)) {
            let _ = view.evaluate_script(&format!("applyTheme({});", json));
        }
    }

    /// Unified title bar on/off: leave `clearance` points free at the left of
    /// the address row for the traffic lights, and let the empty chrome drag
    /// the window.
    pub fn set_unified(&self, on: bool, clearance: f64) {
        if let Ok(view) = self.webview.lock() {
            let _ = view.evaluate_script(&format!("setUnifiedTitlebar({}, {:.0});", on, clearance));
        }
    }

    /// Update the address-bar URL field (unless the user is editing it).
    pub fn update_address_bar(&self, url: &str) {
        if let Ok(view) = self.webview.lock() {
            let _ = view.evaluate_script(&format!(
                "updateAddressBar('{}');", url.replace('\'', "\\'")
            ));
        }
    }

    /// Give the chrome keyboard focus with the address bar's text selected,
    /// ready to type over (Cmd+L).
    pub fn focus_address_bar(&self) {
        if let Ok(view) = self.webview.lock() {
            if let Err(e) = view.focus() {
                error!("Failed to focus the chrome: {}", e);
            }
            let _ = view.evaluate_script("focusAddressBar();");
        }
    }

    pub fn update_tab_url(&self, id: usize, url: &str) {
        if let Ok(view) = self.webview.lock() {
            // JS signature is updateTabUrl(id, url).
            if let Err(e) = view.evaluate_script(&format!(
                "updateTabUrl({}, '{}');", id, url.replace('\'', "\\'")
            )) {
                error!("Failed to update tab URL: {}", e);
            }
        }
    }

    pub fn update_tab_title(&self, id: usize, title: &str) {
        if let Ok(view) = self.webview.lock() {
            // JS signature is updateTabTitle(id, title).
            if let Err(e) = view.evaluate_script(&format!(
                "updateTabTitle({}, '{}');", id, title.replace('\'', "\\'")
            )) {
                error!("Failed to update tab title: {}", e);
            }
        }
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TabCommand {
    /// A new tab on `url` (empty: the control center), in cookie jar `jar`
    /// (none: the window's).
    Create { url: String, #[serde(default)] jar: Option<String> },
    Close { id: usize },
    /// Close whichever tab is showing (the menu's Close Tab).
    CloseActive,
    Switch { id: usize },
    /// Show the tab at this position in the strip (Cmd+1..9).
    SelectIndex { index: usize },
    UpdateUrl { id: usize, url: String },
    UpdateTitle { id: usize, title: String },
    Navigate { url: String },
    Back,
    Forward,
    Reload,
    /// The gear: show the control center's Settings card.
    OpenSettings,
    /// Cookies & Site Data (tinker://newtab/cookies).
    OpenCookies,
    /// Put the cursor in the address bar, its text selected (Cmd+L).
    FocusAddress,
    /// Open the most recently closed tab again.
    ReopenClosed,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    /// Open or close the Web Inspector for the active tab.
    ToggleDevTools,
    /// Right-click on tab `id` at (x, y) in the chrome: the tab's menu.
    TabMenu { id: usize, x: f64, y: f64 },
    /// A script run in the chrome (ExecuteChromeJavaScript) reporting back.
    #[serde(rename = "jsResult")]
    JsResult { id: u64, ok: bool, #[serde(default)] result: serde_json::Value, #[serde(default)] error: Option<String> },
}

/// Page zoom levels, Chrome's: zoom in and out step through these.
pub const ZOOM_LEVELS: &[f64] = &[0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 4.0, 5.0];

/// The next zoom level from `current`, one step `in` (larger) or out. A level
/// between steps moves to the nearest step in that direction; the ends stay.
pub fn zoom_step(current: f64, zoom_in: bool) -> f64 {
    const EPSILON: f64 = 0.001;
    let next = if zoom_in {
        ZOOM_LEVELS.iter().copied().find(|&level| level > current + EPSILON)
    } else {
        ZOOM_LEVELS.iter().rev().copied().find(|&level| level < current - EPSILON)
    };
    next.unwrap_or(current)
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    /// (x, y, width, height) in logical points.
    fn dims(r: wry::Rect) -> (f64, f64, f64, f64) {
        let p = r.position.to_logical::<f64>(1.0);
        let s = r.size.to_logical::<f64>(1.0);
        (p.x, p.y, s.width, s.height)
    }

    #[test]
    fn lays_out_in_points() {
        // An 800x600 pt window (1600x1200 physical on a 2x Mac).
        let (chrome, content) = layout(800.0, 600.0, CHROME_HEIGHT as f64);
        assert_eq!(dims(chrome), (0.0, 0.0, 800.0, 76.0));
        assert_eq!(dims(content), (0.0, 76.0, 800.0, 524.0));
    }

    #[test]
    fn webview2_gets_pixels_at_its_scale() {
        // 150% scaling: wry converts to physical pixels for WebView2, so the
        // chrome scales with the page instead of being clipped.
        let (chrome, content) = layout(1000.0, 600.0, CHROME_HEIGHT as f64);
        let px = |r: wry::Rect| {
            let s = r.size.to_physical::<u32>(1.5);
            (r.position.to_physical::<i32>(1.5).y, s.width, s.height)
        };
        assert_eq!(px(chrome), (0, 1500, 114));
        assert_eq!(px(content), (114, 1500, 786));
    }

    #[test]
    fn kiosk_gives_the_page_the_whole_window() {
        let (chrome, content) = layout(1920.0, 1080.0, 0.0);
        assert_eq!(dims(chrome).3, 0.0);
        assert_eq!(dims(content), (0.0, 0.0, 1920.0, 1080.0));
    }

    #[test]
    fn window_shorter_than_chrome_gives_empty_content() {
        let (chrome, content) = layout(200.0, 50.0, CHROME_HEIGHT as f64);
        assert_eq!(dims(chrome), (0.0, 0.0, 200.0, 50.0));
        assert_eq!(dims(content).3, 0.0);
    }
}

#[cfg(test)]
mod zoom_tests {
    use super::*;

    #[test]
    fn steps_through_the_levels() {
        assert_eq!(zoom_step(1.0, true), 1.1);
        assert_eq!(zoom_step(1.0, false), 0.9);
        assert_eq!(zoom_step(0.67, true), 0.75);
    }

    #[test]
    fn between_levels_moves_to_the_nearest_step() {
        assert_eq!(zoom_step(1.05, true), 1.1);
        assert_eq!(zoom_step(1.05, false), 1.0);
    }

    #[test]
    fn stops_at_the_ends() {
        assert_eq!(zoom_step(5.0, true), 5.0);
        assert_eq!(zoom_step(0.25, false), 0.25);
    }
}
