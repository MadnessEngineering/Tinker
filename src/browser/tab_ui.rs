use tao::window::Window;
use std::sync::mpsc::Sender;
use wry::dpi::{LogicalPosition, LogicalSize};
use wry::{WebView, WebViewBuilder};
use std::collections::{BTreeMap, HashMap};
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

/// Space between the panes of a split, in logical points. The window's
/// background shows through.
pub const PANE_GAP: f64 = 2.0;

/// Bounds for the `panes` panes of a split along `axis`, below the chrome.
pub fn split_bounds(window: &Window, panes: usize, axis: super::tabs::SplitAxis) -> Vec<wry::Rect> {
    let size = window.inner_size().to_logical::<f64>(window.scale_factor());
    let chrome = if is_kiosk() { 0.0 } else { CHROME_HEIGHT as f64 };
    pane_layout(size.width, size.height, chrome, panes, axis)
}

/// Split the content area (below `chrome`) into `panes` equal parts with
/// PANE_GAP between them. Rounded to whole points so neighbours meet the gap
/// exactly; the last pane takes what rounding leaves.
fn pane_layout(width: f64, height: f64, chrome: f64, panes: usize, axis: super::tabs::SplitAxis) -> Vec<wry::Rect> {
    use super::tabs::SplitAxis;
    let panes = panes.max(1);
    let top = chrome.min(height);
    let (along, across) = match axis {
        SplitAxis::Columns => (width, height - top),
        SplitAxis::Rows => (height - top, width),
    };
    let usable = (along - PANE_GAP * (panes - 1) as f64).max(0.0);
    let each = (usable / panes as f64).floor();
    (0..panes).map(|i| {
        let start = i as f64 * (each + PANE_GAP);
        let length = if i + 1 == panes { (along - start).max(0.0) } else { each };
        let (x, y, w, h) = match axis {
            SplitAxis::Columns => (start, top, length, across.max(0.0)),
            SplitAxis::Rows => (0.0, top + start, across, length),
        };
        wry::Rect { position: LogicalPosition::new(x, y).into(), size: LogicalSize::new(w, h).into() }
    }).collect()
}

/// One of Tinker's windows: the OS window and its chrome (address bar and
/// tab strip).
struct ChromeWindow {
    window: Arc<Window>,
    chrome: Arc<Mutex<WebView>>,
}

/// Every window's chrome, and which window each tab is in. Cloned into the
/// engine and its IPC handlers, so all of them see windows opened later. UI
/// thread only. Calls about a tab go to its window's chrome; calls about one
/// window take its key (the engine knows which is focused).
#[derive(Clone)]
pub struct TabBar {
    windows: Arc<Mutex<BTreeMap<usize, ChromeWindow>>>,
    tab_windows: Arc<Mutex<HashMap<u32, usize>>>,
    cmd_tx: Sender<TabCommand>,
}

impl TabBar {
    pub fn new(cmd_tx: Sender<TabCommand>) -> Self {
        TabBar { windows: Arc::default(), tab_windows: Arc::default(), cmd_tx }
    }

    /// Give window `key` its chrome.
    pub fn add_window(&self, key: usize, window: &Arc<Window>) -> Result<(), String> {
        debug!("Creating the chrome for window {}", key);

        // build_as_child so with_bounds/set_bounds take effect (a plain build()
        // fills the whole window and ignores bounds).
        let webview = WebViewBuilder::new()
            .with_bounds(chrome_and_content_bounds(window).0)
            .with_visible(!is_kiosk())
            // Inspect the chrome itself (tab_bar.js) like any page.
            .with_devtools(true)
            .with_ipc_handler({
                let cmd_tx = self.cmd_tx.clone();
                let window = window.clone();
                move |request: wry::http::Request<String>| {
                    let msg = request.body();
                    // Window moves happen right here, while AppKit is still
                    // handling the mouse-down that asked for them; drag_window
                    // works from that event and goes stale if queued.
                    let parsed = serde_json::from_str::<serde_json::Value>(msg).ok();
                    match parsed.as_ref().and_then(|v| v["type"].as_str()) {
                        // The chrome's solid colour, so the gaps between a
                        // split's panes wear it. Not a command: it mustn't
                        // focus this window (every chrome sends one).
                        Some("windowColour") => {
                            let rgb: Vec<u8> = parsed.as_ref()
                                .and_then(|v| v["rgb"].as_array())
                                .map(|a| a.iter().filter_map(|c| c.as_u64().map(|c| c.min(255) as u8)).collect())
                                .unwrap_or_default();
                            if let [r, g, b] = rgb[..] {
                                window.set_background_color(Some((r, g, b, 255)));
                            }
                            return;
                        }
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
                    match parse_tab_command(msg) {
                        Ok(cmd) => {
                            // A command from this window's chrome is about
                            // this window: its active tab, its address bar.
                            let _ = cmd_tx.send(TabCommand::FocusWindow { window: key });
                            if let Err(e) = cmd_tx.send(cmd) {
                                error!("Failed to forward tab command: {}", e);
                            }
                        }
                        Err(why) => error!("Failed to parse a tab command from window {}'s chrome ({})", key, why),
                    }
                }
            })
            .with_initialization_script(include_str!("../templates/tab_bar.js"))
            .with_html(include_str!("../templates/tab_bar.html"))
            .build_as_child(window.as_ref())
            .map_err(|e| format!("Failed to build tab bar WebView: {}", e))?;

        if let Ok(mut windows) = self.windows.lock() {
            windows.insert(key, ChromeWindow { window: window.clone(), chrome: Arc::new(Mutex::new(webview)) });
        }
        Ok(())
    }

    /// Window `key` is closing: forget it and its tabs. Answers the OS window,
    /// which closes when the last reference to it goes.
    pub fn remove_window(&self, key: usize) -> Option<Arc<Window>> {
        if let Ok(mut tabs) = self.tab_windows.lock() {
            tabs.retain(|_, w| *w != key);
        }
        self.windows.lock().ok()?.remove(&key).map(|w| w.window)
    }

    pub fn window(&self, key: usize) -> Option<Arc<Window>> {
        self.windows.lock().ok()?.get(&key).map(|w| w.window.clone())
    }

    /// Open windows' keys.
    pub fn window_keys(&self) -> Vec<usize> {
        self.windows.lock().map(|w| w.keys().copied().collect()).unwrap_or_default()
    }

    /// Which of ours an OS window is.
    pub fn key_for(&self, id: tao::window::WindowId) -> Option<usize> {
        self.windows.lock().ok()?.iter().find(|(_, w)| w.window.id() == id).map(|(key, _)| *key)
    }

    pub fn window_of_tab(&self, id: u32) -> Option<usize> {
        self.tab_windows.lock().ok()?.get(&id).copied()
    }

    fn chrome(&self, key: usize) -> Option<Arc<Mutex<WebView>>> {
        self.windows.lock().ok()?.get(&key).map(|w| w.chrome.clone())
    }

    fn chrome_for_tab(&self, id: u32) -> Option<Arc<Mutex<WebView>>> {
        self.window_of_tab(id).and_then(|key| self.chrome(key))
    }

    fn all_chromes(&self) -> Vec<Arc<Mutex<WebView>>> {
        self.windows.lock().map(|w| w.values().map(|w| w.chrome.clone()).collect()).unwrap_or_default()
    }

    fn eval(chrome: Option<Arc<Mutex<WebView>>>, script: &str) {
        if let Some(chrome) = chrome {
            if let Ok(view) = chrome.lock() {
                if let Err(e) = view.evaluate_script(script) {
                    error!("Chrome script failed: {}", e);
                }
            }
        }
    }

    /// Run a script in window `key`'s chrome.
    pub fn evaluate(&self, key: usize, script: &str) -> Result<(), String> {
        let chrome = self.chrome(key).ok_or_else(|| format!("No window {}", key))?;
        let view = chrome.lock().map_err(|_| "Failed to lock the chrome".to_string())?;
        view.evaluate_script(script).map_err(|e| format!("evaluate_script failed: {}", e))
    }

    /// Window `key`'s chrome webview, for screenshots that include it.
    pub(crate) fn webview(&self, key: usize) -> Option<Arc<Mutex<WebView>>> {
        self.chrome(key)
    }

    /// The chrome tab `id` is on (its right-click menu pops up there).
    pub(crate) fn webview_for_tab(&self, id: u32) -> Option<Arc<Mutex<WebView>>> {
        self.chrome_for_tab(id)
    }

    /// The UI thread's command queue, for threads that need to wake it (a
    /// compare run's timers and writer).
    pub fn commands(&self) -> Sender<TabCommand> {
        self.cmd_tx.clone()
    }

    /// Queue a tab command for the UI thread, as if the chrome had sent it.
    pub fn send(&self, cmd: TabCommand) {
        if let Err(e) = self.cmd_tx.send(cmd) {
            error!("Failed to queue tab command: {}", e);
        }
    }

    /// Put tab `id` on window `key`'s strip; a tab in a jar wears the jar's
    /// name and colour.
    pub fn add_tab(&self, key: usize, id: u32, title: &str, url: &str, jar: Option<&str>) {
        if let Ok(mut tabs) = self.tab_windows.lock() {
            tabs.insert(id, key);
        }
        let jar = jar.map(|name| serde_json::json!({ "name": name, "colour": super::cookies::jar_colour(name) }));
        // JS signature is createTab(id, url, title, jar); JSON quotes them.
        Self::eval(self.chrome(key), &format!(
            "createTab({}, {}, {}, {});",
            id,
            serde_json::Value::from(url),
            serde_json::Value::from(title),
            jar.unwrap_or(serde_json::Value::Null),
        ));
    }

    /// Tab `id`'s jar changed its name (or the tab left its jar).
    pub fn set_tab_jar(&self, id: u32, jar: Option<&str>) {
        let jar = jar.map(|name| serde_json::json!({ "name": name, "colour": super::cookies::jar_colour(name) }));
        Self::eval(self.chrome_for_tab(id), &format!("setTabJar({}, {});", id, jar.unwrap_or(serde_json::Value::Null)));
    }

    /// Take tab `id` off its strip.
    pub fn remove_tab(&self, id: u32) {
        Self::eval(self.chrome_for_tab(id), &format!("removeTab({});", id));
        if let Ok(mut tabs) = self.tab_windows.lock() {
            tabs.remove(&id);
        }
    }

    pub fn set_active_tab(&self, id: u32) {
        Self::eval(self.chrome_for_tab(id), &format!("setActiveTab({});", id));
    }

    /// Show window `key`'s split in its chrome: `state` is the JSON setSplit
    /// takes (null: no split).
    pub fn set_split(&self, key: usize, state: &serde_json::Value) {
        Self::eval(self.chrome(key), &format!("setSplit({});", state));
    }

    /// Something a mirroring follower couldn't follow, shown for a moment in
    /// window `key`'s toolbar.
    pub fn mirror_notice(&self, key: usize, text: &str) {
        Self::eval(self.chrome(key), &format!("mirrorNotice({});", serde_json::Value::from(text)));
    }

    /// Lay window `key`'s chrome out for its current size.
    pub fn update_bounds(&self, key: usize) {
        let Some((window, chrome)) = self.windows.lock().ok()
            .and_then(|w| w.get(&key).map(|w| (w.window.clone(), w.chrome.clone())))
        else {
            return;
        };
        if let Ok(view) = chrome.lock() {
            let _ = view.set_bounds(chrome_and_content_bounds(&window).0);
            let _ = view.set_visible(!is_kiosk());
        };
    }

    /// Repaint every window's chrome in a madnessinteractive.cc color scheme.
    /// Scripts sent before a chrome page has loaded are queued by wry, so this
    /// is safe right after creation.
    pub fn apply_theme(&self, theme: &super::theme::ChromeTheme) {
        if let Ok(json) = serde_json::to_string(theme) {
            for chrome in self.all_chromes() {
                Self::eval(Some(chrome), &format!("applyTheme({});", json));
            }
        }
    }

    /// The same, for one window (a new one).
    pub fn apply_theme_to(&self, key: usize, theme: &super::theme::ChromeTheme) {
        if let Ok(json) = serde_json::to_string(theme) {
            Self::eval(self.chrome(key), &format!("applyTheme({});", json));
        }
    }

    /// Unified title bar on/off in window `key`: leave `clearance` points free
    /// at the left of the address row for the traffic lights, and let the
    /// empty chrome drag the window.
    pub fn set_unified(&self, key: usize, on: bool, clearance: f64) {
        Self::eval(self.chrome(key), &format!("setUnifiedTitlebar({}, {:.0});", on, clearance));
    }

    /// Update the address bar of tab `id`'s window (unless the user is
    /// editing it) to `url`.
    pub fn update_address_bar(&self, id: usize, url: &str) {
        Self::eval(self.chrome_for_tab(id as u32), &format!("updateAddressBar('{}');", url.replace('\'', "\\'")));
    }

    /// Give window `key`'s chrome keyboard focus with the address bar's text
    /// selected, ready to type over (Cmd+L).
    pub fn focus_address_bar(&self, key: usize) {
        if let Some(chrome) = self.chrome(key) {
            if let Ok(view) = chrome.lock() {
                if let Err(e) = view.focus() {
                    error!("Failed to focus the chrome: {}", e);
                }
                let _ = view.evaluate_script("focusAddressBar();");
            }
        }
    }

    pub fn update_tab_url(&self, id: usize, url: &str) {
        // JS signature is updateTabUrl(id, url).
        Self::eval(self.chrome_for_tab(id as u32), &format!("updateTabUrl({}, '{}');", id, url.replace('\'', "\\'")));
    }

    pub fn update_tab_title(&self, id: usize, title: &str) {
        // JS signature is updateTabTitle(id, title).
        Self::eval(self.chrome_for_tab(id as u32), &format!("updateTabTitle({}, '{}');", id, title.replace('\'', "\\'")));
    }
}

/// A message from the chrome as a tab command, or what may be logged about one that isn't: its
/// size and where parsing stopped. Not its text, which can be typed address-bar text or a title,
/// nor serde's message, which quotes the value it choked on.
fn parse_tab_command(msg: &str) -> Result<TabCommand, String> {
    serde_json::from_str(msg).map_err(|e| format!("{} bytes, {:?} error at column {}", msg.len(), e.classify(), e.column()))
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
    /// The next command came from window `window`'s chrome: it's about that
    /// window. (Sent by the chrome's IPC handler, ahead of the command.)
    FocusWindow { window: usize },
    /// A new window, on the control center (Cmd+N).
    NewWindow,
    /// The next tab in the focused window, or the previous one (Ctrl+Tab,
    /// Ctrl+Shift+Tab; Cmd+Shift+] and [), round from the end to the start.
    NextTab,
    PreviousTab,
    /// Move tab `id` to window `window`, or to a new one (None). `at` places a
    /// new window: the screen point a tab was dragged out to.
    MoveToWindow { id: usize, #[serde(default)] window: Option<usize>, #[serde(default)] at: Option<(f64, f64)> },
    /// Show the focused window's active tab beside its neighbours: `count`
    /// panes (2 or 3; fewer than 2 ends the split), side by side or stacked
    /// (`rows`). Tabs are opened to fill it if the window has too few.
    SplitView { count: usize, #[serde(default)] rows: bool },
    /// Split the active tab with tab `id` (the tab menu): a split of two takes
    /// it as the third pane.
    SplitWith { id: usize },
    /// Take tab `id` out of its split.
    RemoveFromSplit { id: usize },
    /// The chrome's split button: two panes, or back to one.
    ToggleSplit,
    /// Mirror mode on or off in the focused window: the pane you're in leads,
    /// the split's other panes follow. On splits two ways first if needed.
    ToggleMirror,
    /// Hold or right-click on the split button: its options (panes, stacked,
    /// single view) as a menu at (x, y) in the chrome.
    SplitMenu { x: f64, y: f64 },
    /// The same on the mirror button: mirror on, hover, delay, spread.
    MirrorMenu { x: f64, y: f64 },
    /// A compare run's timer: tick its machine (compare/engine.rs). Internal:
    /// never from the chrome.
    #[serde(skip)]
    CompareTick { at_ms: u64 },
    /// A compare run's writer finished step `seq`. Internal.
    #[serde(skip)]
    CompareStepDone { run: String, seq: u32, verdict: super::compare::model::Verdict, notes: Vec<String> },
    /// A compare run's writer wrote the run up: its steps and verdicts.
    /// Internal.
    #[serde(skip)]
    CompareWritten { run: String, steps: u32, counts: super::compare::model::VerdictCounts },
    /// Mirror mode's settings, from that menu (saved like the Settings card's).
    MirrorHover { on: bool },
    MirrorDelay { ms: u32 },
    MirrorSpread { #[serde(default)] px: Option<u32>, #[serde(default)] ms: Option<u32> },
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
mod split_layout_tests {
    use super::*;
    use super::super::tabs::SplitAxis;

    fn dims(r: &wry::Rect) -> (f64, f64, f64, f64) {
        let p = r.position.to_logical::<f64>(1.0);
        let s = r.size.to_logical::<f64>(1.0);
        (p.x, p.y, s.width, s.height)
    }

    #[test]
    fn two_columns_share_the_width_with_a_gap() {
        let panes = pane_layout(1001.0, 776.0, 76.0, 2, SplitAxis::Columns);
        let d: Vec<_> = panes.iter().map(dims).collect();
        assert_eq!(d, vec![(0.0, 76.0, 499.0, 700.0), (501.0, 76.0, 500.0, 700.0)]);
    }

    #[test]
    fn three_columns_tile_the_width_exactly() {
        let panes = pane_layout(1200.0, 876.0, 76.0, 3, SplitAxis::Columns);
        let d: Vec<_> = panes.iter().map(dims).collect();
        assert_eq!(d[0], (0.0, 76.0, 398.0, 800.0));
        assert_eq!(d[1], (400.0, 76.0, 398.0, 800.0));
        assert_eq!(d[2], (800.0, 76.0, 400.0, 800.0));
        let right_edge = d[2].0 + d[2].2;
        assert_eq!(right_edge, 1200.0);
    }

    #[test]
    fn rows_stack_below_the_chrome() {
        let panes = pane_layout(800.0, 676.0, 76.0, 2, SplitAxis::Rows);
        let d: Vec<_> = panes.iter().map(dims).collect();
        assert_eq!(d, vec![(0.0, 76.0, 800.0, 299.0), (0.0, 377.0, 800.0, 299.0)]);
    }

    #[test]
    fn a_window_too_small_gives_empty_panes_not_negative_ones() {
        let panes = pane_layout(3.0, 60.0, 76.0, 3, SplitAxis::Columns);
        assert!(panes.iter().map(dims).all(|(_, _, w, h)| w >= 0.0 && h >= 0.0));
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

#[cfg(test)]
mod parse_tests {
    use super::*;

    #[test]
    fn a_chrome_message_that_isnt_a_command_is_described_without_its_text() {
        for msg in [
            r#"{"type":"close","id":"https://x.test/?token=s3cret"}"#,
            r#"{"type":"navigate","url":7,"note":"https://x.test/?token=s3cret"}"#,
            r#"{"type":"https://x.test/?token=s3cret"}"#,
            "https://x.test/?token=s3cret",
        ] {
            let why = parse_tab_command(msg).unwrap_err();
            assert!(why.starts_with(&format!("{} bytes, ", msg.len())), "{why}");
            assert!(!why.contains("s3cret") && !why.contains("x.test"), "{why}");
        }
        assert!(matches!(parse_tab_command(r#"{"type":"close","id":3}"#), Ok(TabCommand::Close { id: 3 })));
    }
}
