use tao::window::Window;
use std::sync::mpsc::Sender;
use wry::{WebView, WebViewBuilder};
use std::sync::{Arc, Mutex};
use tracing::{debug, error};

/// Height of the top chrome (address bar + tab strip), in logical points
/// (CSS px at the page's zoom). The content view sits directly below it.
pub const CHROME_HEIGHT: u32 = 76;

/// Bounds for the chrome and content webviews, in the units wry 0.35 expects
/// for child webviews on this platform.
pub fn chrome_and_content_bounds(window: &Window) -> (wry::Rect, wry::Rect) {
    let size = window.inner_size();
    layout(size.width, size.height, window.scale_factor(), cfg!(windows))
}

/// Lay the window out in logical points, then convert for wry: macOS (NSView
/// frame) and Linux (GTK) take logical points, Windows (SetWindowPos) takes
/// physical pixels. Passing physical sizes on a 2x Mac made both views twice
/// the window's size, showing only the page's top-left quarter.
fn layout(physical_width: u32, physical_height: u32, scale: f64, physical_units: bool) -> (wry::Rect, wry::Rect) {
    let width = physical_width as f64 / scale;
    let height = physical_height as f64 / scale;
    let chrome = CHROME_HEIGHT as f64;
    let unit = if physical_units { scale } else { 1.0 };
    let rect = |y: f64, h: f64| wry::Rect {
        x: 0,
        y: (y * unit).round() as i32,
        width: (width * unit).round() as u32,
        height: (h.max(0.0) * unit).round() as u32,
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
        
        // new_as_child so with_bounds/set_bounds take effect (bounds are ignored
        // for webviews created with the plain `new`, which fill the whole window).
        let webview = WebViewBuilder::new_as_child(window.as_ref())
            .with_bounds(chrome_and_content_bounds(window).0)
            .with_visible(true)
            .with_transparent(false)
            .with_ipc_handler({
                let cmd_tx = cmd_tx.clone();
                let window = window.clone();
                move |msg: String| {
                    // Window moves happen right here, while AppKit is still
                    // handling the mouse-down that asked for them; drag_window
                    // works from that event and goes stale if queued.
                    match serde_json::from_str::<serde_json::Value>(&msg).ok()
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
                    match serde_json::from_str::<TabCommand>(&msg) {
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
            .map_err(|e| format!("Failed to create tab bar WebView: {}", e))?
            .build()
            .map_err(|e| format!("Failed to build tab bar WebView: {}", e))?;

        debug!("TabBar WebView created successfully");
        
        Ok(TabBar {
            webview: Arc::new(Mutex::new(webview)),
            cmd_tx,
        })
    }

    pub fn add_tab(&self, id: u32, title: &str, url: &str) {
        if let Ok(webview) = self.webview.lock() {
            // JS signature is createTab(id, url, title).
            let _ = webview.evaluate_script(&format!(
                "createTab({}, '{}', '{}');",
                id,
                url.replace('\'', "\\'"),
                title.replace('\'', "\\'")
            ));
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
            view.set_bounds(chrome_and_content_bounds(window).0);
            view.set_visible(true);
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
    Create { url: String },
    Close { id: usize },
    Switch { id: usize },
    UpdateUrl { id: usize, url: String },
    UpdateTitle { id: usize, title: String },
    Navigate { url: String },
    Back,
    Forward,
    Reload,
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    fn dims(r: wry::Rect) -> (i32, i32, u32, u32) {
        (r.x, r.y, r.width, r.height)
    }

    #[test]
    fn retina_mac_uses_points() {
        // An 800x600 pt window on a 2x display reports 1600x1200 physical.
        let (chrome, content) = layout(1600, 1200, 2.0, false);
        assert_eq!(dims(chrome), (0, 0, 800, 76));
        assert_eq!(dims(content), (0, 76, 800, 524));
    }

    #[test]
    fn windows_uses_physical_pixels() {
        // 150% scaling: the chrome scales with the page instead of being clipped.
        let (chrome, content) = layout(1500, 900, 1.5, true);
        assert_eq!(dims(chrome), (0, 0, 1500, 114));
        assert_eq!(dims(content), (0, 114, 1500, 786));
    }

    #[test]
    fn unscaled_is_identical_either_way() {
        assert_eq!(dims(layout(800, 600, 1.0, true).1), dims(layout(800, 600, 1.0, false).1));
        assert_eq!(dims(layout(800, 600, 1.0, false).1), (0, 76, 800, 524));
    }

    #[test]
    fn window_shorter_than_chrome_gives_empty_content() {
        let (chrome, content) = layout(400, 100, 2.0, false);
        assert_eq!(dims(chrome), (0, 0, 200, 50));
        assert_eq!(content.height, 0);
    }
}
