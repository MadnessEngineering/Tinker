//! Browser engine implementation

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
use tao::{
    event::{Event, WindowEvent, ElementState},
    event_loop::{ControlFlow, EventLoop, EventLoopBuilder, EventLoopWindowTarget},
    window::{WindowBuilder, Window},
    dpi::{LogicalPosition, LogicalSize},
};
use wry::{NewWindowResponse, PageLoadEvent, WebView, WebViewBuilder};
use tracing::{debug, info, error, warn, trace};

#[derive(Debug, thiserror::Error)]
pub enum WebViewError {
    #[error("Failed to create WebView on Windows: {0}")]
    WindowsError(String),

    #[error("Failed to create WebView on macOS: {0}")]
    MacOSError(String),

    #[error("Failed to create WebView on Linux: {0}")]
    LinuxError(String),

    #[error("Failed to create WebView: {0}")]
    InitError(#[from] wry::Error),

    #[error("Failed to create window: {0}")]
    WindowError(String),

    #[error("Failed to create tab bar: {0}")]
    TabBarError(String),

    #[error("Failed to lock resource: {0}")]
    LockError(String),

    #[error("Tab operation failed: {0}")]
    TabError(String),

    #[error("Generic error: {0}")]
    GenericError(String),
}

mod tabs;
mod event_viewer;
mod tab_ui;
mod replay;
mod visual;
mod inspector;
mod network;
mod performance;
mod console;
mod menu;
mod app_icon;
pub mod keymap;
pub mod session;
pub mod newtab;
mod settings;
pub mod cookies;
mod jars;
mod theme;
mod titlebar;
mod mirror;
pub mod compare;
pub mod js;
#[cfg(target_os = "macos")]
mod native_mouse;
#[cfg(target_os = "macos")]
mod page_text;

// Publicly re-exported so the MCP server can hold the same shared state the
// engine does and answer reads directly rather than through the event bus.
pub use self::{
    tabs::TabManager,
    event_viewer::EventViewer,
    tab_ui::{TabBar, TabCommand, chrome_and_content_bounds, is_kiosk, set_kiosk},
    replay::{EventRecorder, EventPlayer, PlaybackState},
    visual::{VisualTester, ScreenshotOptions, ScreenshotResult},
    inspector::{DOMInspector, ElementSelector, InteractionType, ElementInfo, WaitCondition},
    network::{NetworkMonitor, NetworkRequest, NetworkResponse, NetworkFilter},
    performance::{PerformanceMonitor, CoreWebVitals, NavigationTiming, ResourceTiming, MemoryMetrics, JavaScriptProfile, PerformanceView, performance_view},
    console::{ConsoleMonitor, ConsoleLevel, ConsoleMessage, JavaScriptError},
};

use crate::event::{BrowserEvent, EventSystem, BrowserCommand};
use tokio::sync::{broadcast, oneshot};

/// Work handed to the GUI event loop from other threads. Sending one wakes the
/// loop immediately, so commands run without polling or timer latency.
#[derive(Debug)]
enum LoopEvent {
    /// From the API/MCP servers, a replay, and (with --mqtt-control) the broker.
    Command(BrowserCommand),
    /// From the tab bar webview's IPC handler.
    Tab(TabCommand),
}

/// A window to open: key `key` (its tabs are already in the tab manager),
/// optionally at a screen point (where a tab was dragged out to), and a tab
/// whose live page moves into it.
#[derive(Debug, Clone)]
pub(crate) struct WindowRequest {
    pub key: usize,
    pub at: Option<(f64, f64)>,
    pub moving: Option<usize>,
}

/// The webview a script was sent to, and so the only one whose answer counts. A tab, not one of
/// its documents: wry holds a script sent to a new view until its first page commits, and runs it
/// there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Responder {
    /// Tab `id`'s page.
    Tab(usize),
    /// Window `key`'s chrome.
    Chrome(usize),
}

impl std::fmt::Display for Responder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Responder::Tab(id) => write!(f, "tab {id}"),
            Responder::Chrome(key) => write!(f, "window {key}'s chrome"),
        }
    }
}

/// Where a script that answers over IPC went, and what only it knows: its answer counts from that
/// webview, carrying that token. By the webview alone it could be a frame's (Linux can't tell
/// frames from the page) or the next document's; the token is in the script's closure, which
/// neither reaches.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Route {
    to: Responder,
    token: String,
}

/// The document a tab shows: the last one WebKit committed there (the page load handler's
/// Started, didCommitNavigation on macOS).
#[derive(Debug, Clone, Default)]
struct Document {
    /// Documents the tab has committed so far, this one included: what one asked for is never
    /// answered into the next.
    seq: u64,
    /// Its URL, as WebKit reported it at the commit.
    url: String,
}

/// Routes kept for scripts that may yet answer before those that never will are swept.
const ROUTES_KEPT: usize = 1024;

/// Asks a follower page where a leader's event lands (mirror.js): the reply id, the event, whether
/// the OS event follows (macOS), the wait, and the spread's nudge.
pub(crate) const MIRROR_RESOLVE: &str = "window.__tinkerMirror && window.__tinkerMirror.resolve";

/// Hands the cookies page its answer, in one of Tinker's pages only: `location` is the
/// document's own, which no page can fake. Called with that origin, the request's id, whether
/// it worked, and the answer.
const COOKIE_REPLY: &str = "(function (origin, id, ok, payload) { if (location.protocol + '//' + location.host === origin && window.__tinkerCookies) window.__tinkerCookies.reply(id, ok, payload); })";

/// Do two URLs name documents of one origin? Scheme, host and port where there's a host; the
/// whole URL less its fragment where there isn't (about:blank, about:srcdoc), as the URL alone
/// can't say whose those are.
fn same_origin(a: &str, b: &str) -> bool {
    let key = |url: &str| {
        let mut url = url::Url::parse(url).ok()?;
        url.set_fragment(None);
        Some(match url.host_str() {
            Some(host) => (url.scheme().to_string(), host.to_string(), url.port_or_known_default(), String::new()),
            None => (url.scheme().to_string(), String::new(), None, url.to_string()),
        })
    };
    matches!((key(a), key(b)), (Some(a), Some(b)) if a == b)
}

pub struct BrowserEngine {
    pub headless: bool,
    pub events: Option<Arc<Mutex<EventSystem>>>,
    pub player: Arc<Mutex<EventPlayer>>,
    pub recorder: Arc<Mutex<EventRecorder>>,
    pub event_viewer: Arc<Mutex<EventViewer>>,
    pub tabs: Arc<Mutex<TabManager>>,
    pub tab_bar: Option<TabBar>,
    /// One webview per tab, keyed by tab id: built when the tab is first shown,
    /// hidden while another tab is active, dropped when the tab closes. Shared by
    /// every engine clone (IPC handlers hold clones). UI thread only.
    pub views: Arc<Mutex<HashMap<usize, Arc<Mutex<WebView>>>>>,
    /// Windows to open on the next turn of the event loop (they're built
    /// there, from the loop's window target): a tab opened or moved into a
    /// window that doesn't exist yet.
    pending_windows: Arc<Mutex<Vec<WindowRequest>>>,
    /// Where the saved session's windows were, by window key, for opening
    /// them there again.
    restored_frames: HashMap<usize, session::SavedFrame>,
    pub initial_url: Option<String>,
    pub running: bool,
    pub visual_tester: Arc<Mutex<VisualTester>>,
    pub dom_inspector: Arc<Mutex<DOMInspector>>,
    pub network_monitor: Arc<Mutex<NetworkMonitor>>,
    pub performance_monitor: Arc<Mutex<PerformanceMonitor>>,
    pub console_monitor: Arc<Mutex<ConsoleMonitor>>,
    /// Pending JavaScript execution requests awaiting a result from the page,
    /// keyed by request id. Resolved by the IPC handler when the page posts its
    /// `jsResult` message back. Shared with the API/MCP servers so they can await.
    pub pending_js: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<String, String>>>>>,
    /// Monotonic counter for allocating JavaScript execution request ids.
    pub next_js_id: Arc<AtomicU64>,
    /// JavaScript results handled here on the UI thread instead of awaited by
    /// an API/MCP caller: the event-bus commands nobody waits on.
    js_callbacks: Arc<Mutex<HashMap<u64, Box<dyn FnOnce(Result<String, String>)>>>>,
    /// Where each script that answers over IPC went, by request id. An id with none (a tab list,
    /// a screenshot, cookies) is answered from here alone.
    js_routes: Arc<Mutex<HashMap<u64, Route>>>,
    /// Answers refused for not being the script's own, from the webview it went to.
    refused_replies: Arc<AtomicU64>,
    /// The document each tab shows.
    documents: Arc<Mutex<HashMap<usize, Document>>>,
    /// Tokens Tinker's pages were served with, by tab, the last few (newtab::PageState): a
    /// cookie, new-tab or settings request counts only with one of its tab's.
    page_tokens: Arc<Mutex<HashMap<usize, Vec<String>>>>,
    /// Modifier keys currently held, tracked from WindowEvent::ModifiersChanged
    /// (tao key events carry no modifier state of their own).
    pub key_modifiers: tao::keyboard::ModifiersState,
    /// Where to save open tabs when the GUI event loop exits (window close or
    /// Cmd+Q). None disables saving.
    pub session_path: Option<std::path::PathBuf>,
    /// The madnessinteractive.cc color scheme the chrome is wearing.
    pub chrome_theme: Arc<Mutex<Option<theme::ChromeTheme>>>,
    /// User settings (~/.tinker/settings.json).
    pub settings: Arc<Mutex<settings::Settings>>,
    /// Shortcuts: Tinker's actions with the user's ~/.tinker/keybindings.json,
    /// loaded when the window opens. The menu and key handler read it.
    pub shortcuts: Arc<Mutex<keymap::Shortcuts>>,
    /// URLs of closed tabs, most recent last, for Reopen Closed Tab.
    pub closed_tabs: Arc<Mutex<Vec<(String, Option<String>)>>>,
    /// Page zoom per tab id, for tabs not at 100%.
    pub zoom_levels: Arc<Mutex<HashMap<usize, f64>>>,
    /// Mirror mode: which windows mirror, replies owed, recent notices, and
    /// the role each page was last given.
    mirror: Arc<Mutex<mirror::Mirror>>,
    mirror_roles: Arc<Mutex<HashMap<usize, String>>>,
    /// The token each tab's mirror.js is handed with its role, and sends back with its events
    /// and replies: a frame in the page, which can post too, never has it.
    mirror_tokens: Arc<Mutex<HashMap<usize, String>>>,
    /// The compare run going (compare/engine.rs), if any.
    compare: Arc<Mutex<compare::CompareState>>,
    /// Throwaway cookie jars (temp-N) alive this run.
    pub(crate) throwaway: Arc<Mutex<jars::Throwaway>>,
    /// Tabs warned about, and for what, when a page that isn't Tinker's asked for something
    /// only Tinker's pages may.
    refused: Arc<Mutex<HashSet<(usize, &'static str)>>>,
    /// macOS traffic-light layout measured before any title bar change, used
    /// to put the standard title bar back.
    pub titlebar_standard: Arc<Mutex<Option<titlebar::ButtonLayout>>>,
    /// REST API port, when the API server is running (shown on the new-tab page).
    pub api_port: Option<u16>,
    /// MQTT broker, when one was given (shown on the new-tab page).
    pub broker_url: Option<String>,
    /// Let the broker's browser/command topic drive this browser (`--mqtt-control`). Set
    /// before `run`.
    pub mqtt_control: bool,
    /// The API's event stream, for its /ws clients, when the API runs. Set before `run`.
    pub api_events: Option<broadcast::Sender<BrowserEvent>>,
    /// The event loop's way in for commands the engine makes itself (a replay's events) and,
    /// with MQTT control on, the broker's. Made when the window's loop starts; None headless.
    command_pump: Option<std::sync::mpsc::Sender<BrowserCommand>>,
    /// Whose cookies the tabs use: the default jar, `--profile NAME` or
    /// `--ephemeral`. Set before `run`.
    pub profile: cookies::Profile,
}

impl BrowserEngine {
    pub fn new(headless: bool, events: Option<Arc<Mutex<EventSystem>>>, initial_url: Option<String>) -> Self {
        if let Some(ref events) = events {
            if let Ok(_events) = events.lock() {
                info!("Browser engine initialized with event system");
            } else {
                error!("Failed to lock event system during initialization");
            }
        } else {
            debug!("Browser engine initialized without event system");
        }

        BrowserEngine {
            headless,
            events,
            player: Arc::new(Mutex::new(EventPlayer::default())),
            recorder: Arc::new(Mutex::new(EventRecorder::default())),
            event_viewer: Arc::new(Mutex::new(EventViewer::default())),
            tabs: Arc::new(Mutex::new(TabManager::default())),
            tab_bar: None,
            views: Arc::new(Mutex::new(HashMap::new())),
            pending_windows: Arc::new(Mutex::new(Vec::new())),
            restored_frames: HashMap::new(),
            initial_url,
            running: true,
            visual_tester: Arc::new(Mutex::new(VisualTester::new(default_screenshot_dir()))),
            dom_inspector: Arc::new(Mutex::new(DOMInspector::new())),
            network_monitor: Arc::new(Mutex::new(NetworkMonitor::new())),
            performance_monitor: Arc::new(Mutex::new(PerformanceMonitor::new())),
            // On from the start: every page reports its console (content_init.js),
            // so the last messages are there when an agent or a check asks.
            console_monitor: Arc::new(Mutex::new({
                let mut monitor = ConsoleMonitor::new();
                monitor.start_monitoring();
                monitor
            })),
            pending_js: Arc::new(Mutex::new(HashMap::new())),
            next_js_id: Arc::new(AtomicU64::new(1)),
            js_callbacks: Arc::new(Mutex::new(HashMap::new())),
            js_routes: Arc::new(Mutex::new(HashMap::new())),
            refused_replies: Arc::new(AtomicU64::new(0)),
            documents: Arc::new(Mutex::new(HashMap::new())),
            page_tokens: Arc::new(Mutex::new(HashMap::new())),
            key_modifiers: tao::keyboard::ModifiersState::empty(),
            session_path: None,
            chrome_theme: Arc::new(Mutex::new(None)),
            settings: Arc::new(Mutex::new(settings::Settings::default())),
            shortcuts: Arc::new(Mutex::new(keymap::Shortcuts::default())),
            closed_tabs: Arc::new(Mutex::new(Vec::new())),
            zoom_levels: Arc::new(Mutex::new(HashMap::new())),
            mirror: Arc::new(Mutex::new(mirror::Mirror::default())),
            mirror_roles: Arc::new(Mutex::new(HashMap::new())),
            mirror_tokens: Arc::new(Mutex::new(HashMap::new())),
            compare: Arc::new(Mutex::new(compare::CompareState::default())),
            throwaway: Arc::new(Mutex::new(jars::Throwaway::default())),
            refused: Arc::new(Mutex::new(HashSet::new())),
            titlebar_standard: Arc::new(Mutex::new(None)),
            api_port: None,
            broker_url: None,
            mqtt_control: false,
            api_events: None,
            command_pump: None,
            profile: cookies::Profile::default(),
        }
    }

    fn publish_event(&self, event: BrowserEvent) -> Result<(), String> {
        // Feed the recorder if recording is active
        if let Ok(mut recorder) = self.recorder.lock() {
            recorder.record_event(event.clone());
        }

        // First, add to event viewer for monitoring
        if let Ok(mut viewer) = self.event_viewer.lock() {
            viewer.add_event(event.clone());
        }

        // Then publish to event system if available
        if let Some(events) = &self.events {
            if let Ok(mut events) = events.lock() {
                events.publish(event)
                    .map_err(|e| format!("Failed to publish event: {}", e))
            } else {
                Err("Failed to lock event system".to_string())
            }
        } else {
            // The event system, when there is one, hands /ws clients what it publishes; without
            // a broker there is none, so they get events from here.
            if let Some(ref api_events) = self.api_events {
                // Err: no /ws client is listening.
                let _ = api_events.send(event);
            }
            Ok(())
        }
    }

    pub fn navigate(&self, url: &str) -> Result<(), String> {
        let mut active_id = None;
        // Push URL into active tab's history and update URL
        if let Ok(mut tabs) = self.tabs.lock() {
            active_id = tabs.get_active_tab().map(|t| t.id);
            if let Some(id) = active_id {
                // The URL only at debug: it's a customer page's, query and all.
                info!("Navigating tab {}", id);
                debug!("Tab {} navigates to {}", id, url);
                tabs.push_history(id, url.to_string());
                self.publish_event(BrowserEvent::TabUrlChanged {
                    id,
                    url: url.to_string(),
                })?;
            }
        }

        // Load the URL in the active tab's webview.
        if let Some(view) = self.active_view() {
            if let Ok(view) = view.lock() {
                if let Err(e) = view.load_url(url) {
                    match active_id {
                        Some(id) => error!("Failed to load tab {}'s page: {}", id, e),
                        None => error!("Failed to load the active tab's page: {}", e),
                    }
                }
            }
        }

        // Update the chrome: tab label + address bar.
        if let (Some(tab_bar), Some(id)) = (self.tab_bar.as_ref(), active_id) {
            tab_bar.update_tab_url(id, url);
            tab_bar.update_address_bar(id, url);
        }

        // Finally, emit the navigation event
        self.publish_event(BrowserEvent::Navigation {
            url: url.to_string(),
        })?;

        Ok(())
    }

    /// Step the active tab back through its own history (the webview's, so it
    /// covers link clicks and in-page navigation too). The address bar follows
    /// when the page reports where it landed.
    pub fn go_back(&self) -> Result<(), String> {
        let view = self.active_view().ok_or("No active tab")?;
        let view = view.lock().map_err(|_| "Failed to lock webview")?;
        view.go_back().map_err(|e| format!("Back failed: {}", e))
    }

    pub fn go_forward(&self) -> Result<(), String> {
        let view = self.active_view().ok_or("No active tab")?;
        let view = view.lock().map_err(|_| "Failed to lock webview")?;
        view.go_forward().map_err(|e| format!("Forward failed: {}", e))
    }

    pub fn reload(&self) -> Result<(), String> {
        let view = self.active_view().ok_or("No active tab")?;
        let view = view.lock().map_err(|_| "Failed to lock webview")?;
        view.reload().map_err(|e| format!("Reload failed: {}", e))
    }

    /// The webview showing tab `id`, if it has been built.
    fn view_for(&self, id: usize) -> Option<Arc<Mutex<WebView>>> {
        self.views.lock().ok().and_then(|views| views.get(&id).cloned())
    }

    /// The active tab's webview.
    fn active_view(&self) -> Option<Arc<Mutex<WebView>>> {
        let id = self.tabs.lock().ok().and_then(|tabs| tabs.get_active_tab().map(|t| t.id))?;
        self.view_for(id)
    }

    /// Open tabs in display order, for `GET /api/tabs`, MCP and `tinker ctl tab list`.
    pub fn tabs_json(&self) -> serde_json::Value {
        let Ok(tabs) = self.tabs.lock() else {
            return serde_json::json!([]);
        };
        let active = tabs.get_active_tab().map(|t| t.id);
        tabs.get_all_tabs().iter().map(|t| serde_json::json!({
            "id": t.id,
            "url": t.url,
            "title": t.title,
            "active": Some(t.id) == active,
            "jar": t.jar,
            "window": t.window,
        })).collect()
    }

    pub fn get_active_tab(&self) -> Option<String> {
        if let Ok(tabs) = self.tabs.lock() {
            tabs.get_active_tab().map(|tab| tab.url.clone())
        } else {
            None
        }
    }

    pub fn init_events(&mut self, broker_url: &str) -> Result<(), Box<dyn std::error::Error>> {
        let mut events = EventSystem::new(broker_url, "tinker-browser");
        events.connect()?;
        self.events = Some(Arc::new(Mutex::new(events)));
        Ok(())
    }

    pub fn start_recording(&mut self, name: String, start_url: String) -> Result<(), String> {
        if let Ok(mut recorder) = self.recorder.lock() {
            recorder.start(name.clone(), start_url.clone());
            info!("Started recording '{}'", name);
            debug!("Recording '{}' starts at {}", name, start_url);
        } else {
            return Err("Failed to lock recorder".to_string());
        }
        // Publish AFTER releasing recorder lock (publish_event also locks recorder)
        self.publish_event(BrowserEvent::RecordingStarted { name, start_url }).ok();
        Ok(())
    }

    pub fn stop_recording(&self) -> Result<(), String> {
        let result = if let Ok(mut recorder) = self.recorder.lock() {
            if let Some(recording) = recorder.stop() {
                info!("Stopped recording: {} ({} events)",
                    recording.metadata.name,
                    recording.metadata.event_count);
                Ok(Some((
                    recording.metadata.name.clone(),
                    recording.metadata.event_count,
                    recording.metadata.duration_ms,
                )))
            } else {
                Err("No active recording".to_string())
            }
        } else {
            Err("Failed to lock recorder".to_string())
        };
        // Publish AFTER releasing recorder lock
        if let Ok(Some((name, event_count, duration_ms))) = result {
            self.publish_event(BrowserEvent::RecordingStopped { name, event_count, duration_ms }).ok();
            Ok(())
        } else {
            result.map(|_| ())
        }
    }

    pub fn pause_recording(&self) -> Result<(), String> {
        if let Ok(mut recorder) = self.recorder.lock() {
            recorder.pause();
            info!("Paused recording");
        } else {
            return Err("Failed to lock recorder".to_string());
        }
        self.publish_event(BrowserEvent::RecordingPaused).ok();
        Ok(())
    }

    pub fn resume_recording(&self) -> Result<(), String> {
        if let Ok(mut recorder) = self.recorder.lock() {
            recorder.resume();
            info!("Resumed recording");
        } else {
            return Err("Failed to lock recorder".to_string());
        }
        self.publish_event(BrowserEvent::RecordingResumed).ok();
        Ok(())
    }

    /// Write the recording in progress, or else the one stopped last, to
    /// `path`. Answers `{path, events}`: the path made absolute (the app may
    /// have started anywhere, Tinker.app in `/`) and how many events it holds.
    pub fn save_recording(&self, path: &str) -> Result<serde_json::Value, String> {
        let events = self.recorder.lock()
            .map_err(|_| "Failed to lock recorder".to_string())?
            .save(path)
            .map_err(|e| e.to_string())?;
        let written = std::path::absolute(path)
            .map_or_else(|_| path.to_string(), |p| p.display().to_string());
        // Publish AFTER releasing recorder lock
        self.publish_event(BrowserEvent::RecordingSaved { path: written.clone() }).ok();
        Ok(serde_json::json!({ "path": written, "events": events }))
    }

    pub fn add_recording_assertion(&self, expected_state: serde_json::Value, description: Option<String>) -> Result<(), String> {
        if let Ok(mut recorder) = self.recorder.lock() {
            recorder.add_assertion(expected_state, description);
            info!("Added assertion to recording");
            Ok(())
        } else {
            Err("Failed to lock recorder".to_string())
        }
    }

    pub fn enable_recording_snapshots(&self, interval_ms: u64) -> Result<(), String> {
        if let Ok(mut recorder) = self.recorder.lock() {
            recorder.enable_snapshots(interval_ms);
            info!("Enabled snapshots every {}ms", interval_ms);
            Ok(())
        } else {
            Err("Failed to lock recorder".to_string())
        }
    }

    pub fn load_recording(&self, path: &str) -> Result<(), Box<dyn std::error::Error>> {
        if let Ok(mut player) = self.player.lock() {
            player.load(path)?;
            info!("Loaded recording from: {}", path);

            // Publish event
            self.publish_event(BrowserEvent::RecordingLoaded {
                path: path.to_string()
            }).ok();
        }
        Ok(())
    }

    pub fn start_replay(&mut self) -> Result<(), String> {
        if let Ok(mut player) = self.player.lock() {
            player.start();
            info!("Started replay");

            // Publish event
            self.publish_event(BrowserEvent::PlaybackStarted).ok();

            // With a window, a thread feeds the events to the loop through the engine's pump.
            // Headless has no pump: run_headless() polls the player itself. A replay started
            // before the loop exists (--replay) gets its thread when run() makes the pump.
            if let Some(pump) = self.command_pump.clone() {
                Self::drive_replay(self.player.clone(), pump);
            }

            Ok(())
        } else {
            Err("Failed to lock player".to_string())
        }
    }

    /// Feed a replay's events to the event loop through `pump` as they come due, until it
    /// completes or stops.
    fn drive_replay(player: Arc<Mutex<EventPlayer>>, pump: std::sync::mpsc::Sender<BrowserCommand>) {
        std::thread::spawn(move || {
            loop {
                let sent = match player.lock() {
                    Ok(mut p) => match p.get_state() {
                        PlaybackState::Completed | PlaybackState::Stopped => break,
                        // Sent under the lock, so a second driver (a start while playing)
                        // can't reorder events.
                        PlaybackState::Playing | PlaybackState::Paused => {
                            p.next_event().map(|event| pump.send(BrowserCommand::PlayEvent { event }))
                        }
                    },
                    Err(_) => break,
                };
                match sent {
                    Some(Ok(())) => {}
                    Some(Err(e)) => {
                        error!("Failed to send replay event: {}", e);
                        break;
                    }
                    None => std::thread::sleep(Duration::from_millis(1)),
                }
            }
            info!("Replay completed");
        });
    }

    pub fn stop_replay(&self) -> Result<(), String> {
        if let Ok(mut player) = self.player.lock() {
            player.stop();
            info!("Stopped replay");

            self.publish_event(BrowserEvent::PlaybackStopped).ok();
            Ok(())
        } else {
            Err("Failed to lock player".to_string())
        }
    }

    pub fn pause_replay(&self) -> Result<(), String> {
        if let Ok(mut player) = self.player.lock() {
            player.pause();
            info!("Paused replay");

            self.publish_event(BrowserEvent::PlaybackPaused).ok();
            Ok(())
        } else {
            Err("Failed to lock player".to_string())
        }
    }

    pub fn resume_replay(&self) -> Result<(), String> {
        if let Ok(mut player) = self.player.lock() {
            player.resume();
            info!("Resumed replay");

            self.publish_event(BrowserEvent::PlaybackResumed).ok();
            Ok(())
        } else {
            Err("Failed to lock player".to_string())
        }
    }

    pub fn seek_replay(&self, timestamp_ms: u64) -> Result<(), String> {
        if let Ok(mut player) = self.player.lock() {
            player.seek(timestamp_ms);
            info!("Seeked to {}ms", timestamp_ms);

            self.publish_event(BrowserEvent::PlaybackSeeked { timestamp_ms }).ok();
            Ok(())
        } else {
            Err("Failed to lock player".to_string())
        }
    }

    pub fn step_forward_replay(&self) -> Result<Option<BrowserEvent>, String> {
        if let Ok(mut player) = self.player.lock() {
            if let Some(event) = player.step_forward() {
                info!("Stepped forward to next event");
                Ok(Some(event))
            } else {
                Ok(None)
            }
        } else {
            Err("Failed to lock player".to_string())
        }
    }

    pub fn step_backward_replay(&self) -> Result<(), String> {
        if let Ok(mut player) = self.player.lock() {
            player.step_backward();
            info!("Stepped backward to previous event");
            Ok(())
        } else {
            Err("Failed to lock player".to_string())
        }
    }

    pub fn set_replay_speed(&self, speed: f32) -> Result<(), String> {
        if let Ok(mut player) = self.player.lock() {
            player.set_speed(speed);
            info!("Set replay speed to {}x", speed);

            self.publish_event(BrowserEvent::PlaybackSpeedChanged { speed }).ok();
            Ok(())
        } else {
            Err("Failed to lock player".to_string())
        }
    }

    pub fn set_replay_loop(&self, enable: bool) -> Result<(), String> {
        if let Ok(mut player) = self.player.lock() {
            player.set_loop(enable);
            info!("Set replay loop: {}", enable);
            Ok(())
        } else {
            Err("Failed to lock player".to_string())
        }
    }

    /// Execute a single BrowserEvent against the browser (used during replay).
    fn execute_event(&mut self, event: BrowserEvent) -> Result<(), String> {
        match event {
            BrowserEvent::Navigation { url } => {
                debug!("Replay: navigate to {}", url);
                self.navigate(&url)
            }
            BrowserEvent::TabCreated { url, .. } => {
                debug!("Replay: create tab {}", url);
                self.create_tab(&url).map(|_| ()).map_err(|e| e.to_string())
            }
            BrowserEvent::TabClosed { id } => {
                debug!("Replay: close tab {}", id);
                self.close_tab(id).map_err(|e| e.to_string())
            }
            BrowserEvent::TabActivated { id } => {
                debug!("Replay: activate tab {}", id);
                self.switch_to_tab(id).map_err(|e| e.to_string())
            }
            _ => {
                debug!("Replay: skipping informational event {}", event.kind());
                Ok(())
            }
        }
    }

    pub fn get_replay_state(&self) -> Result<serde_json::Value, String> {
        if let Ok(player) = self.player.lock() {
            let state = player.get_state();
            let position = player.get_position();
            let duration = player.get_duration();

            Ok(serde_json::json!({
                "state": format!("{:?}", state),
                "position_ms": position,
                "duration_ms": duration,
                "progress": if duration > 0 {
                    (position as f64 / duration as f64) * 100.0
                } else {
                    0.0
                }
            }))
        } else {
            Err("Failed to lock player".to_string())
        }
    }

    pub fn run(&mut self, command_rx: Option<broadcast::Receiver<BrowserCommand>>) -> Result<(), WebViewError> {
        debug!("Starting browser engine");

        if self.headless {
            return self.run_headless();
        }

        let event_loop = EventLoopBuilder::<LoopEvent>::with_user_event().build();
        debug!("Created event loop: {:?}", event_loop);

        // Before anything clones the engine (the content views' IPC handlers and the loop
        // keep clones), so every clone starts replays through this pump.
        let (pump_tx, pump_rx) = std::sync::mpsc::channel::<BrowserCommand>();
        self.command_pump = Some(pump_tx.clone());
        if self.mqtt_control {
            if let Some(ref events) = self.events {
                if let Ok(mut events) = events.lock() {
                    events.set_command_sender(pump_tx.clone());
                    info!("MQTT control is on: anyone who can publish to the broker's browser/command topic drives this browser, including running JavaScript in signed-in pages");
                }
            }
        }

        // Shortcuts first: the menu is built from them.
        let shortcuts = keymap::Shortcuts::load(&keymap::default_keybindings_path());
        for problem in &shortcuts.problems {
            warn!("Shortcuts: {}", problem);
        }
        if let Ok(mut current) = self.shortcuts.lock() {
            *current = shortcuts.clone();
        }

        #[cfg(target_os = "macos")]
        {
            menu::install_macos_menu(&shortcuts.keymap);
            app_icon::set_macos_app_icon();
        }

        // Create command channel for tab bar
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<TabCommand>();
        debug!("Created command channel for tab bar");
        // The menu's own items (Cmd+T, Cmd+W, Settings…) feed the same queue.
        #[cfg(target_os = "macos")]
        menu::set_macos_menu_commands(cmd_tx.clone());

        // The chrome set, before any window or content view: the content
        // views' IPC handlers capture a clone of this engine, and that clone
        // must already hold it or titleChanged messages can't update the tab
        // labels. Each window gets its chrome as it opens.
        self.tab_bar = Some(TabBar::new(cmd_tx));
        // Wear the last madnessinteractive.cc scheme until the site reports one.
        if let Some(saved) = theme::load(&theme::default_theme_path()) {
            debug!("Chrome theme from last run: {:?}", saved.scheme);
            if let Ok(mut current) = self.chrome_theme.lock() {
                *current = Some(saved);
            }
        }

        // Settings, then the title bar style they ask for (each window applies
        // it as it opens).
        let loaded = settings::load(&settings::default_settings_path());
        let palette = loaded.palette.clone();
        if let Ok(mut current) = self.settings.lock() {
            *current = loaded;
        }
        // A pinned palette wins over the site's last scheme.
        if palette.is_some() {
            self.wear_palette(palette.as_deref());
        }
        // The cookie jar and its rules, before any tab loads a page.
        self.start_cookie_keeper();

        // A window for each window the restored session had, or the first one.
        // Tabs restored before the chrome existed are put on their strips as
        // their windows open (only each window's active page loads; the others
        // load when first opened).
        let mut windows = self.tabs.lock().map(|tabs| tabs.windows()).unwrap_or_default();
        let fresh = windows.is_empty();
        if fresh {
            windows.push(self.tabs.lock().map(|tabs| tabs.focused_window()).unwrap_or(0));
        }
        // The focused window opens last: each new window takes the front.
        let focused = self.tabs.lock().map(|tabs| tabs.focused_window()).unwrap_or(0);
        windows.sort_by_key(|w| *w == focused);
        debug!("Opening {} window(s)", windows.len());
        for key in windows {
            self.open_window(&event_loop, WindowRequest { key, at: None, moving: None })?;
        }
        // Anything queued while restoring is open now.
        if let Ok(mut pending) = self.pending_windows.lock() {
            pending.clear();
        }
        if fresh {
            if let Some(url) = self.initial_url.clone() {
                debug!("Creating initial tab with URL: {}", url);
                self.create_tab(&url)?;
            } else {
                debug!("Creating default blank tab");
                self.create_tab("about:blank")?;
            }
        }
        // The window that was in front comes back in front.
        let focused = self.tabs.lock().map(|tabs| tabs.focused_window()).unwrap_or(0);
        if let Some(window) = self.tab_bar.as_ref().and_then(|t| t.window(focused)) {
            window.set_visible(true);
            window.set_focus();
            window.request_redraw();
        }

        let browser = Arc::new(Mutex::new(self.clone()));
        debug!("Created browser Arc<Mutex>");

        // Pump commands from the API/MCP servers and the tab bar into the loop as
        // user events; each send wakes the main (UI) thread, where WebView calls
        // must happen.
        if let Some(mut rx) = command_rx {
            let proxy = event_loop.create_proxy();
            std::thread::Builder::new()
                .name("tinker-command-pump".into())
                .spawn(move || loop {
                    match rx.blocking_recv() {
                        Ok(cmd) => {
                            if proxy.send_event(LoopEvent::Command(cmd)).is_err() {
                                break; // event loop has exited
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            warn!("Browser command channel lagged, skipped {} commands", n);
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                })
                .map_err(|e| WebViewError::GenericError(format!("Failed to start command pump: {}", e)))?;
        }
        let engine_proxy = event_loop.create_proxy();
        std::thread::Builder::new()
            .name("tinker-engine-pump".into())
            .spawn(move || {
                while let Ok(cmd) = pump_rx.recv() {
                    if engine_proxy.send_event(LoopEvent::Command(cmd)).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| WebViewError::GenericError(format!("Failed to start engine pump: {}", e)))?;
        // A replay started before the loop existed (--replay) plays from here.
        if self.player.lock().map(|player| player.get_state() == PlaybackState::Playing).unwrap_or(false) {
            Self::drive_replay(self.player.clone(), pump_tx);
        }
        let tab_proxy = event_loop.create_proxy();
        std::thread::Builder::new()
            .name("tinker-tab-pump".into())
            .spawn(move || {
                while let Ok(cmd) = cmd_rx.recv() {
                    if tab_proxy.send_event(LoopEvent::Tab(cmd)).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| WebViewError::GenericError(format!("Failed to start tab pump: {}", e)))?;

        event_loop.run(move |event, window_target, control_flow| {
            // Fully event-driven: commands arrive as LoopEvents, so there's nothing
            // to poll for (Poll spun a core flat out).
            *control_flow = ControlFlow::Wait;

            match event {
                Event::UserEvent(LoopEvent::Command(BrowserCommand::Quit)) => {
                    info!("Quit requested over the API");
                    request_quit(control_flow);
                }
                Event::UserEvent(LoopEvent::Command(cmd)) => {
                    if let Ok(mut browser) = browser.lock() {
                        if let Err(e) = browser.handle_command(cmd) {
                            error!("Error handling browser command: {}", e);
                        }
                    }
                }
                Event::UserEvent(LoopEvent::Tab(tab_cmd)) => {
                    if let Ok(mut browser) = browser.lock() {
                        if let Err(e) = browser.handle_tab_command(tab_cmd) {
                            error!("Error handling tab command: {}", e);
                        }
                    }
                }
                Event::WindowEvent { window_id, event, .. } => {
                    // trace: cursor moves alone flood debug logs. Only the variant: key
                    // presses, IME text and dropped files carry what was typed or dropped.
                    trace!("Window event received: {}", crate::logging::variant_name(&event));
                    if let Ok(mut browser) = browser.lock() {
                        let key = browser.tab_bar.as_ref().and_then(|t| t.key_for(window_id));
                        if let Some(key) = key {
                            if let Err(e) = browser.handle_window_event(&event, key) {
                                error!("Error handling window event: {}", e);
                            }
                            if let WindowEvent::CloseRequested = event {
                                // One of several closes alone; the last one
                                // quits, as it always has.
                                let open = browser.tab_bar.as_ref().map(|t| t.window_keys().len()).unwrap_or(1);
                                if open > 1 {
                                    if let Err(e) = browser.close_window(key) {
                                        error!("Failed to close window {}: {}", key, e);
                                    }
                                } else {
                                    debug!("Last window closed, exiting");
                                    *control_flow = ControlFlow::Exit;
                                }
                            }
                        }
                    } else {
                        error!("Failed to lock browser in event loop");
                    }
                }
                Event::MainEventsCleared => {}
                Event::RedrawRequested(window_id) => {
                    if let Ok(browser) = browser.lock() {
                        let window = browser.tab_bar.as_ref()
                            .and_then(|t| t.key_for(window_id).and_then(|key| t.window(key)));
                        if let Some(window) = window {
                            if !window.is_visible() {
                                window.set_visible(true);
                                window.set_focus();
                            }
                        }
                    }
                }
                Event::NewEvents(_) => {}
                Event::LoopDestroyed => {
                    // Window close and Cmd+Q (applicationWillTerminate) both end here.
                    if let Ok(browser) = browser.lock() {
                        if let Some(ref path) = browser.session_path {
                            match browser.save_session(path) {
                                Ok(()) => info!("Session saved to {}", path.display()),
                                Err(e) => error!("Failed to save session: {}", e),
                            }
                        }
                    }
                    // Outside the engine lock: this turns the run loop.
                    sweep_cookies_at_quit();
                }
                _ => {},
            }
            // Windows asked for while handling that (a new window, a tab
            // moved out): built here, where the loop's window target is.
            let requests = browser.lock().ok().map(|b| b.take_window_requests()).unwrap_or_default();
            for request in requests {
                if let Ok(mut browser) = browser.lock() {
                    if let Err(e) = browser.open_window(window_target, request) {
                        error!("Failed to open a window: {}", e);
                    }
                }
            }
        });
    }

    fn run_headless(&mut self) -> Result<(), WebViewError> {
        info!("Running in headless mode");

        // Create initial tab only if none have been pre-created (e.g. via --tabs)
        let has_tabs = self.tabs.lock()
            .map(|t| !t.get_all_tabs().is_empty())
            .unwrap_or(false);

        if !has_tabs {
            let url = self.initial_url.clone().unwrap_or_else(|| "about:blank".to_string());
            let mut tabs = self.tabs.lock()
                .map_err(|_| WebViewError::LockError("Failed to lock tabs".to_string()))?;
            let id = tabs.create_tab(url);
            tabs.switch_to_tab(id);
        }

        // Navigate to initial URL (this logs "Navigating tab N")
        if let Some(url) = self.initial_url.clone() {
            self.navigate(&url)
                .map_err(|e| WebViewError::GenericError(e))?;
        }

        // Drive the replay player if it was started before run() was called.
        // Lock briefly to get state + next event, then release before executing.
        loop {
            let (state, next_event) = if let Ok(mut player) = self.player.lock() {
                let state = player.get_state();
                let next = if state == PlaybackState::Playing {
                    player.next_event()
                } else {
                    None
                };
                (state, next)
            } else {
                break;
            };

            match state {
                PlaybackState::Playing => {
                    if let Some(event) = next_event {
                        if let Err(e) = self.execute_event(event) {
                            error!("Replay event execution failed: {}", e);
                        }
                    } else {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
                PlaybackState::Paused => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                PlaybackState::Completed | PlaybackState::Stopped => break,
            }
        }

        Ok(())
    }

    /// Open a tab at the end of the strip and make it the active one.
    pub fn create_tab(&mut self, url: &str) -> Result<usize, WebViewError> {
        self.create_tab_in(url, None)
    }

    /// Open a tab in cookie jar `jar` (None: the window's own) at the end of
    /// the strip and make it the active one. "temp" makes a throwaway jar. A
    /// jar name that can't be one, one this window may not use, or a Mac
    /// without per-store support opens nothing.
    pub fn create_tab_in(&mut self, url: &str, jar: Option<&str>) -> Result<usize, WebViewError> {
        self.create_tab_full(url, jar, None)
    }

    /// The same, choosing the window: None for the focused one, Some(None)
    /// for a new window, Some(Some(key)) for window `key`.
    pub fn create_tab_full(&mut self, url: &str, jar: Option<&str>, window: Option<Option<usize>>) -> Result<usize, WebViewError> {
        let jar = jar.map(|name| self.open_jar(name)).transpose().map_err(WebViewError::TabError)?;
        let id = {
            let mut tabs = self.tabs.lock()
                .map_err(|_| WebViewError::LockError("Failed to lock tab manager".to_string()))?;
            let window = match window {
                None => tabs.focused_window(),
                Some(None) => tabs.new_window(),
                Some(Some(key)) if tabs.known_window(key) => key,
                Some(Some(key)) => return Err(WebViewError::TabError(format!("there's no window {}", key))),
            };
            tabs.create_tab_at(url.to_string(), jar, window)
        };
        self.announce_tab(id, url)?;
        Ok(id)
    }

    /// The WebKit data store tab `id` uses: its jar's, else the window's.
    /// None is WebKit's default store.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn tab_store(&self, id: usize) -> Option<[u8; 16]> {
        let jar = self.tabs.lock().ok().and_then(|tabs| tabs.get_tab(id).and_then(|t| t.jar.clone()));
        match jar {
            None => self.profile.store_id,
            Some(name) => match self.jar_profile(&name) {
                Ok(profile) => profile.store_id,
                // A tab keeps its throwaway jar alive, so this can't happen;
                // if it does, a fresh store beats someone else's.
                Err(e) => {
                    error!("Tab {}: {}", id, e);
                    Some(cookies::Profile::ephemeral().store_id.unwrap_or_default())
                }
            },
        }
    }

    /// A tab asked for over the API, MCP or MQTT: in a jar (made first, if
    /// it's "temp"), optionally seeded from a cookie fixture before the page
    /// loads. `reply` gets {id, url, jar}, or why there's no tab.
    fn create_tab_command(&mut self, url: String, jar: Option<String>, seed: Option<String>, window: Option<String>, reply: Option<u64>) {
        let respond = {
            let engine = self.clone();
            move |result: Result<(usize, Option<String>), String>, url: &str| {
                if let Some(reply) = reply {
                    let window = |id: usize| engine.tabs.lock().ok().and_then(|t| t.window_of(id));
                    engine.resolve_js(reply, result.map(|(id, jar)| serde_json::json!({ "id": id, "url": url, "jar": jar, "window": window(id) }).to_string()));
                }
            }
        };
        let answer = {
            let respond = respond.clone();
            move |result: Result<(usize, Option<String>), String>, url: &str| {
                if let Err(ref e) = result {
                    warn!("No tab opened: {}", e);
                    debug!("No tab for {}", url);
                }
                respond(result, url);
            }
        };
        // "new", a window key, or (none) the focused window.
        let window = match window.as_deref().map(parse_window) {
            None => None,
            Some(Ok(window)) => Some(window),
            Some(Err(e)) => return answer(Err(e), &url),
        };
        // The jar first: "temp" becomes the throwaway jar the seed goes into.
        let jar = match jar.map(|name| self.open_jar(&name)).transpose() {
            Ok(jar) => jar,
            Err(e) => return answer(Err(e), &url),
        };
        let Some(fixture) = seed else {
            let made = self.create_tab_full(&url, jar.as_deref(), window).map_err(|e| e.to_string());
            return answer(made.map(|id| (id, jar)), &url);
        };
        let keeper = match jar {
            Some(ref name) => self.jar_profile(name).and_then(|profile| cookies::jar_keeper(name, &profile)),
            None => cookies::keeper().ok_or_else(|| cookies::UNAVAILABLE.to_string()),
        };
        let keeper = match keeper {
            Ok(keeper) => keeper,
            Err(e) => return answer(Err(e), &url),
        };
        let mut engine = self.clone();
        keeper.handle(
            serde_json::json!({ "op": "fixture_load", "name": fixture }),
            Box::new(move |loaded| match loaded {
                Err(e) => {
                    // A throwaway jar made for this tab has no use now.
                    if let Some(ref name) = jar {
                        engine.release_jar_if_unused(name);
                    }
                    // The caller hears why; the log doesn't, as the keeper's reasons name the
                    // fixture's cookies (and serde's quote their values).
                    warn!("No tab opened: seeding from fixture {} failed", fixture);
                    debug!("No tab for {}", url);
                    respond(Err(format!("seeding from fixture {}: {}", fixture, e)), &url)
                }
                Ok(_) => {
                    let made = engine.create_tab_full(&url, jar.as_deref(), window).map_err(|e| e.to_string());
                    answer(made.map(|id| (id, jar)), &url);
                }
            }),
        );
    }

    /// Put a tab the manager just added (and made active) on the tab strip and
    /// the event bus, and show it.
    fn announce_tab(&mut self, id: usize, url: &str) -> Result<(), WebViewError> {
        // Title defaults to the URL until the page reports one.
        if let Some(ref tab_bar) = self.tab_bar {
            let (window, jar) = self.tabs.lock().ok()
                .and_then(|tabs| tabs.get_tab(id).map(|t| (t.window, t.jar.clone())))
                .unwrap_or((0, None));
            tab_bar.add_tab(window, id as u32, url, url, jar.as_deref());
            // A tab opened into a window that isn't open yet opens it.
            if tab_bar.window(window).is_none() {
                self.request_window(WindowRequest { key: window, at: None, moving: None });
            }
        }
        self.publish_event(BrowserEvent::TabCreated { id, url: url.to_string() })
            .map_err(|e| WebViewError::GenericError(e.to_string()))?;

        self.update_tab_visibility()?;
        self.publish_event(BrowserEvent::TabActivated { id })
            .map_err(|e| WebViewError::GenericError(e.to_string()))?;
        Ok(())
    }

    /// A tab for a page opened with window.open, built on the configuration
    /// WebKit passed with the request so the page keeps `window.opener`.
    /// Sign-in popups (Google's gsi/select, most OAuth) post their result back
    /// through it, and render blank without one. WebKit loads the request into
    /// the returned view itself.
    #[cfg(target_os = "macos")]
    fn open_popup_tab(
        &mut self,
        opener_tab: usize,
        url: &str,
        opener: &wry::NewWindowOpener,
    ) -> Result<objc2::rc::Retained<objc2_web_kit::WKWebView>, WebViewError> {
        use objc2::rc::Retained;
        use objc2_web_kit::{WKUserContentController, WKWebView};
        use wry::WebViewExtMacOS;

        let window = self.window_for_tab(opener_tab)
            .ok_or_else(|| WebViewError::GenericError("No window to open a popup tab in".to_string()))?;
        let mtm = objc2::MainThreadMarker::new()
            .ok_or_else(|| WebViewError::GenericError("Popup requested off the main thread".to_string()))?;
        // Before the popup's view exists: WebKit reads which methods a UI
        // delegate has when the delegate is set.
        popup_close::install(&opener.webview);

        // The configuration carries the opener's content controller, and with
        // it the opener's IPC handler: the popup's title and URL would land on
        // the opener's tab. On a controller of its own, wry installs the init
        // scripts and a handler for this tab. The opener link lives elsewhere
        // in the configuration (its related view) and is untouched.
        let configuration = opener.target_configuration.clone();
        // SAFETY: main thread; the configuration is WebKit's copy for this popup.
        unsafe { configuration.setUserContentController(&WKUserContentController::new(mtm)) };

        let id = self.tabs.lock()
            .map_err(|_| WebViewError::LockError("Failed to lock tab manager".to_string()))?
            .create_popup_tab(url.to_string(), opener_tab);
        let view = match self.build_tab_view(&window, id, TabSource::Opener(configuration)) {
            Ok(view) => view,
            Err(e) => {
                if let Ok(mut tabs) = self.tabs.lock() {
                    tabs.close_tab(id);
                }
                return Err(e);
            }
        };
        let webview: Retained<WKWebView> = Retained::into_super(view.webview());
        if let Some(tab_bar) = self.tab_bar.clone() {
            popup_close::watch(view_key(&view), Box::new(move || tab_bar.send(TabCommand::Close { id })));
        }
        if let Ok(mut views) = self.views.lock() {
            views.insert(id, Arc::new(Mutex::new(view)));
        }
        // The view exists and WebKit is about to load into it: a hiccup on the
        // tab strip or event bus shouldn't turn it into a second tab.
        if let Err(e) = self.announce_tab(id, url) {
            error!("Popup tab {} opened, but announcing it failed: {}", id, e);
        }
        Ok(webview)
    }

    pub fn switch_to_tab(&mut self, id: usize) -> Result<(), WebViewError> {
        // Switch in manager — release lock before calling update_tab_visibility
        let switched = {
            let mut tabs = self.tabs.lock()
                .map_err(|_| WebViewError::LockError("Failed to lock tabs".to_string()))?;
            tabs.switch_to_tab(id)
        }; // tabs lock released here

        if switched {
            self.update_tab_visibility()?;
            // A tab in another window: that window comes to the front.
            if let Some(window) = self.window_for_tab(id) {
                if !window.is_focused() {
                    window.set_focus();
                }
            }
            self.publish_event(BrowserEvent::TabActivated { id })
                .map_err(|e| WebViewError::GenericError(e.to_string()))?;
            Ok(())
        } else {
            Err(WebViewError::TabError(format!("Failed to switch to tab {}", id)))
        }
    }

    /// Close a tab. The last tab's × opens the control center in its place,
    /// so the window (and the API agents drive) never goes away by accident.
    pub fn close_tab(&mut self, id: usize) -> Result<(), WebViewError> {
        self.compare_on_tab_closed(id);
        // The only tab of one of several windows: the window goes with it.
        let alone_in = self.tabs.lock().ok().and_then(|tabs| {
            let window = tabs.window_of(id)?;
            (tabs.tabs_in(window).len() == 1 && tabs.windows().len() > 1).then_some(window)
        });
        if let Some(window) = alone_in {
            return self.close_window(window);
        }
        let is_last = self.tabs.lock()
            .map(|tabs| tabs.get_tab(id).is_some() && tabs.get_tab_count() == 1)
            .unwrap_or(false);
        if is_last {
            self.create_tab(newtab::NEWTAB_URL)?;
        }

        let (was_active, url, jar) = {
            let mut tabs = self.tabs.lock()
                .map_err(|_| WebViewError::LockError("Failed to lock tabs".to_string()))?;
            let Some((url, jar)) = tabs.get_tab(id).map(|t| (t.url.clone(), t.jar.clone())) else {
                return Err(WebViewError::TabError(format!("Tab {} not found", id)));
            };
            let was_active = tabs.is_active_tab(id);
            // TabManager keeps at least one tab open (the control center was
            // added above), and picks the neighbour that becomes active.
            if !tabs.close_tab(id) {
                return Err(WebViewError::TabError("Cannot close the last tab".to_string()));
            }
            (was_active, url, jar)
        };
        // A throwaway jar comes back as a new one: this one may be gone.
        let reopen_in = jar.as_ref().map(|name| if jars::is_throwaway(name) { jars::TEMP_JAR.to_string() } else { name.clone() });
        remember_closed(&self.closed_tabs, &url, reopen_in);
        if let Ok(mut levels) = self.zoom_levels.lock() {
            levels.remove(&id);
        }
        self.forget_tab_replies(id);

        // Dropping the webview removes it from the window. Take it out of the
        // map first so nothing else can reach it mid-drop.
        let closed_view = self.views.lock().ok().and_then(|mut views| views.remove(&id));
        #[cfg(target_os = "macos")]
        if let Some(view) = closed_view.as_ref().and_then(|view| view.lock().ok().map(|view| view_key(&view))) {
            popup_close::forget(view);
        }
        drop(closed_view);

        if let Some(ref tab_bar) = self.tab_bar {
            tab_bar.remove_tab(id as u32);
        }
        if let Some(ref name) = jar {
            self.release_jar_if_unused(name);
        }
        self.publish_event(BrowserEvent::TabClosed { id })
            .map_err(|e| WebViewError::GenericError(e.to_string()))?;

        // Always: a split it was in has one pane fewer, active tab or not.
        self.update_tab_visibility()?;
        if was_active {
            if let Some(next) = self.tabs.lock().ok().and_then(|tabs| tabs.get_active_tab().map(|t| t.id)) {
                self.publish_event(BrowserEvent::TabActivated { id: next }).ok();
            }
        }
        Ok(())
    }

    /// Save current tabs to a session file.
    pub fn save_session(&self, path: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
        use session::{Session, SavedFrame, SavedTab, SavedWindow, save_session};
        let tabs = self.tabs.lock().map_err(|_| "Failed to lock tabs")?;
        // Throwaway jars don't outlive the run, so neither do their tabs.
        let keep = |t: &&tabs::Tab| !t.jar.as_deref().is_some_and(jars::is_throwaway);
        let saved = |t: &tabs::Tab| SavedTab { url: t.url.clone(), title: t.title.clone(), jar: t.jar.clone() };

        // The focused window first: it opens on top again.
        let focused = tabs.focused_window();
        let mut order = tabs.windows();
        order.sort_by_key(|w| *w != focused);
        let mut windows = Vec::new();
        for key in order {
            let kept: Vec<&tabs::Tab> = tabs.tabs_in(key).into_iter().filter(keep).collect();
            if kept.is_empty() {
                continue;
            }
            let active = tabs.active_tab_in(key).map(|t| t.id);
            let frame = self.tab_bar.as_ref().and_then(|t| t.window(key)).and_then(|window| {
                let scale = window.scale_factor();
                let at: LogicalPosition<f64> = window.outer_position().ok()?.to_logical(scale);
                let size: LogicalSize<f64> = window.inner_size().to_logical(scale);
                Some(SavedFrame { x: at.x, y: at.y, width: size.width, height: size.height })
            });
            windows.push(SavedWindow {
                active_index: kept.iter().position(|t| Some(t.id) == active).unwrap_or(0),
                tabs: kept.iter().map(|t| saved(t)).collect(),
                frame,
            });
        }

        // Every tab in one list too, for a Tinker from before windows.
        let all: Vec<&tabs::Tab> = tabs.get_all_tabs().into_iter().filter(keep).collect();
        let active_id = tabs.get_active_tab().map(|t| t.id);
        let session = Session {
            tabs: all.iter().map(|t| saved(t)).collect(),
            active_index: all.iter().position(|t| Some(t.id) == active_id).unwrap_or(0),
            windows,
        };
        save_session(&session, path)
    }

    /// Restore tabs from a session file, replacing any existing tabs: each
    /// window's tabs into a window of its own (opened when `run` starts, where
    /// its session left it).
    pub fn restore_session(&mut self, path: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
        use session::load_session;
        let Some(session) = load_session(path) else { return Ok(()) };
        let windows = session.windows();
        if windows.iter().all(|w| w.tabs.is_empty()) {
            return Ok(());
        }
        let mut count = 0;
        let mut focus_first = None;
        for (i, saved_window) in windows.iter().enumerate() {
            let key = if i == 0 {
                self.tabs.lock().map(|t| t.focused_window()).unwrap_or(0)
            } else {
                self.tabs.lock().map_err(|_| "Failed to lock tabs")?.new_window()
            };
            if let Some(frame) = saved_window.frame {
                self.restored_frames.insert(key, frame);
            }
            let mut active = None;
            for (j, saved) in saved_window.tabs.iter().enumerate() {
                let id = match self.create_tab_full(&saved.url, saved.jar.as_deref(), Some(Some(key))) {
                    Ok(id) => id,
                    // Saved on a Mac that had per-store support, say: the page
                    // still opens, in the window's jar.
                    Err(WebViewError::TabError(e)) if saved.jar.is_some() => {
                        warn!("Restoring saved tab {} of window {} without jar {:?}: {}", j, key, saved.jar, e);
                        self.create_tab_full(&saved.url, None, Some(Some(key)))?
                    }
                    Err(e) => return Err(e.into()),
                };
                count += 1;
                if !saved.title.is_empty() {
                    if let Ok(mut tabs) = self.tabs.lock() {
                        tabs.update_tab_title(id, saved.title.clone());
                    }
                }
                if j == saved_window.active_index {
                    active = Some(id);
                }
            }
            if let Some(id) = active {
                self.switch_to_tab(id).ok();
                if i == 0 {
                    focus_first = Some(id);
                }
            }
        }
        // The first saved window was the focused one.
        if let Some(id) = focus_first {
            self.switch_to_tab(id).ok();
        }
        info!("Session restored: {} tab(s) in {} window(s)", count, windows.len());
        Ok(())
    }

    pub fn get_recent_events(&self, count: usize) -> Vec<String> {
        if let Ok(viewer) = self.event_viewer.lock() {
            viewer.get_recent_events(count)
                .iter()
                .map(|entry| format!("[{}] {:?}", entry.timestamp.format("%H:%M:%S"), entry.event))
                .collect()
        } else {
            Vec::new()
        }
    }

    pub fn clear_event_history(&self) {
        if let Ok(mut viewer) = self.event_viewer.lock() {
            viewer.clear();
        }
    }

    /// Capture the content view (the page, not the chrome) and hand the result
    /// to `done`. The pixels `capture_pixels` delivers are run through
    /// `VisualTester::capture_from_data`, so `options` cropping, scaling and
    /// output format all apply.
    pub fn capture_screenshot(
        &self,
        options: Option<ScreenshotOptions>,
        done: impl FnOnce(Result<ScreenshotResult, String>) + 'static,
    ) {
        let options = options.unwrap_or_default();
        info!("Taking screenshot with options: {:?}", options);

        let include_chrome = options.include_chrome;
        let visual_tester = self.visual_tester.clone();
        self.capture_pixels(include_chrome, move |pixels| {
            done(pixels.and_then(|img| {
                let (width, height) = img.dimensions();
                let tester = visual_tester.lock()
                    .map_err(|_| "Failed to lock visual tester".to_string())?;
                tester.capture_from_data(img.as_raw(), width, height, options)
                    .map_err(|e| format!("Failed to capture screenshot: {}", e))
            }));
        });
    }

    /// The content view's pixels (with `include_chrome`, the chrome stacked
    /// above them), handed to `done`. Capture is asynchronous: on Windows it
    /// goes through the DevTools `Page.captureScreenshot` call on the
    /// underlying WebView2, whose completion arrives later on the UI thread.
    fn capture_pixels(
        &self,
        include_chrome: bool,
        done: impl FnOnce(Result<image::RgbaImage, String>) + 'static,
    ) {
        let Some(content_view) = self.active_view() else {
            return done(Err("No content view available".to_string()));
        };
        let finish = move |png: Result<Vec<u8>, String>| {
            done(png.and_then(|png| {
                image::load_from_memory(&png)
                    .map(image::DynamicImage::into_rgba8)
                    .map_err(|e| format!("Failed to decode screenshot: {}", e))
            }));
        };

        // With the chrome: snapshot the toolbar's own webview, then the page,
        // and stack them as the window shows them. Neither needs the screen
        // (WebKit renders offscreen), so this works with the Mac locked too.
        let focused = self.focused_window();
        let chrome = (include_chrome && !is_kiosk())
            .then(|| self.tab_bar.as_ref().and_then(|t| t.webview(focused)))
            .flatten();
        match chrome {
            None => snapshot_png(&content_view, finish),
            Some(chrome_view) => snapshot_png(&chrome_view, move |top| match top {
                Err(e) => finish(Err(e)),
                Ok(top) => snapshot_png(&content_view, move |page| {
                    finish(page.and_then(|page| stack_png(&top, &page)))
                }),
            }),
        }
    }

    /// Save a screenshot to file
    pub fn save_screenshot(&self, screenshot: &ScreenshotResult, filename: &str) -> Result<String, String> {
        if let Ok(visual_tester) = self.visual_tester.lock() {
            visual_tester.save_screenshot(screenshot, filename)
                .map_err(|e| format!("Failed to save screenshot: {}", e))
        } else {
            Err("Failed to lock visual tester".to_string())
        }
    }

    /// Compare two screenshots
    pub fn compare_screenshots(&self, img1: &ScreenshotResult, img2: &ScreenshotResult, tolerance: f64) -> Result<visual::VisualComparisonResult, String> {
        if let Ok(visual_tester) = self.visual_tester.lock() {
            visual_tester.compare_screenshots(img1, img2, tolerance)
                .map_err(|e| format!("Failed to compare screenshots: {}", e))
        } else {
            Err("Failed to lock visual tester".to_string())
        }
    }

    /// Create a baseline screenshot for visual regression testing; `done`
    /// gets `{name, path, width, height}`.
    pub fn create_baseline(
        &self,
        test_name: &str,
        options: Option<ScreenshotOptions>,
        done: impl FnOnce(Result<serde_json::Value, String>) + 'static,
    ) {
        let visual_tester = self.visual_tester.clone();
        let test_name = test_name.to_string();
        self.capture_screenshot(options, move |shot| {
            done(shot.and_then(|screenshot| {
                let tester = visual_tester.lock()
                    .map_err(|_| "Failed to lock visual tester".to_string())?;
                let path = tester.create_baseline(&screenshot, &test_name)
                    .map_err(|e| format!("Failed to create baseline: {}", e))?;
                Ok(serde_json::json!({
                    "name": test_name,
                    "path": path,
                    "width": screenshot.width,
                    "height": screenshot.height,
                }))
            }));
        });
    }

    /// Percent of pixels a visual test allows to change when the caller
    /// names no maximum, as `tinker ctl diff` does.
    const VISUAL_TEST_MAX_PERCENT: f64 = 0.5;

    /// Run a visual regression test against a baseline; `done` gets the
    /// verdict `check_against_baseline` gives. The page is compared as
    /// captured, cropped and scaled as `options` ask: a screenshot's encoding
    /// would only be decoded again, and in a debug build that round trip
    /// alone takes seconds on a Retina page.
    pub fn run_visual_test(
        &self,
        test_name: &str,
        tolerance: f64,
        max: f64,
        options: Option<ScreenshotOptions>,
        done: impl FnOnce(Result<serde_json::Value, String>) + 'static,
    ) {
        let options = options.unwrap_or_default();
        let visual_tester = self.visual_tester.clone();
        let test_name = test_name.to_string();
        self.capture_pixels(options.include_chrome, move |pixels| {
            done(pixels.and_then(|pixels| {
                let current = VisualTester::crop_and_scale(image::DynamicImage::ImageRgba8(pixels), &options).into_rgba8();
                let tester = visual_tester.lock()
                    .map_err(|_| "Failed to lock visual tester".to_string())?;
                Self::check_against_baseline(&tester, &test_name, &current, tolerance, max)
            }));
        });
    }

    /// Compare `current` with baseline `test_name`: a pixel counts as changed
    /// when it differs by more than `tolerance` (0-1), and the test passes when
    /// at most `max` percent of the pixels changed. Any change is drawn in red
    /// in diff_<name>.png beside the baseline, as `tinker ctl diff` draws it.
    /// Answers `{name, passed, percent, tolerance, max, differing_pixels,
    /// total_pixels, diff}`, `diff` being that image's path or null.
    fn check_against_baseline(
        tester: &VisualTester,
        test_name: &str,
        current: &image::RgbaImage,
        tolerance: f64,
        max: f64,
    ) -> Result<serde_json::Value, String> {
        let baseline = tester.load_baseline_pixels(test_name)
            .map_err(|e| format!("Failed to load baseline '{}': {}", test_name, e))?;
        let result = tester.compare_images(&baseline, current, tolerance)
            .map_err(|e| format!("Failed to compare with baseline: {}", e))?;
        let diff = result.diff_image
            .map(|data| tester.save_encoded(&data, &visual::ScreenshotFormat::PNG, &format!("diff_{}", test_name)))
            .transpose()
            .map_err(|e| format!("Failed to save the diff image: {}", e))?;
        let percent = result.difference_percentage * 100.0;
        Ok(serde_json::json!({
            "name": test_name,
            "passed": percent <= max,
            "percent": percent,
            "tolerance": tolerance,
            "max": max,
            "differing_pixels": result.differing_pixels,
            "total_pixels": result.total_pixels,
            "diff": diff,
        }))
    }

    /// Execute JavaScript in the active WebView and return result
    /// Allocate a fresh JavaScript execution request id.
    pub fn alloc_js_id(&self) -> u64 {
        self.next_js_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Evaluate `script` in the active page and arrange for its result to be
    /// posted back via IPC, tagged with `id`. Non-blocking: the result is
    /// delivered asynchronously to whoever registered `id` in `pending_js`.
    ///
    /// The script is run through `eval`, so its value is the completion value of
    /// its last expression (matching the convention used by the DOM inspector's
    /// generated snippets). Must be called on the UI thread (where the WebView
    /// lives), e.g. from the command pump.
    pub fn dispatch_js(&self, id: u64, script: &str) {
        let active = self.tabs.lock().ok().and_then(|tabs| tabs.get_active_tab().map(|t| t.id));
        let Some((tab, view)) = active.and_then(|tab| self.view_for(tab).map(|view| (tab, view))) else {
            self.resolve_js(id, Err("No content view available".to_string()));
            return;
        };
        let wrapped = js_bridge_script(id, &self.expect_reply(id, Responder::Tab(tab)), script);
        let sent = match view.lock() {
            Ok(view) => view.evaluate_script(&wrapped).map_err(|e| format!("evaluate_script failed: {}", e)),
            Err(_) => Err("Failed to lock content view".to_string()),
        };
        if let Err(msg) = sent {
            error!("{}", msg);
            self.resolve_js(id, Err(msg));
        }
    }

    /// Request `id`'s script goes to `to`: only its answer counts. The token for the script to
    /// keep and hand back with it.
    fn expect_reply(&self, id: u64, to: Responder) -> String {
        let token = js::unguessable();
        let Ok(mut routes) = self.js_routes.lock() else { return token };
        // A script whose page went before it answered leaves its route behind.
        if routes.len() >= ROUTES_KEPT {
            let mut waiting: HashSet<u64> = self.pending_js.lock().map(|p| p.keys().copied().collect()).unwrap_or_default();
            waiting.extend(self.js_callbacks.lock().map(|c| c.keys().copied().collect::<Vec<u64>>()).unwrap_or_default());
            routes.retain(|id, _| waiting.contains(id));
        }
        routes.insert(id, Route { to, token: token.clone() });
        token
    }

    /// An answer to request `id` from webview `from` over IPC, carrying `token`: resolved if it's
    /// the answer of the script that went there, else refused. A page can post any id it likes,
    /// and the first answer is the one a caller gets.
    fn resolve_js_from(&self, from: Responder, id: u64, token: Option<&str>, result: Result<String, String>) {
        let asked_there = self.js_routes.lock().map(|mut routes| match routes.get(&id) {
            Some(route) if route.to == from && token == Some(route.token.as_str()) => {
                routes.remove(&id);
                None
            }
            Some(route) => Some(route.to == from),
            None => Some(false),
        });
        let asked_there = match asked_there {
            Ok(None) => return self.resolve_js(id, result),
            Ok(Some(asked_there)) => asked_there,
            Err(_) => false,
        };
        let count = self.refused_replies.fetch_add(1, Ordering::Relaxed) + 1;
        let (who, what) = match (from, asked_there) {
            (Responder::Tab(id), false) => (id, "a reply it wasn't asked for"),
            (Responder::Tab(id), true) => (id, "a reply that isn't its script's"),
            (Responder::Chrome(key), false) => (key, "a reply its chrome wasn't asked for"),
            (Responder::Chrome(key), true) => (key, "a reply its chrome's script didn't send"),
        };
        let why = if asked_there { "not its script's answer (a frame's, or the next page's)" } else { "it wasn't asked there" };
        // Once per tab (or window) and reason at warn; a page can post these as fast as it likes.
        if self.refused.lock().is_ok_and(|mut refused| refused.insert((who, what))) {
            warn!("Ignoring a reply to request {} from {}: {} ({} refused so far; again: at debug)", id, from, why, count);
        } else {
            debug!("Ignoring a reply to request {} from {}: {} ({} refused so far)", id, from, why, count);
        }
    }

    /// Requests whose answer only `gone` could have given: it closed.
    fn forget_replies_from(&self, gone: impl Fn(&Responder) -> bool) {
        if let Ok(mut routes) = self.js_routes.lock() {
            routes.retain(|_, route| !gone(&route.to));
        }
    }

    /// Tab `id` closed: its requests, its document and its tokens go with it.
    fn forget_tab_replies(&self, id: usize) {
        self.forget_replies_from(|to| *to == Responder::Tab(id));
        if let Ok(mut documents) = self.documents.lock() {
            documents.remove(&id);
        }
        if let Ok(mut tokens) = self.mirror_tokens.lock() {
            tokens.remove(&id);
        }
        if let Ok(mut tokens) = self.page_tokens.lock() {
            tokens.remove(&id);
        }
    }

    /// How many documents tab `id` has committed: which one it shows.
    fn document_of(&self, id: usize) -> u64 {
        self.documents.lock().ok().and_then(|documents| documents.get(&id).map(|d| d.seq)).unwrap_or(0)
    }

    /// The URL of the document tab `id` last committed, as WebKit reported it then. None before
    /// the first.
    fn committed_url(&self, id: usize) -> Option<String> {
        self.documents.lock().ok().and_then(|documents| documents.get(&id).map(|d| d.url.clone())).filter(|url| !url.is_empty())
    }

    /// Tab `id` committed a new document at `url` (WebKit's didCommitNavigation). A pane of a
    /// mirroring split has its role settled again: one that came onto one of Tinker's pages is
    /// out of mirroring, one that left one is back in.
    fn new_document(&self, id: usize, url: &str) {
        if let Ok(mut documents) = self.documents.lock() {
            let document = documents.entry(id).or_default();
            document.seq += 1;
            document.url = url.to_string();
        }
        let window = self.tabs.lock().ok().and_then(|tabs| tabs.window_of(id));
        if let Some(window) = window.filter(|window| self.mirror.lock().is_ok_and(|m| m.is_on(*window))) {
            self.sync_mirror(window);
        }
    }

    /// WebKit's current URL for tab `id`'s main frame, never a URL a page reports. Current, not
    /// committed: it moves to the page being loaded as soon as a load starts, while the page
    /// being left still runs (shown_url is that one's). None while it can't be read: nothing
    /// trusts a page it can't see.
    fn main_frame_url(&self, id: usize) -> Option<String> {
        #[cfg(test)]
        if let Some(url) = test_pages::main_frame(id) {
            return Some(url);
        }
        let view = self.view_for(id)?;
        let url = view.try_lock().ok()?.url().ok();
        url
    }

    /// The URL of the document tab `id` shows, the one whose messages arrive: the last WebKit
    /// committed there, or before any, WebKit's current URL. On Linux the current URL: there a
    /// message's sender is WebKitGTK's current URI for the tab, never its frame's.
    fn shown_url(&self, id: usize) -> Option<String> {
        #[cfg(not(target_os = "linux"))]
        if let Some(url) = self.committed_url(id) {
            return Some(url);
        }
        self.main_frame_url(id)
    }

    /// Is message `data` from one of Tinker's own pages? The frame that sent it (`sender`, as wry
    /// reports it), WebKit's current URL for the tab and the document it last committed must all
    /// be Tinker's: the current URL alone can be the page a web page is navigating to, the sender
    /// alone a frame of Tinker's in a web page, and on Linux, where the sender is the tab's
    /// current URI, only the commit tells the page being loaded from the one that runs. And it
    /// carries a token one of Tinker's pages in the tab was served with, which no web page can
    /// read: an older WebKit named the window's page as the sender of a message posted through a
    /// handler kept from its page before.
    fn from_tinker_page(&self, id: usize, sender: &str, data: &serde_json::Value) -> bool {
        newtab::is_newtab_url(sender)
            && self.main_frame_url(id).is_some_and(|url| newtab::is_newtab_url(&url))
            && self.committed_url(id).is_none_or(|url| newtab::is_newtab_url(&url))
            && data["token"].as_str().is_some_and(|token| {
                self.page_tokens.lock().is_ok_and(|tokens| tokens.get(&id).is_some_and(|served| served.iter().any(|t| t == token)))
            })
    }

    /// Might tab `id` show one of Tinker's pages or a compare report? By the document it
    /// committed or the one WebKit is loading there, whichever says so.
    fn on_tinker_page(&self, id: usize) -> bool {
        self.main_frame_url(id).is_some_and(|url| newtab::is_tinker_url(&url)) || self.committed_url(id).is_some_and(|url| newtab::is_tinker_url(&url))
    }

    /// May a mirrored event go into tab `id`'s page? A web page's, seen: never one of Tinker's,
    /// whose buttons open tabs in signed-in jars and import cookies, and which would ask for
    /// them as itself.
    fn can_follow(&self, id: usize) -> bool {
        self.main_frame_url(id).is_some() && !self.on_tinker_page(id)
    }

    /// Run `script` in tab `id`'s page.
    fn eval_in_tab(&self, id: usize, script: &str) -> Result<(), String> {
        #[cfg(test)]
        test_pages::record(id, script);
        let view = self.view_for(id).ok_or("its page is gone")?;
        let view = view.lock().map_err(|_| "its page is busy".to_string())?;
        view.evaluate_script(script).map_err(|e| format!("evaluate_script failed: {e}"))
    }

    /// Resolve a pending JavaScript request by id, delivering its result to the
    /// awaiting caller (if still present). No-op if the id is unknown (e.g. the
    /// caller timed out, or the request was fire-and-forget).
    pub fn resolve_js(&self, id: u64, result: Result<String, String>) {
        if let Ok(mut routes) = self.js_routes.lock() {
            routes.remove(&id);
        }
        let waiter = self.pending_js.lock().ok().and_then(|mut pending| pending.remove(&id));
        if let Some(tx) = waiter {
            let _ = tx.send(result);
            return;
        }
        // Run the callback after its lock is released: it may dispatch more.
        let callback = self.js_callbacks.lock().ok().and_then(|mut callbacks| callbacks.remove(&id));
        if let Some(callback) = callback {
            callback(result);
        }
    }

    /// Run `script` in the active page and hand its result to `then`, here on
    /// the UI thread. For commands nobody is waiting on.
    fn dispatch_js_then(&self, script: &str, then: impl FnOnce(Result<String, String>) + 'static) {
        let id = self.alloc_js_id();
        if let Ok(mut callbacks) = self.js_callbacks.lock() {
            callbacks.insert(id, Box::new(then));
        }
        self.dispatch_js(id, script);
    }

    /// Convert an incoming selector JSON into an `ElementSelector`. Accepts both
    /// the public `{type, value}` form (used by the API/MCP) and the native
    /// `{css|xpath|text}` form the DOM inspector expects.
    fn parse_element_selector(value: serde_json::Value) -> Result<ElementSelector, String> {
        if let (Some(kind), Some(val)) = (
            value.get("type").and_then(|v| v.as_str()),
            value.get("value").and_then(|v| v.as_str()),
        ) {
            let mut sel = ElementSelector {
                css: None, xpath: None, text: None, attributes: None, index: None,
            };
            match kind {
                "css" => sel.css = Some(val.to_string()),
                "xpath" => sel.xpath = Some(val.to_string()),
                "text" => sel.text = Some(val.to_string()),
                other => return Err(format!("Unknown selector type: {}", other)),
            }
            return Ok(sel);
        }
        serde_json::from_value::<ElementSelector>(value)
            .map_err(|e| format!("Invalid selector: {}", e))
    }

    /// Outline the first element matching `selector` in the active page.
    pub fn highlight_element(&self, selector: &ElementSelector, color: Option<&str>) -> Result<(), String> {
        let js_code = self.dom_inspector.lock()
            .map_err(|_| "Failed to lock DOM inspector".to_string())?
            .highlight_element(selector, color);
        // Fire-and-forget: nobody waits on this id.
        self.dispatch_js(self.alloc_js_id(), &js_code);
        // debug: the caller's selector, whose text match is often copied from the page.
        debug!("Highlighting element: {:?}", selector);
        Ok(())
    }

    /// Start performance monitoring
    pub fn start_performance_monitoring(&self) -> Result<(), String> {
        if let Ok(mut monitor) = self.performance_monitor.lock() {
            monitor.start_monitoring();
            info!("Performance monitoring started");

            // Publish event
            self.publish_event(BrowserEvent::CommandExecuted {
                command: "start_performance_monitoring".to_string(),
                success: true,
            }).ok();

            Ok(())
        } else {
            Err("Failed to lock performance monitor".to_string())
        }
    }

    /// Stop performance monitoring
    pub fn stop_performance_monitoring(&self) -> Result<(), String> {
        if let Ok(mut monitor) = self.performance_monitor.lock() {
            monitor.stop_monitoring();
            info!("Performance monitoring stopped");

            // Publish event
            self.publish_event(BrowserEvent::CommandExecuted {
                command: "stop_performance_monitoring".to_string(),
                success: true,
            }).ok();

            Ok(())
        } else {
            Err("Failed to lock performance monitor".to_string())
        }
    }

    /// Run the performance collection script in the active page and publish
    /// the event `make` builds from what it reports.
    fn publish_performance(&self, make: fn(serde_json::Value) -> BrowserEvent) {
        // Tinker's own failure, said here: the one below answers with the page's words.
        if self.active_view().is_none() {
            warn!("Performance collection failed: no content view");
            return;
        }
        let script = self.performance_monitor.lock()
            .map(|monitor| monitor.generate_collection_script())
            .unwrap_or_default();
        let engine = self.clone();
        self.dispatch_js_then(&script, move |result| {
            match result.map(|raw| serde_json::from_str(&raw)) {
                Ok(Ok(metrics)) => { engine.publish_event(make(metrics)).ok(); }
                Ok(Err(e)) => warn!("Performance collection sent back unparseable JSON: {}", e),
                // What the page threw, or a jsResult any page script can forge.
                Err(_) => warn!("Performance collection failed in the page"),
            }
        });
    }

    /// Get performance summary
    pub fn get_performance_summary(&self) -> Result<serde_json::Value, String> {
        if let Ok(monitor) = self.performance_monitor.lock() {
            let summary = monitor.get_summary();
            Ok(serde_json::to_value(summary)
                .map_err(|e| format!("Failed to serialize performance summary: {}", e))?)
        } else {
            Err("Failed to lock performance monitor".to_string())
        }
    }

    /// Start JavaScript profiling
    pub fn start_js_profiling(&self, script_url: String) -> Result<String, String> {
        if let Ok(mut monitor) = self.performance_monitor.lock() {
            let profile_id = monitor.start_js_profile(script_url);
            info!("Started JavaScript profiling: {}", profile_id);
            Ok(profile_id)
        } else {
            Err("Failed to lock performance monitor".to_string())
        }
    }

    /// Stop JavaScript profiling
    pub fn stop_js_profiling(&self) -> Result<Option<JavaScriptProfile>, String> {
        if let Ok(mut monitor) = self.performance_monitor.lock() {
            let profile = monitor.stop_js_profile();
            if let Some(ref p) = profile {
                info!("Stopped JavaScript profiling: {} ({}ms)", p.id, p.duration);
            }
            Ok(profile)
        } else {
            Err("Failed to lock performance monitor".to_string())
        }
    }

    /// Add a custom performance marker
    pub fn add_performance_marker(&self, name: String, metadata: Option<HashMap<String, String>>) -> Result<(), String> {
        if let Ok(mut monitor) = self.performance_monitor.lock() {
            monitor.add_marker(name, metadata);
            Ok(())
        } else {
            Err("Failed to lock performance monitor".to_string())
        }
    }

    /// Add a custom performance measure; returns its duration in milliseconds.
    pub fn add_performance_measure(&self, name: String, start_mark: String, end_mark: String) -> Result<f64, String> {
        let mut monitor = self.performance_monitor.lock()
            .map_err(|_| "Failed to lock performance monitor".to_string())?;
        monitor.add_measure(name, start_mark, end_mark)
            .map_err(|e| e.to_string())?;
        monitor.get_measures().last()
            .map(|measure| measure.duration)
            .ok_or_else(|| "The measure was not kept".to_string())
    }

    /// Start console monitoring
    pub fn start_console_monitoring(&self) -> Result<(), String> {
        if let Ok(mut monitor) = self.console_monitor.lock() {
            // Every page already reports its console (content_init.js); this
            // only decides whether the monitor keeps what arrives.
            monitor.start_monitoring();
            info!("Console monitoring started");
            Ok(())
        } else {
            Err("Failed to lock console monitor".to_string())
        }
    }

    /// Stop console monitoring
    pub fn stop_console_monitoring(&self) -> Result<(), String> {
        if let Ok(mut monitor) = self.console_monitor.lock() {
            monitor.stop_monitoring();
            info!("Console monitoring stopped");
            Ok(())
        } else {
            Err("Failed to lock console monitor".to_string())
        }
    }

    /// Get console logs, optionally filtered by level
    pub fn get_console_logs(&self, level: Option<ConsoleLevel>) -> Result<Vec<ConsoleMessage>, String> {
        if let Ok(monitor) = self.console_monitor.lock() {
            Ok(monitor.get_messages(level))
        } else {
            Err("Failed to lock console monitor".to_string())
        }
    }

    /// Clear console logs
    pub fn clear_console_logs(&self) -> Result<(), String> {
        if let Ok(mut monitor) = self.console_monitor.lock() {
            monitor.clear();
            Ok(())
        } else {
            Err("Failed to lock console monitor".to_string())
        }
    }

    /// Set console filter level
    pub fn set_console_filter(&self, level: Option<ConsoleLevel>) -> Result<(), String> {
        if let Ok(mut monitor) = self.console_monitor.lock() {
            monitor.set_filter(level);
            Ok(())
        } else {
            Err("Failed to lock console monitor".to_string())
        }
    }

    /// Handle a command from the tab bar UI (sent over the mpsc channel by the
    /// TabBar webview's IPC handler).
    fn handle_tab_command(&mut self, cmd: TabCommand) -> Result<(), WebViewError> {
        match cmd {
            TabCommand::Create { url, jar } => {
                // The + button sends no URL: open the control center.
                let url = if url.is_empty() { newtab::NEWTAB_URL.to_string() } else { url };
                self.create_tab_in(&url, jar.as_deref())?;
            }
            TabCommand::TabMenu { id, x, y } => self.show_tab_menu(id, x, y),
            TabCommand::Close { id } => { self.close_tab(id)?; }
            TabCommand::CloseActive => {
                let active = self.tabs.lock().ok().and_then(|tabs| tabs.get_active_tab().map(|t| t.id));
                if let Some(id) = active {
                    self.close_tab(id)?;
                }
            }
            TabCommand::Switch { id } => { self.switch_to_tab(id)?; }
            TabCommand::SelectIndex { index } => {
                // Cmd+1..9 count in the focused window's strip.
                let id = self.tabs.lock().ok().and_then(|tabs| tabs.tabs_in(tabs.focused_window()).get(index).map(|t| t.id));
                if let Some(id) = id {
                    self.switch_to_tab(id)?;
                }
            }
            TabCommand::Navigate { url } => self.navigate_mirrored(&url).map_err(WebViewError::GenericError)?,
            TabCommand::Back => self.step_mirrored(Step::Back).map_err(WebViewError::GenericError)?,
            TabCommand::Forward => self.step_mirrored(Step::Forward).map_err(WebViewError::GenericError)?,
            TabCommand::Reload => self.step_mirrored(Step::Reload).map_err(WebViewError::GenericError)?,
            TabCommand::ToggleMirror => {
                debug!("Toolbar: toggle mirror");
                self.set_mirror(None)?
            }
            TabCommand::CompareTick { at_ms } => self.compare_tick(at_ms),
            TabCommand::CompareStepDone { run, seq, verdict, notes } => self.compare_step_done(&run, seq, verdict, notes),
            TabCommand::CompareWritten { run, steps, counts } => self.compare_written(&run, steps, counts),
            TabCommand::SplitMenu { x, y } => self.show_options_menu(OptionsMenu::Split, x, y),
            TabCommand::MirrorMenu { x, y } => self.show_options_menu(OptionsMenu::Mirror, x, y),
            TabCommand::MirrorHover { on } => self.set_mirror_hover(on),
            TabCommand::MirrorDelay { ms } => self.set_mirror_delay(ms),
            TabCommand::MirrorSpread { px, ms } => self.set_mirror_spread(px, ms),
            TabCommand::OpenSettings => {
                // Reuse a control center that's already open (the active one
                // first) rather than stacking a new one per click.
                let open = self.tabs.lock().ok().and_then(|tabs| {
                    tabs.get_active_tab()
                        .filter(|t| newtab::is_newtab_url(&t.url))
                        .or_else(|| tabs.get_all_tabs().into_iter().find(|t| newtab::is_newtab_url(&t.url)))
                        .map(|t| t.id)
                });
                match open {
                    Some(id) => {
                        self.switch_to_tab(id)?;
                        self.navigate(newtab::SETTINGS_URL).map_err(WebViewError::GenericError)?;
                    }
                    None => { self.create_tab(newtab::SETTINGS_URL)?; }
                }
            }
            TabCommand::OpenCookies => {
                // Reuse an open cookies page rather than stacking another.
                let open = self.tabs.lock().ok().and_then(|tabs| {
                    tabs.get_all_tabs().into_iter().find(|t| newtab::is_cookies_url(&t.url)).map(|t| t.id)
                });
                match open {
                    Some(id) => self.switch_to_tab(id)?,
                    None => { self.create_tab(newtab::COOKIES_URL)?; }
                }
            }
            TabCommand::ChromeJsResult { window, id, token, outcome } => self.resolve_js_from(Responder::Chrome(window), id, token.as_deref(), outcome),
            TabCommand::FocusAddress => {
                if let Some(ref tab_bar) = self.tab_bar {
                    tab_bar.focus_address_bar(self.focused_window());
                }
            }
            TabCommand::FocusWindow { window } => {
                if let Ok(mut tabs) = self.tabs.lock() {
                    tabs.set_focused(window);
                }
            }
            TabCommand::NewWindow => {
                self.create_tab_full(newtab::NEWTAB_URL, None, Some(None))?;
            }
            TabCommand::SplitView { count, rows } => {
                let axis = if rows { tabs::SplitAxis::Rows } else { tabs::SplitAxis::Columns };
                self.split_view(count, axis)?;
            }
            TabCommand::SplitWith { id } => self.split_with(id)?,
            TabCommand::RemoveFromSplit { id } => {
                if let Ok(mut tabs) = self.tabs.lock() {
                    tabs.remove_from_split(id);
                }
                self.update_tab_visibility()?;
            }
            TabCommand::ToggleSplit => {
                debug!("Toolbar: toggle split");
                let window = self.focused_window();
                let showing = self.tabs.lock().map(|t| t.showing_split(window).is_some()).unwrap_or(false);
                self.split_view(if showing { 0 } else { 2 }, tabs::SplitAxis::Columns)?;
            }
            TabCommand::NextTab => self.cycle_tab(1)?,
            TabCommand::PreviousTab => self.cycle_tab(-1)?,
            TabCommand::MoveToWindow { id, window, at } => {
                // Dragged out and dropped on another window's toolbar or tab
                // strip: it joins that window; anywhere else, a new one.
                let window = match (window, at) {
                    (None, Some(point)) => {
                        let from = self.tabs.lock().ok().and_then(|t| t.window_of(id));
                        self.window_strip_at(point, from)
                    }
                    (window, _) => window,
                };
                self.move_tab_to_window(id, window, at)?;
            }
            TabCommand::ReopenClosed => {
                let closed = self.closed_tabs.lock().ok().and_then(|mut closed| closed.pop());
                if let Some((url, jar)) = closed {
                    self.create_tab_in(&url, jar.as_deref())?;
                }
            }
            TabCommand::ZoomIn => self.zoom_active(|level| tab_ui::zoom_step(level, true)),
            TabCommand::ZoomOut => self.zoom_active(|level| tab_ui::zoom_step(level, false)),
            TabCommand::ZoomReset => self.zoom_active(|_| 1.0),
            TabCommand::ToggleDevTools => {
                if let Some(view) = self.active_view() {
                    if let Ok(view) = view.lock() {
                        if view.is_devtools_open() {
                            view.close_devtools();
                        } else {
                            view.open_devtools();
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Set the active tab's page zoom to `next(current)`.
    fn zoom_active(&self, next: impl Fn(f64) -> f64) {
        let Some(id) = self.tabs.lock().ok().and_then(|tabs| tabs.get_active_tab().map(|t| t.id)) else {
            return;
        };
        let Some(view) = self.view_for(id) else { return };
        let Ok(mut levels) = self.zoom_levels.lock() else { return };
        let level = next(levels.get(&id).copied().unwrap_or(1.0));
        let applied = view.lock().map(|view| view.zoom(level));
        match applied {
            Ok(Ok(())) => {
                debug!("Zoom tab {} to {}", id, level);
                if (level - 1.0).abs() < 0.001 {
                    levels.remove(&id);
                } else {
                    levels.insert(id, level);
                }
            }
            Ok(Err(e)) => error!("Failed to zoom tab {}: {}", id, e),
            Err(_) => error!("Failed to lock tab {}'s webview to zoom it", id),
        }
    }

    fn handle_command(&mut self, cmd: BrowserCommand) -> Result<(), WebViewError> {
        match cmd {
            BrowserCommand::CreateTab { url, jar, seed, window, reply } => {
                // A user-requested tab becomes the active one, like Ctrl+T; no
                // URL opens the control center, like the + button.
                let url = if url.is_empty() { newtab::NEWTAB_URL.to_string() } else { url };
                self.create_tab_command(url, jar, seed, window, reply);
            }
            BrowserCommand::MoveTab { id, window, reply } => {
                let moved = parse_window(&window)
                    .map_err(WebViewError::TabError)
                    .and_then(|to| self.move_tab_to_window(id, to, None));
                if let Some(reply) = reply {
                    let to = self.tabs.lock().ok().and_then(|t| t.window_of(id));
                    self.resolve_js(reply, moved.map(|_| serde_json::json!({ "id": id, "window": to }).to_string()).map_err(|e| e.to_string()));
                }
            }
            BrowserCommand::GoBack => self.step_mirrored(Step::Back).map_err(WebViewError::GenericError)?,
            BrowserCommand::GoForward => self.step_mirrored(Step::Forward).map_err(WebViewError::GenericError)?,
            BrowserCommand::Reload => self.step_mirrored(Step::Reload).map_err(WebViewError::GenericError)?,
            BrowserCommand::ListTabs { id } => {
                self.resolve_js(id, Ok(self.tabs_json().to_string()));
            }
            BrowserCommand::ListWindows { id } => {
                self.resolve_js(id, Ok(self.windows_json().to_string()));
            }
            BrowserCommand::Split { id, request } => {
                let result = self.split_request(&request).map(|v| v.to_string());
                self.resolve_js(id, result);
            }
            BrowserCommand::Mirror { id, request } => {
                let result = self.mirror_request(&request).map(|v| v.to_string());
                self.resolve_js(id, result);
            }
            BrowserCommand::Compare { id, request } => {
                let result = self.compare_request(&request).map(|v| v.to_string());
                self.resolve_js(id, result);
            }
            BrowserCommand::ListKeys { id } => {
                self.reload_shortcuts_if_changed();
                let keys = self.shortcuts.lock().map(|s| s.to_json()).map_err(|_| "Failed to lock shortcuts".to_string());
                self.resolve_js(id, keys.map(|k| k.to_string()));
            }
            // The event loop handles Quit before it gets here.
            BrowserCommand::Quit => {}
            BrowserCommand::Cookies { id, request } => {
                let pending = self.pending_js.clone();
                let reply = move |result: Result<serde_json::Value, String>| {
                    if let Ok(mut pending) = pending.lock() {
                        if let Some(tx) = pending.remove(&id) {
                            let _ = tx.send(result.map(|v| v.to_string()));
                        }
                    }
                };
                self.cookie_request(request, Box::new(reply));
            }
            BrowserCommand::CloseTab { id } => {
                self.close_tab(id)?;
            }
            BrowserCommand::SwitchTab { id } => {
                self.switch_to_tab(id)?;
            }
            BrowserCommand::Navigate { url } => {
                // Same path as the address bar: history, address bar, events,
                // and a mirroring split's followers.
                self.navigate_mirrored(&url).map_err(WebViewError::GenericError)?;
            }
            BrowserCommand::RecordEvent { event } => {
                if let Ok(mut recorder) = self.recorder.lock() {
                    recorder.record_event(event);
                }
            }
            BrowserCommand::PlayEvent { event } => {
                if let Err(e) = self.execute_event(event) {
                    error!("Replay event execution failed: {}", e);
                }
            }
            BrowserCommand::TakeScreenshot { id, options } => {
                let screenshot_options = match options {
                    Some(opts) => match serde_json::from_value(opts) {
                        Ok(o) => o,
                        Err(e) => {
                            self.resolve_js(id, Err(format!("Invalid screenshot options: {}", e)));
                            return Ok(());
                        }
                    },
                    None => ScreenshotOptions::default(),
                };
                let pending = self.pending_js.clone();
                self.capture_screenshot(Some(screenshot_options), move |result| {
                    let reply = result.and_then(|shot| {
                        info!("Screenshot taken: {}x{}", shot.width, shot.height);
                        serde_json::to_string(&shot).map_err(|e| e.to_string())
                    });
                    if let Ok(mut pending) = pending.lock() {
                        if let Some(tx) = pending.remove(&id) {
                            let _ = tx.send(reply);
                        }
                    }
                });
            }
            BrowserCommand::CreateBaseline { test_name, options, id } => {
                let screenshot_options = if let Some(opts) = options {
                    serde_json::from_value(opts).unwrap_or_default()
                } else {
                    ScreenshotOptions::default()
                };

                let engine = self.clone();
                self.create_baseline(&test_name, Some(screenshot_options), move |result| {
                    match &result {
                        Ok(baseline) => info!("Baseline created: {}", baseline["path"].as_str().unwrap_or_default()),
                        Err(e) => error!("Baseline failed: {}", e),
                    }
                    if let Some(id) = id {
                        engine.resolve_js(id, result.map(|baseline| baseline.to_string()));
                    }
                });
            }
            BrowserCommand::RunVisualTest { test_name, tolerance, options, max, id } => {
                let screenshot_options = if let Some(opts) = options {
                    serde_json::from_value(opts).unwrap_or_default()
                } else {
                    ScreenshotOptions::default()
                };

                let name = test_name.clone();
                let engine = self.clone();
                let max = max.unwrap_or(Self::VISUAL_TEST_MAX_PERCENT);
                self.run_visual_test(&test_name, tolerance, max, Some(screenshot_options), move |result| {
                    match &result {
                        Ok(verdict) => info!("Visual test '{}' completed: {:.2}% difference",
                                             name, verdict["percent"].as_f64().unwrap_or_default()),
                        Err(e) => error!("Visual test '{}' failed: {}", name, e),
                    }
                    if let Some(id) = id {
                        engine.resolve_js(id, result.map(|verdict| verdict.to_string()));
                    }
                });
            }
            BrowserCommand::FindElement { id, selector } => {
                match Self::parse_element_selector(selector) {
                    Ok(element_selector) => {
                        let script = self.dom_inspector.lock()
                            .map(|insp| insp.find_element(&element_selector))
                            .unwrap_or_default();
                        self.dispatch_js(id, &script);
                    }
                    Err(e) => self.resolve_js(id, Err(e)),
                }
            }
            BrowserCommand::InteractElement { id, selector, interaction } => {
                match (
                    Self::parse_element_selector(selector),
                    serde_json::from_value::<InteractionType>(interaction)
                ) {
                    (Ok(element_selector), Ok(interaction_type)) => {
                        let script = self.dom_inspector.lock()
                            .map(|insp| insp.interact_with_element(&element_selector, &interaction_type))
                            .unwrap_or_default();
                        self.dispatch_js(id, &script);
                    }
                    (Err(e), _) => self.resolve_js(id, Err(e)),
                    (_, Err(e)) => self.resolve_js(id, Err(format!("Invalid interaction: {}", e))),
                }
            }
            BrowserCommand::HighlightElement { selector, color } => {
                if let Ok(element_selector) = serde_json::from_value::<ElementSelector>(selector) {
                    if let Err(e) = self.highlight_element(&element_selector, color.as_deref()) {
                        error!("Highlight failed: {}", e);
                    }
                }
            }
            BrowserCommand::WaitForCondition { .. } => {
                // A wait needs someone to tell, and polling here would freeze
                // the UI thread. POST /api/element/wait polls through the JS
                // bridge and answers.
                warn!("WaitForCondition has no reply over the event bus; use POST /api/element/wait");
            }
            BrowserCommand::GetPageInfo { id } => {
                let script = self.dom_inspector.lock()
                    .map(|insp| insp.get_page_info())
                    .unwrap_or_default();
                self.dispatch_js(id, &script);
            }
            BrowserCommand::ExecuteChromeJavaScript { id, script } => {
                match self.tab_bar.as_ref() {
                    Some(tab_bar) => {
                        let window = self.focused_window();
                        let token = self.expect_reply(id, Responder::Chrome(window));
                        if let Err(e) = tab_bar.evaluate(window, &js_bridge_script(id, &token, &script)) {
                            self.resolve_js(id, Err(e));
                        }
                    }
                    None => self.resolve_js(id, Err("No chrome (kiosk or headless)".to_string())),
                }
            }
            BrowserCommand::ExecuteJavaScript { id, script } => {
                debug!("Dispatching JavaScript execution request {}", id);
                self.dispatch_js(id, &script);
            }
            BrowserCommand::StartNetworkMonitoring => {
                if let Ok(mut monitor) = self.network_monitor.lock() {
                    monitor.start_monitoring();
                    info!("Network monitoring started");
                }
            }
            BrowserCommand::StopNetworkMonitoring => {
                if let Ok(mut monitor) = self.network_monitor.lock() {
                    monitor.stop_monitoring();
                    info!("Network monitoring stopped");
                }
            }
            BrowserCommand::GetNetworkStats => {
                if let Ok(monitor) = self.network_monitor.lock() {
                    let stats = monitor.get_stats();
                    // Counts: the top domains are hosts from customer traffic.
                    info!(
                        "Network stats: {} requests, {} failed, {} bytes, avg {:.0} ms, by status {:?}, {} domains",
                        stats.total_requests,
                        stats.failed_requests,
                        stats.total_bytes,
                        stats.avg_response_time,
                        stats.by_status_code,
                        stats.top_domains.len()
                    );
                }
            }
            BrowserCommand::ExportNetworkHAR => {
                if let Ok(monitor) = self.network_monitor.lock() {
                    if let Ok(har) = monitor.export_har() {
                        info!("Network HAR exported successfully");
                        // TODO: Save HAR to file or return via event
                    }
                }
            }
            BrowserCommand::AddNetworkFilter { filter } => {
                if let Ok(filter_obj) = serde_json::from_value::<NetworkFilter>(filter) {
                    if let Ok(mut monitor) = self.network_monitor.lock() {
                        monitor.add_filter(filter_obj);
                        info!("Network filter added");
                    }
                }
            }
            BrowserCommand::ClearNetworkFilters => {
                if let Ok(mut monitor) = self.network_monitor.lock() {
                    monitor.clear_filters();
                    info!("Network filters cleared");
                }
            }
            // Performance monitoring commands
            BrowserCommand::StartPerformanceMonitoring => {
                if let Ok(_) = self.start_performance_monitoring() {
                    info!("Performance monitoring started via command");
                }
            }
            BrowserCommand::StopPerformanceMonitoring => {
                if let Ok(_) = self.stop_performance_monitoring() {
                    info!("Performance monitoring stopped via command");
                }
            }
            BrowserCommand::CollectPerformanceMetrics { id } => {
                let script = self.performance_monitor.lock()
                    .map(|monitor| monitor.generate_collection_script())
                    .unwrap_or_default();
                self.dispatch_js(id, &script);
            }
            // Nobody waits on these: collect in the page, then publish.
            BrowserCommand::GetCoreWebVitals => self.publish_performance(|metrics| {
                BrowserEvent::CoreWebVitalsUpdated { vitals: performance_view(&metrics, PerformanceView::CoreWebVitals) }
            }),
            BrowserCommand::GetMemoryMetrics => self.publish_performance(|metrics| {
                BrowserEvent::MemoryMetricsUpdated { metrics: performance_view(&metrics, PerformanceView::Memory) }
            }),
            BrowserCommand::GetPerformanceSummary => self.publish_performance(|metrics| {
                BrowserEvent::PerformanceMetricsCollected { metrics: performance_view(&metrics, PerformanceView::Summary) }
            }),
            BrowserCommand::StartJSProfiling { script_url } => {
                if let Ok(profile_id) = self.start_js_profiling(script_url) {
                    self.publish_event(BrowserEvent::JSProfilingStarted { profile_id }).ok();
                }
            }
            BrowserCommand::StopJSProfiling => {
                if let Ok(Some(profile)) = self.stop_js_profiling() {
                    if let Ok(profile_json) = serde_json::to_value(&profile) {
                        self.publish_event(BrowserEvent::JSProfilingCompleted { profile: profile_json }).ok();
                    }
                }
            }
            BrowserCommand::AddPerformanceMarker { name, metadata } => {
                let meta_map = metadata.and_then(|v| {
                    if let serde_json::Value::Object(map) = v {
                        Some(map.into_iter()
                            .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_string())))
                            .collect())
                    } else {
                        None
                    }
                });

                if let Ok(_) = self.add_performance_marker(name.clone(), meta_map) {
                    self.publish_event(BrowserEvent::PerformanceMarkerAdded { name }).ok();
                }
            }
            BrowserCommand::AddPerformanceMeasure { name, start_mark, end_mark, id } => {
                let measured = self.add_performance_measure(name.clone(), start_mark, end_mark);
                if let Ok(duration) = measured {
                    self.publish_event(BrowserEvent::PerformanceMeasureAdded { name: name.clone(), duration }).ok();
                }
                if let Some(id) = id {
                    self.resolve_js(id, measured.map(|duration_ms| {
                        serde_json::json!({ "name": name, "duration_ms": duration_ms }).to_string()
                    }));
                }
            }
            // Console monitoring commands
            BrowserCommand::StartConsoleMonitoring => {
                if let Ok(_) = self.start_console_monitoring() {
                    info!("Console monitoring started via command");
                }
            }
            BrowserCommand::StopConsoleMonitoring => {
                if let Ok(_) = self.stop_console_monitoring() {
                    info!("Console monitoring stopped via command");
                }
            }
            BrowserCommand::GetConsoleLogs { level } => {
                let console_level = level.as_ref().and_then(|l| ConsoleLevel::from_str(l));
                if let Ok(logs) = self.get_console_logs(console_level) {
                    // Publish console messages as events
                    for log in logs {
                        self.publish_event(BrowserEvent::ConsoleMessage {
                            level: log.level.as_str().to_string(),
                            message: log.message,
                            timestamp: log.timestamp,
                            stack_trace: log.stack_trace,
                        }).ok();
                    }
                }
            }
            BrowserCommand::ClearConsoleLogs => {
                if let Ok(_) = self.clear_console_logs() {
                    self.publish_event(BrowserEvent::ConsoleCleared).ok();
                    info!("Console logs cleared via command");
                }
            }
            BrowserCommand::SetConsoleFilter { level } => {
                let console_level = level.as_ref().and_then(|l| ConsoleLevel::from_str(l));
                if let Ok(_) = self.set_console_filter(console_level) {
                    info!("Console filter set via command");
                }
            }
            // Recording/Replay commands
            BrowserCommand::StartRecording { name, start_url } => {
                if let Ok(_) = self.start_recording(name, start_url) {
                    info!("Recording started via command");
                }
            }
            BrowserCommand::StopRecording => {
                if let Ok(_) = self.stop_recording() {
                    info!("Recording stopped via command");
                }
            }
            BrowserCommand::PauseRecording => {
                if let Ok(_) = self.pause_recording() {
                    info!("Recording paused via command");
                }
            }
            BrowserCommand::ResumeRecording => {
                if let Ok(_) = self.resume_recording() {
                    info!("Recording resumed via command");
                }
            }
            BrowserCommand::SaveRecording { path, id } => {
                let saved = self.save_recording(&path)
                    .map(|saved| saved.to_string())
                    .map_err(|e| format!("Failed to save recording: {}", e));
                match &saved {
                    Ok(_) => info!("Recording saved via command"),
                    Err(e) => error!("{}", e),
                }
                if let Some(id) = id {
                    self.resolve_js(id, saved);
                }
            }
            BrowserCommand::LoadRecording { path } => {
                if let Ok(_) = self.load_recording(&path) {
                    info!("Recording loaded from: {}", path);
                }
            }
            BrowserCommand::AddRecordingAssertion { expected_state, description } => {
                if let Ok(_) = self.add_recording_assertion(expected_state, description) {
                    info!("Assertion added to recording via command");
                }
            }
            BrowserCommand::EnableRecordingSnapshots { interval_ms } => {
                if let Ok(_) = self.enable_recording_snapshots(interval_ms) {
                    info!("Recording snapshots enabled via command");
                }
            }
            BrowserCommand::StartPlayback => {
                if let Ok(_) = self.start_replay() {
                    info!("Playback started via command");
                }
            }
            BrowserCommand::StopPlayback => {
                if let Ok(_) = self.stop_replay() {
                    info!("Playback stopped via command");
                }
            }
            BrowserCommand::PausePlayback => {
                if let Ok(_) = self.pause_replay() {
                    info!("Playback paused via command");
                }
            }
            BrowserCommand::ResumePlayback => {
                if let Ok(_) = self.resume_replay() {
                    info!("Playback resumed via command");
                }
            }
            BrowserCommand::SeekPlayback { timestamp_ms } => {
                if let Ok(_) = self.seek_replay(timestamp_ms) {
                    info!("Playback seeked to {}ms via command", timestamp_ms);
                }
            }
            BrowserCommand::StepForward => {
                if let Ok(Some(event)) = self.step_forward_replay() {
                    // Play the event
                    if let Err(e) = self.execute_event(event) {
                        error!("Replay event execution failed: {}", e);
                    }
                }
            }
            BrowserCommand::StepBackward => {
                if let Ok(_) = self.step_backward_replay() {
                    info!("Stepped backward via command");
                }
            }
            BrowserCommand::SetPlaybackSpeed { speed } => {
                if let Ok(_) = self.set_replay_speed(speed) {
                    info!("Playback speed set to {}x via command", speed);
                }
            }
            BrowserCommand::SetPlaybackLoop { enable } => {
                if let Ok(_) = self.set_replay_loop(enable) {
                    info!("Playback loop set to {} via command", enable);
                }
            }
            BrowserCommand::GetPlaybackState => {
                if let Ok(state) = self.get_replay_state() {
                    info!("Playback state: {:?}", state);
                }
            }
        }
        Ok(())
    }

    /// A message from the page in tab `tab_id` (window.ipc.postMessage), sent by the frame whose
    /// URL is `sender` (wry's, from WebKit: not something the page says).
    fn handle_ipc_message(&self, tab_id: usize, sender: &str, msg: &str) -> Result<(), String> {
        // Any page can post anything over window.ipc, as often as it likes: not a Tinker failure,
        // and no way to fill the log's budget for warnings and errors.
        let Ok(data) = serde_json::from_str::<serde_json::Value>(msg) else {
            debug!("Ignoring an IPC message from tab {} that isn't JSON ({} bytes)", tab_id, msg.len());
            return Ok(());
        };
        // The page the tab shows speaks for it, until the next one commits; not the frames in it
        // (every frame can post, and Tinker's own scripts never do from one). Told apart by URL:
        // WebKit names the sending frame on macOS, WebView2 lets only the top document post,
        // and WebKitGTK names only the tab's URL, so on Linux a frame passes as its page.
        if !self.shown_url(tab_id).is_some_and(|page| same_origin(sender, &page)) {
            debug!("Ignoring an IPC message from tab {}: not from the page it shows ({} bytes)", tab_id, msg.len());
            return Ok(());
        }
        self.compare_on_ipc(tab_id, &data);

        match data["type"].as_str() {
            // The page moved: a load, or a single-page app's pushState or back/forward within
            // it. Where to is WebKit's to say; a URL the page names could be anyone's, and would
            // show in the address bar, the session and a recording.
            Some(kind @ ("pageLoaded" | "urlChanged" | "navigation")) => {
                if let Some(url) = self.main_frame_url(tab_id) {
                    self.sync_tab_url(tab_id, &url);
                    let event = if kind == "pageLoaded" { BrowserEvent::PageLoaded { url } } else { BrowserEvent::Navigation { url } };
                    self.publish_event(event)?;
                }
            }
            Some("titleChanged") => {
                if let Some(title) = data["title"].as_str() {
                    self.set_tab_title(tab_id, title);
                }
            }
            Some("console") => {
                self.record_console(&data);
            }
            Some("jsError") => {
                self.record_js_error(&data);
            }
            Some("netRequest") | Some("netResponse") | Some("netFailed") => {
                self.record_network(tab_id, &data);
            }
            Some("themeChanged") => {
                self.apply_site_theme(tab_id, sender, &data);
            }
            Some("setSetting") => {
                self.apply_setting(tab_id, sender, &data);
            }
            Some("cookies") => {
                self.cookie_request_from_page(tab_id, sender, &data);
            }
            Some("openTab") => {
                self.open_tab_from_page(tab_id, sender, &data);
            }
            Some("paneFocus") => {
                self.focus_pane(tab_id);
            }
            Some("mirror" | "mirrorResult") if !self.from_mirror_script(tab_id, &data) => {
                debug!("Ignoring a mirror message from tab {}: not its mirror script's", tab_id);
            }
            Some("mirror") => {
                self.mirror_event(tab_id, &data["evt"]);
            }
            Some("mirrorResult") => {
                self.mirror_result(tab_id, data["id"].as_u64().unwrap_or(0), &data["result"]);
            }
            Some("mirrorReady") => {
                self.mirror_ready(tab_id);
            }
            // compare_on_ipc above took them.
            Some("compareProbe") | Some("compareDoc") => {}
            Some("jsResult") => {
                let id = data["id"].as_u64().unwrap_or(0);
                let result = if data["ok"].as_bool().unwrap_or(false) {
                    // Pass through the JSON representation of the result value.
                    Ok(data["result"].to_string())
                } else {
                    Err(data["error"].as_str().unwrap_or("unknown JavaScript error").to_string())
                };
                self.resolve_js_from(Responder::Tab(tab_id), id, data["token"].as_str(), result);
            }
            // Any page can post over window.ipc, as often as it likes: the type is the page's
            // text, and neither is a Tinker failure.
            Some(type_) => {
                debug!("Ignoring an IPC message of unknown type from tab {} ({} bytes)", tab_id, type_.len());
            }
            None => {
                debug!("Ignoring an IPC message without a type from tab {}", tab_id);
            }
        }

        Ok(())
    }

    /// A page's console call (content_init.js), kept while console monitoring
    /// is on.
    fn record_console(&self, data: &serde_json::Value) {
        let level = data["level"].as_str().and_then(ConsoleLevel::from_str).unwrap_or(ConsoleLevel::Log);
        let mut message = ConsoleMessage::new(level, data["message"].as_str().unwrap_or("").to_string(), vec![]);
        message.source = data["url"].as_str().map(|url| console::ConsoleSource { url: url.to_string(), line: 0, column: 0 });
        let (level, text, timestamp) = (message.level.as_str().to_string(), message.message.clone(), message.timestamp);
        match self.console_monitor.lock() {
            Ok(mut monitor) if monitor.is_monitoring() => monitor.add_message(message),
            _ => return,
        }
        self.publish_event(BrowserEvent::ConsoleMessage { level, message: text, timestamp, stack_trace: None }).ok();
    }

    /// An uncaught error or unhandled rejection in a page, kept while console
    /// monitoring is on.
    fn record_js_error(&self, data: &serde_json::Value) {
        let text = |key: &str| data[key].as_str().unwrap_or("").to_string();
        let number = |key: &str| data[key].as_u64().unwrap_or(0) as u32;
        let error = JavaScriptError::new(
            text("message"), text("stack"), text("filename"), number("line"), number("column"), text("errorType"),
        );
        let event = BrowserEvent::JavaScriptError {
            message: error.message.clone(),
            stack: error.stack.clone(),
            filename: error.filename.clone(),
            line: error.line,
            column: error.column,
        };
        match self.console_monitor.lock() {
            Ok(mut monitor) if monitor.is_monitoring() => monitor.add_error(error),
            _ => return,
        }
        self.publish_event(event).ok();
    }

    /// A page's fetch or XMLHttpRequest (content_init.js reports method, URL,
    /// status, size and type; never headers or bodies). The network monitor
    /// keeps it while monitoring is on.
    fn record_network(&self, tab_id: usize, data: &serde_json::Value) {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
        // Page-local ids restart with every document; scope them to the tab. Only
        // content_init.js's `<seq>-<ms>` shape: any page can post these, and the id is logged.
        let page_id = data["id"].as_str()
            .filter(|id| id.len() <= 32 && id.bytes().all(|b| b.is_ascii_digit() || b == b'-'))
            .unwrap_or("");
        let id = format!("{}:{}", tab_id, page_id);
        let text = |key: &str| data[key].as_str().unwrap_or("").to_string();
        let Ok(mut monitor) = self.network_monitor.lock() else { return };
        let recorded = match data["type"].as_str() {
            Some("netRequest") => monitor.record_request(NetworkRequest {
                id,
                method: text("method"),
                url: text("url"),
                headers: HashMap::new(),
                body: None,
                timestamp: now,
                initiator: text("kind"),
                resource_type: text("kind"),
                blocked: false,
            }),
            Some("netResponse") => monitor.record_response(NetworkResponse {
                request_id: id,
                status_code: data["status"].as_u64().unwrap_or(0) as u16,
                status_text: text("statusText"),
                headers: HashMap::new(),
                body: None,
                timestamp: now,
                size: data["size"].as_u64().unwrap_or(0),
                from_cache: false,
                mime_type: text("mime"),
            }),
            _ => monitor.record_failure(&id, &text("error")),
        };
        if let Err(e) = recorded {
            debug!("Network event not recorded: {}", e);
        }
    }

    /// Open the cookie jar and its rules, sweep what the rules say should be
    /// gone (session cookies from last run included), and watch the store so
    /// block rules apply as cookies arrive.
    fn start_cookie_keeper(&self) {
        let Some(jar) = cookies::platform_jar(&self.profile) else {
            debug!("No cookie jar: {}", cookies::UNAVAILABLE);
            return;
        };
        let keeper = cookies::Keeper::new(
            jar,
            self.settings.clone(),
            Some(settings::default_settings_path()),
            self.profile.clone(),
        )
        .with_dirs(Some(cookies::profiles_dir()), cookies::default_fixture_dir());
        cookies::install(keeper.clone());
        keeper.sweep(cookies::Sweep::Boundary, None);
        #[cfg(target_os = "macos")]
        {
            let watcher = keeper.clone();
            let watched = cookies::watch_changes(self.profile.store_id, Box::new(move || watcher.on_store_change()));
            if let Err(e) = watched {
                warn!("Cookie block rules won't apply as cookies arrive: {}", e);
            }
            let keep = self.profile.ephemeral.then_some(self.profile.store_id).flatten();
            cookies::forget_old_ephemeral_stores(cookies::ephemeral_stores_path(), keep);
        }
        info!("Cookie jar: profile {}", self.profile.label());
    }

    /// The cookies page (tinker://newtab/cookies) asking for an operation.
    /// Only Tinker's own pages may; the answer goes back into the page.
    /// The control center's Jars card: a new tab in a jar, on the control
    /// center or an http(s) page. Only Tinker's own pages may ask.
    fn open_tab_from_page(&self, tab_id: usize, sender: &str, data: &serde_json::Value) {
        if !self.from_tinker_page(tab_id, sender, data) {
            self.refuse_untrusted(tab_id, "openTab");
            return;
        }
        let url = data["url"].as_str()
            .filter(|url| url.starts_with("https://") || url.starts_with("http://"))
            .unwrap_or(newtab::NEWTAB_URL)
            .to_string();
        let jar = data["jar"].as_str().map(str::to_string);
        if let Some(ref tab_bar) = self.tab_bar {
            tab_bar.send(TabCommand::Create { url, jar });
        }
    }

    /// A tab's right-click menu: duplicate, close, and open its page in
    /// another jar (or a new one).
    #[cfg(target_os = "macos")]
    fn show_tab_menu(&self, id: usize, x: f64, y: f64) {
        use menu::TabMenuItem::{Action, Header, Separator};
        use wry::WebViewExtMacOS;

        let Some((url, jar)) = self.tabs.lock().ok()
            .and_then(|tabs| tabs.get_tab(id).map(|t| (t.url.clone(), t.jar.clone())))
        else {
            return;
        };
        let jars_work = cookies::profiles_supported();
        let (alone, others) = self.tabs.lock().map(|tabs| {
            let here = tabs.window_of(id).unwrap_or(0);
            let others: Vec<(usize, String)> = tabs.windows().into_iter().filter(|w| *w != here)
                .map(|w| (w, tabs.active_tab_in(w).map(|t| if t.title.is_empty() { t.url.clone() } else { t.title.clone() }).unwrap_or_default()))
                .collect();
            (tabs.tabs_in(here).len() == 1, others)
        }).unwrap_or((true, Vec::new()));
        let mut items = vec![
            Action { title: "Duplicate Tab".into(), command: TabCommand::Create { url: url.clone(), jar: jar.clone() }, enabled: true, checked: false },
            Action { title: "Move Tab to New Window".into(), command: TabCommand::MoveToWindow { id, window: None, at: None }, enabled: !alone, checked: false },
        ];
        for (window, title) in others {
            let title: String = title.chars().take(40).collect();
            items.push(Action { title: format!("Move Tab to \u{201c}{}\u{201d}", title), command: TabCommand::MoveToWindow { id, window: Some(window), at: None }, enabled: true, checked: false });
        }
        let (active, split) = self.tabs.lock().map(|tabs| {
            let here = tabs.window_of(id).unwrap_or(0);
            (tabs.active_tab_in(here).map(|t| t.id), tabs.showing_split(here).map(|s| s.tabs.clone()))
        }).unwrap_or((None, None));
        let in_split = split.as_ref().is_some_and(|s| s.contains(&id));
        let room = split.as_ref().is_some_and(|s| s.len() < tabs::MAX_SPLIT_PANES);
        items.push(Action {
            title: if room { "Add to Split View".into() } else { "Split with Active Tab".into() },
            command: TabCommand::SplitWith { id },
            enabled: active != Some(id) && !in_split,
            checked: false,
        });
        if in_split {
            items.push(Action { title: "Remove from Split View".into(), command: TabCommand::RemoveFromSplit { id }, enabled: true, checked: false });
        }
        items.extend([
            Action { title: "Close Tab".into(), command: TabCommand::Close { id }, enabled: true, checked: false },
            Separator,
            Header("Open in Jar".into()),
            Action {
                title: format!("This window's jar ({})", self.profile.label()),
                command: TabCommand::Create { url: url.clone(), jar: None },
                enabled: jar.is_some(),
                checked: jar.is_none(),
            },
        ]);
        // The window's own profile is the entry above; "default" means
        // something else only when the window runs on another profile.
        let mut names = cookies::known_jars();
        names.retain(|name| Some(name) != self.profile.name.as_ref());
        if self.profile.name.is_some() || self.profile.ephemeral {
            names.insert(0, cookies::DEFAULT_JAR.to_string());
        }
        for name in names {
            let here = jar.as_deref() == Some(name.as_str());
            items.push(Action {
                title: name.clone(),
                command: TabCommand::Create { url: url.clone(), jar: Some(name) },
                enabled: jars_work && !here,
                checked: here,
            });
        }
        items.push(Separator);
        items.push(Action {
            title: "New Throwaway Jar".into(),
            command: TabCommand::Create { url: url.clone(), jar: Some(jars::TEMP_JAR.to_string()) },
            enabled: jars_work,
            checked: false,
        });
        items.push(Action {
            title: "New Jar…".into(),
            command: TabCommand::Create { url: newtab::jars_url(&url), jar: None },
            enabled: jars_work,
            checked: false,
        });

        let Some(ref tab_bar) = self.tab_bar else { return };
        // Held by retain, not by the lock: the menu runs a modal loop, and a
        // page reporting its title meanwhile needs the chrome's lock.
        let Some(view) = tab_bar.webview_for_tab(id as u32).and_then(|chrome| chrome.lock().ok().map(|chrome| chrome.webview())) else { return };
        menu::show_tab_menu(objc2::rc::Retained::as_ptr(&view) as cocoa::base::id, x, y, items);
    }

    #[cfg(not(target_os = "macos"))]
    fn show_tab_menu(&self, _id: usize, _x: f64, _y: f64) {}

    /// The split or mirror button's options for the focused window, as a
    /// native menu at (x, y) in its chrome (the button held or right-clicked).
    /// Each shows the current choice; picking one applies and saves it, as
    /// the Settings card would.
    #[cfg(target_os = "macos")]
    fn show_options_menu(&self, which: OptionsMenu, x: f64, y: f64) {
        use wry::WebViewExtMacOS;

        let window = self.focused_window();
        let (panes, rows) = self.tabs.lock()
            .map(|tabs| tabs.showing_split(window).map(|s| (s.tabs.len(), s.axis == tabs::SplitAxis::Rows)).unwrap_or((1, false)))
            .unwrap_or((1, false));
        let state = self.settings.lock()
            .map(|s| MirrorMenuState {
                panes,
                rows,
                on: false,
                hover: s.mirror_hover,
                delay_ms: s.mirror_delay_ms,
                spread_px: s.mirror_spread_px,
                spread_ms: s.mirror_spread_ms,
                seed: 0,
            });
        let Ok(mut state) = state else { return };
        if let Ok(mirror) = self.mirror.lock() {
            state.on = mirror.is_on(window);
            state.seed = mirror.seed();
        }
        let Some(ref tab_bar) = self.tab_bar else { return };
        // Held by retain, not by the lock: the menu runs a modal loop.
        let Some(view) = tab_bar.webview(window).and_then(|chrome| chrome.lock().ok().map(|chrome| chrome.webview())) else { return };
        debug!("Options menu {:?}: open", which);
        menu::show_tab_menu(objc2::rc::Retained::as_ptr(&view) as cocoa::base::id, x, y, options_menu_items(which, &state));
        debug!("Options menu {:?}: closed", which);
    }

    /// The same settings live on the control center's Settings card here.
    #[cfg(not(target_os = "macos"))]
    fn show_options_menu(&self, _which: OptionsMenu, _x: f64, _y: f64) {}

    /// A page that isn't Tinker's asked for `what`, which only Tinker's pages may have. A warning
    /// the first time a tab asks for it; any page can ask as often as it likes, so the rest at
    /// debug, where they can't fill the log's budget for warnings and errors.
    fn refuse_untrusted(&self, tab_id: usize, what: &'static str) {
        if self.refused.lock().map(|mut refused| refused.insert((tab_id, what))).unwrap_or(false) {
            warn!("Ignoring {} from tab {}: not a Tinker page (again: at debug)", what, tab_id);
        } else {
            debug!("Ignoring {} from tab {}: not a Tinker page", what, tab_id);
        }
    }

    fn cookie_request_from_page(&self, tab_id: usize, sender: &str, data: &serde_json::Value) {
        if !self.from_tinker_page(tab_id, sender, data) {
            self.refuse_untrusted(tab_id, "a cookie request");
            return;
        }
        let request_id = data["id"].clone();
        let document = self.document_of(tab_id);
        let engine = self.clone();
        let reply = move |result: Result<serde_json::Value, String>| {
            // The cookie store answers later. By then the tab may hold another document, one a
            // web page navigated it to: the answer (cookie values, say) goes only to the page
            // that asked, still Tinker's.
            let asked_here = engine.document_of(tab_id) == document
                && engine.main_frame_url(tab_id).is_some_and(|url| newtab::is_newtab_url(&url));
            if !asked_here {
                debug!("Dropping a cookies answer for tab {}: its page changed since it asked", tab_id);
                return;
            }
            let (ok, payload) = match result {
                Ok(value) => (true, value),
                Err(e) => (false, serde_json::Value::String(e)),
            };
            let script = js::call(COOKIE_REPLY, &[serde_json::json!(newtab::NEWTAB_ORIGIN), request_id, serde_json::json!(ok), payload]);
            if let Err(e) = engine.eval_in_tab(tab_id, &script) {
                warn!("Couldn't answer the cookies page: {}", e);
            }
        };
        // Jar operations and a request's `jar` are honoured here too.
        self.cookie_request(data["request"].clone(), Box::new(reply));
    }

    /// A settings switch on the new-tab page was flipped. Only that page may
    /// change settings.
    fn apply_setting(&self, tab_id: usize, sender: &str, data: &serde_json::Value) {
        if !self.from_tinker_page(tab_id, sender, data) {
            debug!("Ignoring setSetting from tab {}: not a Tinker page", tab_id);
            return;
        }
        match (data["key"].as_str(), &data["value"]) {
            (Some("unified_titlebar"), serde_json::Value::Bool(on)) => {
                let on = *on;
                let snapshot = match self.settings.lock() {
                    Ok(mut settings) => {
                        settings.unified_titlebar = on;
                        settings.clone()
                    }
                    Err(_) => return,
                };
                if let Err(e) = settings::save(&settings::default_settings_path(), &snapshot) {
                    warn!("Failed to save settings: {}", e);
                }
                self.set_unified_titlebar(on);
            }
            // A palette id to pin, or null to follow the site again.
            (Some("palette"), value) => {
                let id = match value {
                    serde_json::Value::Null => None,
                    serde_json::Value::String(id) if madness_themes::palette(id).is_some() => Some(id.clone()),
                    _ => {
                        warn!("Ignoring a palette that's neither a known palette's id nor null");
                        return;
                    }
                };
                let snapshot = match self.settings.lock() {
                    Ok(mut settings) => {
                        settings.palette = id.clone();
                        settings.clone()
                    }
                    Err(_) => return,
                };
                if let Err(e) = settings::save(&settings::default_settings_path(), &snapshot) {
                    warn!("Failed to save settings: {}", e);
                }
                self.wear_palette(id.as_deref());
            }
            (Some("mirror_hover"), serde_json::Value::Bool(on)) => self.set_mirror_hover(*on),
            (Some("mirror_delay_ms"), serde_json::Value::Number(ms)) => {
                self.set_mirror_delay(ms.as_u64().unwrap_or(0).min(u32::MAX as u64) as u32);
            }
            (Some("mirror_spread_px"), serde_json::Value::Number(px)) => {
                self.set_mirror_spread(Some(px.as_u64().unwrap_or(0).min(u32::MAX as u64) as u32), None);
            }
            (Some("mirror_spread_ms"), serde_json::Value::Number(ms)) => {
                self.set_mirror_spread(None, Some(ms.as_u64().unwrap_or(0).min(u32::MAX as u64) as u32));
            }
            (key, _) => warn!("Ignoring setting {:?}: unknown, or a value of the wrong type", key),
        }
    }

    /// Re-read ~/.tinker/keybindings.json if it changed since it was read, and
    /// rebuild the menu from it: a stat when nothing changed.
    fn reload_shortcuts_if_changed(&self) {
        let path = keymap::default_keybindings_path();
        if !self.shortcuts.lock().map(|s| s.is_stale(&path)).unwrap_or(false) {
            return;
        }
        let fresh = keymap::Shortcuts::load(&path);
        info!("Shortcuts: reloaded {}", path.display());
        for problem in &fresh.problems {
            warn!("Shortcuts: {}", problem);
        }
        #[cfg(target_os = "macos")]
        menu::install_macos_menu(&fresh.keymap);
        if let Ok(mut current) = self.shortcuts.lock() {
            *current = fresh;
        }
    }

    /// Dress the chrome in a pinned MadnessThemes palette; with none (or an id
    /// that no longer exists), in the site's last scheme, or the defaults.
    fn wear_palette(&self, id: Option<&str>) {
        let theme = match id.and_then(madness_themes::palette) {
            Some(palette) => Some(theme::from_palette(palette)),
            None => {
                if let Some(id) = id {
                    warn!("No palette {:?}; following madnessinteractive.cc", id);
                }
                theme::load(&theme::default_theme_path())
            }
        };
        info!("Chrome theme: {}", theme.as_ref().map(|t| t.scheme.as_str()).unwrap_or("(defaults)"));
        if let Some(ref tab_bar) = self.tab_bar {
            tab_bar.apply_theme(&theme.clone().unwrap_or_default());
        }
        if let Ok(mut current) = self.chrome_theme.lock() {
            *current = theme;
        }
    }

    /// Turn the macOS unified title bar on or off, live: restyle the window,
    /// make room for the traffic lights in the toolbar, and re-lay-out the
    /// webviews (the content area grows or shrinks by the title bar).
    pub fn set_unified_titlebar(&self, on: bool) {
        let keys = self.tab_bar.as_ref().map(|t| t.window_keys()).unwrap_or_default();
        for key in keys {
            self.set_unified_titlebar_in(key, on);
        }
        info!("Title bar: {}", if on { "unified" } else { "standard" });
    }

    /// The same, for window `key`.
    fn set_unified_titlebar_in(&self, key: usize, on: bool) {
        #[cfg(target_os = "macos")]
        {
            let standard = self.titlebar_standard.lock().ok().and_then(|s| *s);
            let window = self.tab_bar.as_ref().and_then(|t| t.window(key));
            let (Some(window), Some(standard)) = (window, standard) else {
                warn!("Can't change window {}'s title bar: window or button layout unknown", key);
                return;
            };
            let before = window.inner_size();
            let clearance = titlebar::apply(&window, on, standard);
            if let Some(ref tab_bar) = self.tab_bar {
                tab_bar.set_unified(key, on, clearance);
            }
            self.update_webview_bounds(key);
            debug!("Window {} title bar change: inner size {:?} -> {:?}, content {:?}",
                key, before, window.inner_size(), chrome_and_content_bounds(&window).1);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = (key, on);
    }

    /// The content page reported a madnessinteractive.cc color scheme. Believe
    /// it only if the content view really is on the site: ask WebKit for the
    /// main frame's URL rather than trusting the message, since any page can
    /// post one, and take it only from the site's own frame.
    fn apply_site_theme(&self, tab_id: usize, sender: &str, data: &serde_json::Value) {
        let on_site = theme::is_madness_url(sender) && self.main_frame_url(tab_id).is_some_and(|url| theme::is_madness_url(&url));
        if !on_site {
            debug!("Ignoring themeChanged from tab {}: not madnessinteractive.cc", tab_id);
            return;
        }
        let Some(new_theme) = theme::from_report(data) else {
            warn!("themeChanged had no usable colors");
            return;
        };
        if self.settings.lock().map(|s| s.palette.is_some()).unwrap_or(false) {
            // Pinned to a palette: remember the site's scheme for when the pin
            // comes off, but keep wearing the palette.
            if let Err(e) = theme::save(&theme::default_theme_path(), &new_theme) {
                warn!("Failed to save chrome theme: {}", e);
            }
            return;
        }
        let changed = match self.chrome_theme.lock() {
            Ok(mut current) if current.as_ref() != Some(&new_theme) => {
                *current = Some(new_theme.clone());
                true
            }
            _ => false,
        };
        if !changed {
            return;
        }
        info!("Chrome theme: {}", if new_theme.scheme.is_empty() { "(unnamed)" } else { &new_theme.scheme });
        if let Some(ref tab_bar) = self.tab_bar {
            tab_bar.apply_theme(&new_theme);
        }
        if let Err(e) = theme::save(&theme::default_theme_path(), &new_theme) {
            warn!("Failed to save chrome theme: {}", e);
        }
    }

    /// Follow a tab's page to wherever it actually landed (link clicks,
    /// redirects, back/forward, single-page-app routes) so the address bar,
    /// the tab and the saved session use the real URL.
    fn sync_tab_url(&self, id: usize, url: &str) {
        // A new webview's placeholder document; never let it overwrite a real URL.
        if url.is_empty() || url == "about:blank" {
            return;
        }
        let changed = match self.tabs.lock() {
            Ok(mut tabs) => {
                let active = tabs.is_active_tab(id);
                match tabs.get_tab_mut(id) {
                    Some(tab) if tab.url != url => {
                        tab.url = url.to_string();
                        Some(active)
                    }
                    _ => None,
                }
            }
            Err(_) => None,
        };
        if let Some(active) = changed {
            if let Some(ref tab_bar) = self.tab_bar {
                tab_bar.update_tab_url(id, url);
                if active {
                    tab_bar.update_address_bar(id, url);
                }
            }
            self.publish_event(BrowserEvent::TabUrlChanged { id, url: url.to_string() }).ok();
        }
    }

    /// The page in tab `id` changed its title.
    fn set_tab_title(&self, id: usize, title: &str) {
        let changed = match self.tabs.lock() {
            Ok(mut tabs) => match tabs.get_tab_mut(id) {
                Some(tab) if tab.title != title => {
                    tab.title = title.to_string();
                    true
                }
                _ => false,
            },
            Err(_) => false,
        };
        if !changed {
            return;
        }
        if let Some(ref tab_bar) = self.tab_bar {
            tab_bar.update_tab_title(id, title);
        }
        self.publish_event(BrowserEvent::TabTitleChanged { id, title: title.to_string() }).ok();
        self.publish_event(BrowserEvent::TitleChanged { title: title.to_string() }).ok();
    }

    /// Show the active tab's webview (building it the first time) and hide the
    /// rest, then point the chrome at the active tab. Switching never reloads:
    /// each tab keeps its page, scroll position, form state and history.
    fn update_tab_visibility(&self) -> Result<(), WebViewError> {
        // Each window shows its own active tab, and the rest of its split
        // when the active tab is one of the split's.
        let (focused, showing, panes) = {
            let tabs = self.tabs.lock()
                .map_err(|_| WebViewError::LockError("Failed to lock tab manager".to_string()))?;
            let windows = tabs.windows();
            let showing: Vec<(usize, usize, String, String)> = windows.iter()
                .filter_map(|&window| tabs.active_tab_in(window).map(|t| (window, t.id, t.url.clone(), t.title.clone())))
                .collect();
            let panes: Vec<usize> = windows.iter()
                .filter_map(|&window| tabs.showing_split(window))
                .flat_map(|split| split.tabs.iter().copied())
                .filter(|id| !showing.iter().any(|(_, shown, _, _)| shown == id))
                .collect();
            (tabs.focused_window(), showing, panes)
        };

        // Built and sized before they show, so a pane never flashes at the
        // full window's size.
        for id in showing.iter().map(|(_, id, _, _)| *id).chain(panes.iter().copied()) {
            self.ensure_view(id)?;
        }
        for (window, ..) in &showing {
            self.layout_tab_views(*window);
        }
        for id in &panes {
            if let Some(view) = self.view_for(*id) {
                if let Ok(view) = view.lock() {
                    let _ = view.set_visible(true);
                }
            }
        }
        for (window, id, url, title) in &showing {
            if let Some(view) = self.view_for(*id) {
                if let Ok(view) = view.lock() {
                    let _ = view.set_visible(true);
                    if *window == focused {
                        let _ = view.focus();
                    }
                }
            }
            if let Some(ref tab_bar) = self.tab_bar {
                tab_bar.update_tab_url(*id, url);
                // Title is empty until the page reports one; keep the URL label.
                if !title.is_empty() {
                    tab_bar.update_tab_title(*id, title);
                }
                tab_bar.set_active_tab(*id as u32);
                tab_bar.update_address_bar(*id, url);
                // The Window menu and Mission Control tell windows apart by this.
                if let Some(os_window) = tab_bar.window(*window) {
                    os_window.set_title(if title.is_empty() { "Tinker" } else { title });
                }
            }
            self.sync_mirror(*window);
            self.sync_split_chrome(*window);
        }
        let others: Vec<Arc<Mutex<WebView>>> = self.views.lock()
            .map(|views| views.iter()
                .filter(|(id, _)| !showing.iter().any(|(_, shown, _, _)| shown == *id) && !panes.contains(id))
                .map(|(_, v)| v.clone())
                .collect())
            .unwrap_or_default();
        for view in others {
            if let Ok(view) = view.lock() {
                let _ = view.set_visible(false);
            }
        }
        Ok(())
    }

    /// Window `key`'s split as its chrome shows it (setSplit in tab_bar.js),
    /// and as the API reports it: null without one.
    fn split_json(&self, key: usize) -> serde_json::Value {
        let Ok(tabs) = self.tabs.lock() else { return serde_json::Value::Null };
        let Some(split) = tabs.split_in(key) else { return serde_json::Value::Null };
        serde_json::json!({
            "tabs": split.tabs,
            "axis": split.axis,
            "showing": tabs.showing_split(key).is_some(),
            "active": tabs.active_tab_in(key).map(|t| t.id),
            "mirror": self.mirror.lock().map(|m| m.is_on(key)).unwrap_or(false),
            "hover": self.settings.lock().map(|s| s.mirror_hover).unwrap_or(true),
        })
    }

    fn sync_split_chrome(&self, key: usize) {
        if let Some(ref tab_bar) = self.tab_bar {
            tab_bar.set_split(key, &self.split_json(key));
        }
    }

    /// Split the focused window `count` ways around its active tab: it and
    /// its neighbours (tab_manager's split_candidates), with control-center
    /// tabs opened to fill it when there are too few. `count` below 2 ends
    /// the window's split.
    fn split_view(&mut self, count: usize, axis: tabs::SplitAxis) -> Result<(), WebViewError> {
        let window = self.focused_window();
        if count < 2 {
            if let Ok(mut tabs) = self.tabs.lock() {
                tabs.clear_split(window);
            }
            return self.update_tab_visibility();
        }
        let count = count.min(tabs::MAX_SPLIT_PANES);
        let (active, mut members) = {
            let tabs = self.tabs.lock().map_err(|_| WebViewError::LockError("Failed to lock tabs".to_string()))?;
            let active = tabs.active_tab_in(window).map(|t| t.id)
                .ok_or_else(|| WebViewError::TabError("the window has no tab to split".to_string()))?;
            (active, tabs.split_candidates(window, count))
        };
        while members.len() < count {
            members.push(self.create_tab_full(newtab::NEWTAB_URL, None, Some(Some(window)))?);
        }
        {
            let mut tabs = self.tabs.lock().map_err(|_| WebViewError::LockError("Failed to lock tabs".to_string()))?;
            tabs.switch_to_tab(active);
            tabs.set_split(&members, axis).map_err(WebViewError::TabError)?;
        }
        info!("Window {} split {} ways: {:?}", window, count, members);
        self.update_tab_visibility()
    }

    /// Split tab `id`'s window between its active tab and `id`; a split of
    /// two on screen takes `id` as its third pane.
    fn split_with(&mut self, id: usize) -> Result<(), WebViewError> {
        {
            let mut tabs = self.tabs.lock().map_err(|_| WebViewError::LockError("Failed to lock tabs".to_string()))?;
            let window = tabs.window_of(id).ok_or_else(|| WebViewError::TabError(format!("Tab {} not found", id)))?;
            let active = tabs.active_tab_in(window).map(|t| t.id)
                .ok_or_else(|| WebViewError::TabError("the window has no active tab".to_string()))?;
            if active == id {
                return Ok(());
            }
            let (members, axis) = match tabs.showing_split(window) {
                Some(split) if split.tabs.contains(&id) => return Ok(()),
                Some(split) if split.tabs.len() < tabs::MAX_SPLIT_PANES => {
                    let mut members = split.tabs.clone();
                    members.push(id);
                    (members, split.axis)
                }
                Some(split) => (vec![active, id], split.axis),
                None => (vec![active, id], tabs::SplitAxis::Columns),
            };
            tabs.set_split(&members, axis).map_err(WebViewError::TabError)?;
        }
        self.update_tab_visibility()
    }

    /// Split or unsplit for the API (`POST /api/split`, `tinker ctl split`):
    /// `{off}`, `{tabs: [ids], rows}` or `{count, rows}` (count 2 by default),
    /// in window `window` or the focused one. Answers the window's split.
    fn split_request(&mut self, request: &serde_json::Value) -> Result<serde_json::Value, String> {
        if let Some(window) = request["window"].as_u64() {
            let window = window as usize;
            let known = self.tabs.lock().map(|mut t| t.set_focused(window)).unwrap_or(false);
            if !known {
                return Err(format!("there's no window {}", window));
            }
        }
        let axis = if request["rows"].as_bool().unwrap_or(false) { tabs::SplitAxis::Rows } else { tabs::SplitAxis::Columns };
        // Tabs named outright may sit in a window that isn't the focused one:
        // the answer is about the window they were split in.
        let mut split_window = None;
        if request["off"].as_bool().unwrap_or(false) {
            self.split_view(0, axis).map_err(|e| e.to_string())?;
        } else if let Some(ids) = request["tabs"].as_array() {
            let ids: Vec<usize> = ids.iter().filter_map(|v| v.as_u64().map(|n| n as usize)).collect();
            split_window = Some(self.tabs.lock().map_err(|_| "Failed to lock tabs".to_string())?.set_split(&ids, axis)?);
            self.update_tab_visibility().map_err(|e| e.to_string())?;
        } else {
            let count = request["count"].as_u64().unwrap_or(2) as usize;
            if !(2..=tabs::MAX_SPLIT_PANES).contains(&count) {
                return Err(format!("a split has 2 or 3 panes, not {}", count));
            }
            self.split_view(count, axis).map_err(|e| e.to_string())?;
        }
        let window = split_window.unwrap_or_else(|| self.focused_window());
        Ok(serde_json::json!({ "window": window, "split": self.split_json(window) }))
    }

    /// Turn mirror mode on or off (None: toggle) in the focused window. On
    /// needs panes: without a split showing, it splits two ways first.
    fn set_mirror(&mut self, on: Option<bool>) -> Result<(), WebViewError> {
        let window = self.focused_window();
        let was = self.mirror.lock().map(|m| m.is_on(window)).unwrap_or(false);
        let on = on.unwrap_or(!was);
        if on {
            let showing = self.tabs.lock().map(|t| t.showing_split(window).is_some()).unwrap_or(false);
            if !showing {
                self.split_view(2, tabs::SplitAxis::Columns)?;
            }
        }
        if let Ok(mut mirror) = self.mirror.lock() {
            // A fresh spread each time it's turned on (the seed is in the
            // status, and `seed` on the API repeats a run).
            if mirror.set(window, on) && on {
                let seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
                mirror.reseed(seed);
            }
        }
        info!("Mirror mode {} in window {}", if on { "on" } else { "off" }, window);
        self.update_tab_visibility()
    }

    /// Give window `key`'s pages their mirror roles: while it mirrors and its
    /// split shows, the active tab leads and the split's others follow; every
    /// other page is off, and so is a pane on one of Tinker's pages. A split
    /// that ended takes mirroring with it. Pages are only told about a change
    /// (a reloaded page asks: mirror_ready).
    fn sync_mirror(&self, key: usize) {
        let (ids, active, showing, has_split) = match self.tabs.lock() {
            Ok(tabs) => (
                tabs.tabs_in(key).iter().map(|t| t.id).collect::<Vec<usize>>(),
                tabs.active_tab_in(key).map(|t| t.id),
                tabs.showing_split(key).map(|s| s.tabs.clone()).unwrap_or_default(),
                tabs.split_in(key).is_some(),
            ),
            Err(_) => return,
        };
        let on = match self.mirror.lock() {
            Ok(mut mirror) => {
                if !has_split {
                    mirror.set(key, false);
                }
                mirror.is_on(key)
            }
            Err(_) => return,
        };
        let hover = self.settings.lock().map(|s| s.mirror_hover).unwrap_or(true);
        // A compare replay drives every pane itself: none leads.
        let replaying = self.compare_replaying(key);
        for id in ids {
            let role = match (on && showing.contains(&id) && !self.on_tinker_page(id), Some(id) == active) {
                (true, _) if replaying => "follower",
                (true, true) if hover => "leader",
                (true, true) => "leader:clicks",
                (true, false) => "follower",
                (false, _) => "off",
            };
            let changed = self.mirror_roles.lock().map(|mut roles| {
                let before = roles.insert(id, role.to_string());
                before.as_deref().unwrap_or("off") != role
            }).unwrap_or(false);
            if changed {
                self.tell_role(id, role);
            }
        }
        self.compare_check_split(key);
    }

    /// Tell page `id` its role: `leader`, `leader:clicks` (no pointer moves),
    /// `follower` or `off`, and its tab's mirror token.
    fn tell_role(&self, id: usize, role: &str) {
        let (role, hover) = match role.split_once(':') {
            Some((role, _)) => (role, false),
            None => (role, true),
        };
        let options = serde_json::json!({ "hover": hover, "token": self.mirror_token(id) });
        let script = js::call("window.__tinkerMirror && window.__tinkerMirror.setRole", &[serde_json::json!(role), options]);
        let _ = self.eval_in_tab(id, &script);
    }

    /// Tab `id`'s mirror token, made the first time. The same for the tab's life: a page told a
    /// new role sends on under the old one until the script telling it runs.
    fn mirror_token(&self, id: usize) -> String {
        self.mirror_tokens.lock().map(|mut tokens| tokens.entry(id).or_insert_with(js::unguessable).clone()).unwrap_or_default()
    }

    /// Did mirror.js send `data`, in tab `id`'s page? It carries the token the page was told.
    fn from_mirror_script(&self, id: usize, data: &serde_json::Value) -> bool {
        let told = self.mirror_tokens.lock().ok().and_then(|tokens| tokens.get(&id).cloned());
        told.is_some_and(|token| data["token"].as_str() == Some(token.as_str()))
    }

    /// Every window's pages, told their roles again where they changed (a
    /// setting that shapes them did).
    fn resync_mirror(&self) {
        let windows = self.tabs.lock().map(|t| t.windows()).unwrap_or_default();
        for window in windows {
            self.sync_mirror(window);
            self.sync_split_chrome(window);
        }
    }

    /// Mirror mode sends pointer moves (`on`) or only presses, drags and the
    /// wheel; saved in settings.json.
    fn set_mirror_hover(&self, on: bool) {
        let snapshot = match self.settings.lock() {
            Ok(mut settings) => {
                settings.mirror_hover = on;
                settings.clone()
            }
            Err(_) => return,
        };
        if let Err(e) = settings::save(&settings::default_settings_path(), &snapshot) {
            warn!("Failed to save settings: {}", e);
        }
        self.resync_mirror();
    }

    /// Mirror mode's stagger between panes, in milliseconds (capped); saved
    /// in settings.json.
    fn set_mirror_delay(&self, delay_ms: u32) {
        let snapshot = match self.settings.lock() {
            Ok(mut settings) => {
                settings.mirror_delay_ms = delay_ms.min(mirror::MAX_DELAY_MS);
                settings.clone()
            }
            Err(_) => return,
        };
        if let Err(e) = settings::save(&settings::default_settings_path(), &snapshot) {
            warn!("Failed to save settings: {}", e);
        }
    }

    /// Mirror mode's spread for testing (pixels off the leader's spot, extra
    /// milliseconds, each capped); saved in settings.json.
    fn set_mirror_spread(&self, px: Option<u32>, ms: Option<u32>) {
        let snapshot = match self.settings.lock() {
            Ok(mut settings) => {
                if let Some(px) = px {
                    settings.mirror_spread_px = px.min(50);
                }
                if let Some(ms) = ms {
                    settings.mirror_spread_ms = ms.min(mirror::MAX_DELAY_MS);
                }
                settings.clone()
            }
            Err(_) => return,
        };
        if let Err(e) = settings::save(&settings::default_settings_path(), &snapshot) {
            warn!("Failed to save settings: {}", e);
        }
    }

    /// Tab `tab_id`'s page (re)loaded and has no role yet: tell it its role
    /// if it has one.
    fn mirror_ready(&self, tab_id: usize) {
        let role = self.mirror_roles.lock().ok().and_then(|roles| roles.get(&tab_id).cloned());
        if let Some(role) = role.filter(|role| role != "off") {
            self.tell_role(tab_id, &role);
        }
    }

    /// The followers of tab `tab_id` if it leads a mirroring split: its
    /// window, and the split's other tabs.
    fn mirror_followers(&self, tab_id: usize) -> Option<(usize, Vec<usize>)> {
        self.mirror_peers(tab_id, false)
    }

    /// The other tabs of tab `tab_id`'s mirroring split, and its window: when
    /// it leads, or for `any_pane` events (scroll) whichever pane it is.
    fn mirror_peers(&self, tab_id: usize, any_pane: bool) -> Option<(usize, Vec<usize>)> {
        let (window, followers) = self.tabs.lock().ok().and_then(|tabs| {
            let window = tabs.window_of(tab_id)?;
            if !any_pane && !tabs.is_active_tab(tab_id) {
                return None;
            }
            // A pane of it: a tab behind the split can't reach into it.
            let split = tabs.showing_split(window).filter(|split| split.tabs.contains(&tab_id))?;
            Some((window, split.tabs.iter().copied().filter(|t| *t != tab_id).collect::<Vec<usize>>()))
        })?;
        self.mirror.lock().ok()?.is_on(window).then_some((window, followers))
    }

    /// Where an event tab `tab_id`'s page reports goes: its mirror_peers that can_follow it. None
    /// from one of Tinker's pages: what's typed there (a cookie snapshot) stays there.
    fn mirror_targets(&self, tab_id: usize, any_pane: bool) -> Option<(usize, Vec<usize>)> {
        if self.on_tinker_page(tab_id) {
            return None;
        }
        let (window, followers) = self.mirror_peers(tab_id, any_pane)?;
        Some((window, followers.into_iter().filter(|follower| self.can_follow(*follower)).collect()))
    }

    /// The leader page reported what the user did: ask each follower page
    /// where it lands (mirror.js resolve), its answer coming back as
    /// mirrorResult. Followers act on scroll, values and keys themselves.
    fn mirror_event(&self, tab_id: usize, event: &serde_json::Value) {
        if self.compare_replaying_tab(tab_id) || self.on_tinker_page(tab_id) {
            return;
        }
        let kind = event["kind"].as_str().unwrap_or("");
        if kind == "pointer" && event["phase"] == serde_json::Value::from("down") {
            self.lead_from(tab_id);
        }
        let Some((window, followers)) = self.mirror_targets(tab_id, kind == "scroll") else { return };
        let native = cfg!(target_os = "macos");
        let (delay_ms, spread) = self.settings.lock()
            .map(|s| (s.mirror_delay_ms, mirror::Spread { px: s.mirror_spread_px, ms: s.mirror_spread_ms }))
            .unwrap_or_default();
        let phase = if kind == "pointer" { event["phase"].as_str().unwrap_or("") } else { "" };
        let mut sent = Vec::new();
        for (nth, follower) in followers.into_iter().enumerate() {
            if self.view_for(follower).is_none() {
                continue;
            }
            let id = self.alloc_js_id();
            sent.push((follower, id));
            let nudge = match self.mirror.lock() {
                Ok(mut mirror) => {
                    mirror.expect(id, mirror::Pending::new(window, follower, event.clone()));
                    mirror.nudge(follower, phase, spread)
                }
                Err(_) => mirror::Nudge::default(),
            };
            if phase == "down" && nudge != mirror::Nudge::default() {
                debug!("Mirror spread: tab {} press off by ({}, {}) px, {} ms later", follower, nudge.dx, nudge.dy, nudge.wait_ms);
            }
            // The page waits, then places it against its screen as it is then.
            let wait = mirror::stagger(nth + 1, delay_ms, kind) + nudge.wait_ms;
            let script = js::call(MIRROR_RESOLVE, &[
                serde_json::json!(id), event.clone(), serde_json::json!(native), serde_json::json!(wait),
                serde_json::json!(nudge.dx), serde_json::json!(nudge.dy),
            ]);
            let _ = self.eval_in_tab(follower, &script);
        }
        self.compare_on_mirror(tab_id, event, &sent);
    }

    /// A press reported by tab `tab_id`: if it's the user's, in a pane of a
    /// mirroring split that doesn't lead (mirror::takes_lead), that pane
    /// leads from now. Switched before the press is sent on, so the others
    /// are told their new roles first and the press reaches them like any.
    fn lead_from(&self, tab_id: usize) {
        let Some((window, in_split, leads)) = self.tabs.lock().ok().and_then(|tabs| {
            let window = tabs.window_of(tab_id)?;
            let in_split = tabs.showing_split(window).is_some_and(|split| split.tabs.contains(&tab_id));
            Some((window, in_split, tabs.is_active_tab(tab_id)))
        }) else {
            return;
        };
        if leads || !in_split || self.compare_replaying(window) {
            return;
        }
        let (mirroring, just_pressed) = self.mirror.lock()
            .map(|m| (m.is_on(window), m.just_pressed(tab_id)))
            .unwrap_or((false, true));
        if !mirror::takes_lead(mirroring, in_split, leads, self.pointer_over_tab(tab_id), just_pressed) {
            return;
        }
        if let Ok(mut tabs) = self.tabs.lock() {
            tabs.switch_to_tab(tab_id);
        }
        debug!("Mirror: tab {} leads (pressed in its pane)", tab_id);
        if let Err(e) = self.update_tab_visibility() {
            error!("Failed to show tab {} leading: {}", tab_id, e);
        }
        self.publish_event(BrowserEvent::TabActivated { id: tab_id }).ok();
    }

    /// A follower answered: send the OS mouse event at the point it found
    /// (macOS), and show what it couldn't follow.
    fn mirror_result(&self, tab_id: usize, id: u64, reply: &serde_json::Value) {
        let Some(pending) = self.mirror.lock().ok().and_then(|mut m| m.take_from(id, tab_id)) else { return };
        let pane = self.tabs.lock().ok()
            .and_then(|tabs| tabs.split_in(pending.window).and_then(|s| s.tabs.iter().position(|t| *t == tab_id)))
            .map(|i| i + 1)
            .unwrap_or(0);
        #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
        let mut notice = mirror::notice_for(pane, reply);
        let ok = reply["ok"].as_bool().unwrap_or(false);
        let press = pending.event["phase"] == serde_json::Value::from("down");
        if ok && press {
            if let Ok(mut mirror) = self.mirror.lock() {
                mirror.pressed(tab_id);
            }
        }
        #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
        let mut unsent: Option<String> = None;
        #[cfg(target_os = "macos")]
        if ok {
            if let Err(e) = self.land_pointer(tab_id, &pending.event, reply) {
                notice = Some(format!("Pane {pane}: {e}"));
                unsent = Some(e);
            }
        }
        if let Ok(mut mirror) = self.mirror.lock() {
            if ok { mirror.landed += 1 } else { mirror.missed += 1 }
            if let Some(ref text) = notice {
                mirror.notice(text.clone());
            }
        }
        if let (Some(text), Some(tab_bar)) = (notice, self.tab_bar.as_ref()) {
            // Not a follower's notice, which quotes its page's element text. Why the pointer
            // wasn't sent is Tinker's own.
            match unsent {
                Some(e) => debug!("Mirror notice for tab {} (pane {}): found, but the pointer wasn't sent: {}", tab_id, pane, e),
                None => debug!("Mirror notice for tab {} (pane {}): {}", tab_id, pane, if ok { "landed" } else { "missed" }),
            }
            tab_bar.mirror_notice(pending.window, &text);
        }
        self.compare_on_landed(tab_id, id, reply);
    }

    /// A pointer or wheel event a follower placed at (x, y): the real event
    /// for it. Nothing to do for the rest (the page acted, or skipped).
    #[cfg(target_os = "macos")]
    fn land_pointer(&self, tab_id: usize, event: &serde_json::Value, reply: &serde_json::Value) -> Result<(), String> {
        use wry::WebViewExtMacOS;
        // It may have come onto one since it was asked; a real click there is the user's to make.
        if self.on_tinker_page(tab_id) {
            return Err("it's on one of Tinker's pages".to_string());
        }
        let (Some(x), Some(y), Some(width)) = (reply["x"].as_f64(), reply["y"].as_f64(), reply["vw"].as_f64()) else {
            return Ok(());
        };
        let mods = native_mouse::Mods::from_json(&event["mods"]);
        let view = self.view_for(tab_id).ok_or("its page is gone")?;
        let view = view.lock().map_err(|_| "its page is busy".to_string())?;
        let page = view.webview();
        if event["kind"] == serde_json::Value::from("wheel") {
            let (dx, dy) = (event["dx"].as_f64().unwrap_or(0.0), event["dy"].as_f64().unwrap_or(0.0));
            return native_mouse::wheel(&page, x, y, width, dx, dy, event["lines"].as_bool().unwrap_or(false), mods);
        }
        let Some(phase) = event["phase"].as_str().and_then(native_mouse::Phase::parse) else { return Ok(()) };
        let clicks = event["clicks"].as_i64().unwrap_or(1) as isize;
        native_mouse::send(&page, phase, x, y, width, clicks, mods)
    }

    /// Navigate the active tab, and a mirroring split's followers after it
    /// (on their own site when the leader stays on its: mirror::follow_url).
    fn navigate_mirrored(&self, url: &str) -> Result<(), String> {
        let leader = self.tabs.lock().ok().and_then(|t| t.get_active_tab().map(|t| (t.id, t.url.clone())));
        self.navigate(url)?;
        let Some((leader, was)) = leader else { return Ok(()) };
        self.compare_on_navigate(leader, compare::model::ActionKind::Navigate, Some(url));
        let Some((_, followers)) = self.mirror_followers(leader) else { return Ok(()) };
        for follower in followers {
            let at = self.tabs.lock().ok().and_then(|t| t.get_tab(follower).map(|t| t.url.clone())).unwrap_or_default();
            self.load_in_tab(follower, &mirror::follow_url(url, &was, &at));
        }
        Ok(())
    }

    /// Back, Forward or Reload in the active tab, and its followers too.
    fn step_mirrored(&self, step: Step) -> Result<(), String> {
        match step {
            Step::Back => self.go_back()?,
            Step::Forward => self.go_forward()?,
            Step::Reload => self.reload()?,
        }
        let leader = self.tabs.lock().ok().and_then(|t| t.get_active_tab().map(|t| t.id));
        if let Some(leader) = leader {
            let kind = match step {
                Step::Back => compare::model::ActionKind::Back,
                Step::Forward => compare::model::ActionKind::Forward,
                Step::Reload => compare::model::ActionKind::Reload,
            };
            self.compare_on_navigate(leader, kind, None);
        }
        let Some((_, followers)) = leader.and_then(|id| self.mirror_followers(id)) else { return Ok(()) };
        for follower in followers {
            if let Some(view) = self.view_for(follower) {
                if let Ok(view) = view.lock() {
                    let _ = match step {
                        Step::Back => view.go_back(),
                        Step::Forward => view.go_forward(),
                        Step::Reload => view.reload(),
                    };
                }
            }
        }
        Ok(())
    }

    /// Load `url` in tab `id` (not the active one): its history and strip
    /// label follow.
    fn load_in_tab(&self, id: usize, url: &str) {
        if let Ok(mut tabs) = self.tabs.lock() {
            tabs.push_history(id, url.to_string());
        }
        if let Some(view) = self.view_for(id) {
            if let Ok(view) = view.lock() {
                if let Err(e) = view.load_url(url) {
                    error!("Failed to load tab {}'s page: {}", id, e);
                }
            }
        }
        if let Some(ref tab_bar) = self.tab_bar {
            tab_bar.update_tab_url(id, url);
        }
    }

    /// Mirror mode for the API (`/api/mirror`, `tinker ctl mirror`): `{on:
    /// true|false}` sets it in window `window` or the focused one, `{}` only
    /// reports. Answers the window's mirror state.
    fn mirror_request(&mut self, request: &serde_json::Value) -> Result<serde_json::Value, String> {
        if let Some(window) = request["window"].as_u64() {
            let known = self.tabs.lock().map(|mut t| t.set_focused(window as usize)).unwrap_or(false);
            if !known {
                return Err(format!("there's no window {}", window));
            }
        }
        if let Some(hover) = request["hover"].as_bool() {
            self.set_mirror_hover(hover);
        }
        if let Some(delay_ms) = request["delay_ms"].as_u64() {
            self.set_mirror_delay(delay_ms.min(u32::MAX as u64) as u32);
        }
        let as_u32 = |key: &str| request[key].as_u64().map(|n| n.min(u32::MAX as u64) as u32);
        if request.get("spread_px").is_some() || request.get("spread_ms").is_some() {
            self.set_mirror_spread(as_u32("spread_px"), as_u32("spread_ms"));
        }
        if let Some(on) = request["on"].as_bool() {
            self.set_mirror(Some(on)).map_err(|e| e.to_string())?;
        }
        if let Some(seed) = request["seed"].as_u64() {
            if let Ok(mut mirror) = self.mirror.lock() {
                mirror.reseed(seed);
            }
        }
        let window = self.focused_window();
        let (leader, split) = self.tabs.lock()
            .map(|t| (t.showing_split(window).and_then(|_| t.active_tab_in(window).map(|a| a.id)), t.split_in(window).map(|s| s.tabs.clone())))
            .unwrap_or((None, None));
        let mirror = self.mirror.lock().map_err(|_| "Failed to lock mirror state".to_string())?;
        let on = mirror.is_on(window);
        Ok(serde_json::json!({
            "window": window,
            "on": on,
            "split": split,
            "leader": if on { leader } else { None },
            "followers": if on { split.unwrap_or_default().into_iter().filter(|t| Some(*t) != leader).collect() } else { Vec::new() },
            "landed": mirror.landed,
            "missed": mirror.missed,
            "notices": mirror.notices(),
            "native": cfg!(target_os = "macos"),
            "hover": self.settings.lock().map(|s| s.mirror_hover).unwrap_or(true),
            "delay_ms": self.settings.lock().map(|s| s.mirror_delay_ms).unwrap_or(0),
            "spread_px": self.settings.lock().map(|s| s.mirror_spread_px).unwrap_or(0),
            "spread_ms": self.settings.lock().map(|s| s.mirror_spread_ms).unwrap_or(0),
            "seed": mirror.seed(),
        }))
    }

    /// Tab `tab_id`'s page took keyboard focus. A real click in one of a
    /// split's panes does that (it makes the pane's webview first responder),
    /// and makes its tab the active one: the address bar and keys follow it.
    ///
    /// While the split mirrors, a mirrored click can focus a follower's page
    /// too (one on a text field does). That one isn't the user's: keyboard
    /// focus goes back to the leader, which keeps leading.
    fn focus_pane(&self, tab_id: usize) {
        let Some((window, leader)) = self.tabs.lock().ok().and_then(|tabs| {
            let window = tabs.window_of(tab_id)?;
            let in_split = tabs.showing_split(window).is_some_and(|split| split.tabs.contains(&tab_id));
            let leader = tabs.active_tab_in(window).map(|t| t.id)?;
            (in_split && leader != tab_id).then_some((window, leader))
        }) else {
            return;
        };
        let (mirroring, just_pressed) = self.mirror.lock()
            .map(|m| (m.is_on(window), m.just_pressed(tab_id)))
            .unwrap_or((false, false));
        let pointer_over = self.pointer_over_tab(tab_id);
        if mirroring && (just_pressed || !pointer_over) {
            if let Some(view) = self.view_for(leader) {
                if let Ok(view) = view.lock() {
                    let _ = view.focus();
                }
            }
            return;
        }
        // The user's click puts the pointer over its pane; a page posting paneFocus on its own
        // doesn't get to take the split, or the agents' "active tab", from the others. macOS
        // only: elsewhere Tinker can't see the pointer (pointer_over_tab says yes).
        if !pointer_over {
            debug!("Ignoring paneFocus from tab {}: the pointer isn't over it", tab_id);
            return;
        }
        if let Some(tab_bar) = self.tab_bar.as_ref() {
            tab_bar.send(TabCommand::FocusWindow { window });
            tab_bar.send(TabCommand::Switch { id: tab_id });
        }
    }

    /// Is the real pointer over tab `id`'s page? Elsewhere than macOS a
    /// mirrored event can't move focus, so any focus there is the user's.
    fn pointer_over_tab(&self, id: usize) -> bool {
        #[cfg(target_os = "macos")]
        {
            use wry::WebViewExtMacOS;
            self.view_for(id)
                .and_then(|view| view.lock().ok().map(|view| native_mouse::pointer_over(&view.webview())))
                .unwrap_or(false)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = id;
            true
        }
    }

    /// Show the tab `step` places along the focused window's strip, wrapping
    /// round at either end.
    fn cycle_tab(&mut self, step: isize) -> Result<(), WebViewError> {
        let next = self.tabs.lock().ok().and_then(|tabs| {
            let window = tabs.focused_window();
            let ids: Vec<usize> = tabs.tabs_in(window).iter().map(|t| t.id).collect();
            let current = tabs.active_tab_in(window).map(|t| t.id)?;
            let at = ids.iter().position(|id| *id == current)? as isize;
            let len = ids.len() as isize;
            (len > 1).then(|| ids[(at + step).rem_euclid(len) as usize])
        });
        match next {
            Some(id) => self.switch_to_tab(id),
            None => Ok(()),
        }
    }

    /// Window `key`'s frame in logical points: its outer top-left and size,
    /// and where its content (chrome then page) starts.
    fn window_frame(&self, key: usize) -> Option<(LogicalPosition<f64>, LogicalSize<f64>, LogicalPosition<f64>)> {
        let window = self.tab_bar.as_ref()?.window(key)?;
        let scale = window.scale_factor();
        let outer: LogicalPosition<f64> = window.outer_position().ok()?.to_logical(scale);
        let size: LogicalSize<f64> = window.outer_size().to_logical(scale);
        let inner: LogicalPosition<f64> = window.inner_position().ok()?.to_logical(scale);
        Some((outer, size, inner))
    }

    /// The window (other than `except`) whose title bar, toolbar or tab strip
    /// is under the screen point `point` (logical points, as the chrome's
    /// screenX/screenY): where a dragged tab dropped there should go.
    fn window_strip_at(&self, point: (f64, f64), except: Option<usize>) -> Option<usize> {
        if is_kiosk() {
            return None;
        }
        let (x, y) = point;
        let keys = self.tab_bar.as_ref().map(|t| t.window_keys()).unwrap_or_default();
        keys.into_iter().filter(|key| Some(*key) != except).find(|key| {
            self.window_frame(*key).is_some_and(|(outer, size, inner)| {
                let strip_bottom = inner.y + tab_ui::CHROME_HEIGHT as f64;
                x >= outer.x && x <= outer.x + size.width && y >= outer.y && y <= strip_bottom
            })
        })
    }

    /// Every window, for `GET /api/windows` and `tinker ctl window list`: its
    /// number, whether it's focused, its tabs and its frame.
    pub fn windows_json(&self) -> serde_json::Value {
        let (focused, windows) = match self.tabs.lock() {
            Ok(tabs) => (
                tabs.focused_window(),
                tabs.windows().into_iter().map(|w| {
                    let ids: Vec<usize> = tabs.tabs_in(w).iter().map(|t| t.id).collect();
                    let active = tabs.active_tab_in(w).map(|t| (t.id, t.title.clone(), t.url.clone()));
                    (w, ids, active)
                }).collect::<Vec<_>>(),
            ),
            Err(_) => return serde_json::json!([]),
        };
        windows.into_iter().map(|(w, ids, active)| {
            let frame = self.window_frame(w).map(|(outer, size, inner)| serde_json::json!({
                "x": outer.x, "y": outer.y, "width": size.width, "height": size.height,
                "content_y": inner.y,
            }));
            serde_json::json!({
                "window": w,
                "focused": w == focused,
                "tabs": ids,
                "active": active.as_ref().map(|(id, _, _)| id),
                "title": active.as_ref().map(|(_, title, url)| if title.is_empty() { url.clone() } else { title.clone() }),
                "frame": frame,
                "split": self.split_json(w),
            })
        }).collect()
    }

    /// The OS window tab `id` is in, once it's open.
    fn window_for_tab(&self, id: usize) -> Option<Arc<Window>> {
        let key = self.tabs.lock().ok()?.window_of(id)?;
        self.tab_bar.as_ref()?.window(key)
    }

    fn focused_window(&self) -> usize {
        self.tabs.lock().map(|tabs| tabs.focused_window()).unwrap_or(0)
    }

    /// Windows asked for since the last turn of the event loop.
    fn take_window_requests(&self) -> Vec<WindowRequest> {
        self.pending_windows.lock().map(|mut p| std::mem::take(&mut *p)).unwrap_or_default()
    }

    fn request_window(&self, request: WindowRequest) {
        if let Ok(mut pending) = self.pending_windows.lock() {
            pending.push(request);
        }
    }

    /// Open window `request.key` (its tabs are in the tab manager already):
    /// the OS window, sized like the focused one and set a little off it (or
    /// where its session left it, or under the pointer a tab was dragged
    /// to), its chrome, the colours and title bar the others wear, and its
    /// tabs on the strip. A tab moving in brings its live page.
    fn open_window(&mut self, target: &EventLoopWindowTarget<LoopEvent>, request: WindowRequest) -> Result<(), WebViewError> {
        let Some(tab_bar) = self.tab_bar.clone() else {
            return Ok(());
        };
        let key = request.key;
        if tab_bar.window(key).is_some() {
            // Open already (asked for twice): just bring the tab in.
            if let Some(id) = request.moving {
                self.reparent_view(id, key);
            }
            return self.update_tab_visibility();
        }

        // Cascade from the window opened last (the focused one may be this
        // very window, not open yet: a tab moving into it).
        let near = tab_bar.window_keys().last().and_then(|k| tab_bar.window(*k));
        let mut size = LogicalSize::new(800.0, 600.0);
        let mut position = None;
        if let Some(ref near) = near {
            let scale = near.scale_factor();
            size = near.inner_size().to_logical(scale);
            if let Ok(at) = near.outer_position() {
                let at: LogicalPosition<f64> = at.to_logical(scale);
                position = Some(LogicalPosition::new(at.x + 30.0, at.y + 30.0));
            }
        }
        if let Some(frame) = self.restored_frames.get(&key) {
            size = LogicalSize::new(frame.width, frame.height);
            position = Some(LogicalPosition::new(frame.x, frame.y));
        }
        if let Some((x, y)) = request.at {
            // The tab lands under the pointer: about where it sits on a strip.
            position = Some(LogicalPosition::new(x - 120.0, y - 60.0));
        }

        let mut builder = WindowBuilder::new()
            .with_title("Tinker")
            .with_inner_size(size)
            .with_visible(true)
            .with_resizable(true)
            .with_decorations(true)
            .with_transparent(false)
            .with_maximized(false)
            // A wall monitor: the page alone, edge to edge.
            .with_fullscreen(is_kiosk().then(|| tao::window::Fullscreen::Borderless(None)));
        if let Some(position) = position {
            builder = builder.with_position(position);
        }
        #[cfg(not(target_os = "macos"))]
        let builder = builder.with_window_icon(app_icon::window_icon());
        let window = Arc::new(builder.build(target).map_err(|e| {
            error!("Failed to create window: {}", e);
            WebViewError::WindowError(e.to_string())
        })?);
        debug!("Window {}: size {:?}, position {:?}", key, window.inner_size(), window.outer_position().ok());

        tab_bar.add_window(key, &window).map_err(WebViewError::TabBarError)?;
        if let Some(theme) = self.chrome_theme.lock().ok().and_then(|t| t.clone()) {
            tab_bar.apply_theme_to(key, &theme);
        }
        #[cfg(target_os = "macos")]
        {
            // The traffic lights' standard layout, measured on the first
            // window before any is restyled (and restored from it later).
            if let Ok(mut standard) = self.titlebar_standard.lock() {
                if standard.is_none() {
                    *standard = titlebar::measure(&window).map(|(layout, _)| layout);
                    debug!("Standard traffic-light layout: {:?}", *standard);
                }
            }
            let unified = self.settings.lock().map(|s| s.unified_titlebar).unwrap_or(false);
            if unified && !is_kiosk() {
                self.set_unified_titlebar_in(key, true);
            }
        }

        // Set again now it's styled: placed at creation, a frame on a display
        // other than the main one (above it, say, at negative y) was pulled
        // back onto the main display; set before the title bar restyle, it
        // came back a title bar lower each time.
        if let Some(position) = position {
            window.set_outer_position(position);
        }

        // Its tabs, on its strip.
        let tabs: Vec<(usize, String, String, Option<String>)> = self.tabs.lock()
            .map(|tabs| tabs.tabs_in(key).iter().map(|t| (t.id, t.url.clone(), t.title.clone(), t.jar.clone())).collect())
            .unwrap_or_default();
        for (id, url, title, jar) in &tabs {
            let label = if title.is_empty() { url } else { title };
            tab_bar.add_tab(key, *id as u32, label, url, jar.as_deref());
        }
        if let Some(id) = request.moving {
            self.reparent_view(id, key);
        }
        self.update_tab_visibility()?;
        window.set_focus();
        Ok(())
    }

    /// Close window `key` and its tabs (Reopen Closed Tab brings them back
    /// one by one). Not the last window: closing that one quits.
    pub fn close_window(&mut self, key: usize) -> Result<(), WebViewError> {
        self.compare_window_closed(key);
        let (tabs, total) = {
            let tabs = self.tabs.lock().map_err(|_| WebViewError::LockError("Failed to lock tabs".to_string()))?;
            let mine: Vec<(usize, String, Option<String>)> = tabs.tabs_in(key).iter().map(|t| (t.id, t.url.clone(), t.jar.clone())).collect();
            (mine, tabs.get_tab_count())
        };
        if tabs.len() >= total && total > 0 {
            return Err(WebViewError::GenericError("that's the last window: closing it quits".to_string()));
        }
        info!("Closing window {} ({} tab(s))", key, tabs.len());
        for (id, url, jar) in &tabs {
            let reopen_in = jar.as_ref().map(|name| if jars::is_throwaway(name) { jars::TEMP_JAR.to_string() } else { name.clone() });
            remember_closed(&self.closed_tabs, url, reopen_in);
            if let Ok(mut levels) = self.zoom_levels.lock() {
                levels.remove(id);
            }
            self.forget_tab_replies(*id);
            let view = self.views.lock().ok().and_then(|mut views| views.remove(id));
            #[cfg(target_os = "macos")]
            if let Some(key) = view.as_ref().and_then(|view| view.lock().ok().map(|view| view_key(&view))) {
                popup_close::forget(key);
            }
            drop(view);
            if let Ok(mut all) = self.tabs.lock() {
                all.close_tab(*id);
            }
            if let Some(ref name) = jar {
                self.release_jar_if_unused(name);
            }
            self.publish_event(BrowserEvent::TabClosed { id: *id }).ok();
        }
        // The chrome, then the OS window with it.
        let window = self.tab_bar.as_ref().and_then(|t| t.remove_window(key));
        drop(window);
        self.forget_replies_from(|to| *to == Responder::Chrome(key));
        self.update_tab_visibility()?;
        let focused = self.focused_window();
        if let Some(window) = self.tab_bar.as_ref().and_then(|t| t.window(focused)) {
            window.set_focus();
        }
        if let Some(next) = self.tabs.lock().ok().and_then(|tabs| tabs.get_active_tab().map(|t| t.id)) {
            self.publish_event(BrowserEvent::TabActivated { id: next }).ok();
        }
        Ok(())
    }

    /// Move tab `id` into window `to`, or a new window (None) at `at` (the
    /// screen point it was dragged to). The page moves live: same view, no
    /// reload. A window's only tab can't leave it for a new window (that
    /// would just be the same window again): dragged out, the window moves.
    pub fn move_tab_to_window(&mut self, id: usize, to: Option<usize>, at: Option<(f64, f64)>) -> Result<(), WebViewError> {
        let (from, alone) = {
            let tabs = self.tabs.lock().map_err(|_| WebViewError::LockError("Failed to lock tabs".to_string()))?;
            let from = tabs.window_of(id).ok_or_else(|| WebViewError::TabError(format!("Tab {} not found", id)))?;
            (from, tabs.tabs_in(from).len() == 1)
        };
        if to == Some(from) {
            return Ok(());
        }
        if alone && to.is_none() {
            if let (Some((x, y)), Some(window)) = (at, self.window_for_tab(id)) {
                window.set_outer_position(LogicalPosition::new(x - 120.0, y - 20.0));
            }
            return Ok(());
        }
        let key = match to {
            Some(key) => {
                let exists = self.tabs.lock().map(|t| t.windows().contains(&key)).unwrap_or(false);
                if !exists {
                    return Err(WebViewError::TabError(format!("there's no window {}", key)));
                }
                key
            }
            None => self.tabs.lock().map_err(|_| WebViewError::LockError("Failed to lock tabs".to_string()))?.new_window(),
        };
        let (url, title, jar) = self.tabs.lock().ok()
            .and_then(|tabs| tabs.get_tab(id).map(|t| (t.url.clone(), t.title.clone(), t.jar.clone())))
            .unwrap_or_default();
        if let Some(ref tab_bar) = self.tab_bar {
            tab_bar.remove_tab(id as u32);
        }
        if let Ok(mut tabs) = self.tabs.lock() {
            tabs.move_tab(id, key);
        }
        info!("Tab {} moved from window {} to window {}", id, from, key);
        let open = self.tab_bar.as_ref().is_some_and(|t| t.window(key).is_some());
        if open {
            if let Some(ref tab_bar) = self.tab_bar {
                let label = if title.is_empty() { &url } else { &title };
                tab_bar.add_tab(key, id as u32, label, &url, jar.as_deref());
            }
            self.reparent_view(id, key);
            if let Some(window) = self.tab_bar.as_ref().and_then(|t| t.window(key)) {
                window.set_focus();
            }
        } else {
            self.request_window(WindowRequest { key, at, moving: Some(id) });
        }
        // The window it left: another tab shows there, or (its last tab gone
        // to another window) it closes.
        let left = self.tabs.lock().map(|t| t.tabs_in(from).len()).unwrap_or(0);
        if left == 0 {
            let window = self.tab_bar.as_ref().and_then(|t| t.remove_window(from));
            drop(window);
        }
        self.update_tab_visibility()?;
        self.publish_event(BrowserEvent::TabActivated { id }).ok();
        Ok(())
    }

    /// Put tab `id`'s page in window `key`. On a Mac the live WKWebView moves
    /// (the page keeps running); elsewhere it's rebuilt there and reloads.
    fn reparent_view(&self, id: usize, key: usize) {
        let Some(window) = self.tab_bar.as_ref().and_then(|t| t.window(key)) else { return };
        let Some(view) = self.view_for(id) else { return };
        #[cfg(target_os = "macos")]
        {
            use tao::platform::macos::WindowExtMacOS;
            use wry::WebViewExtMacOS;
            if let Ok(view) = view.lock() {
                if let Err(e) = view.reparent(window.ns_window() as *mut objc2_app_kit::NSWindow) {
                    error!("Couldn't move tab {}'s page to window {}: {}", id, key, e);
                }
                let _ = view.set_bounds(chrome_and_content_bounds(&window).1);
            };
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (view, window);
            // Rebuilt in its new window the next time it shows.
            let gone = self.views.lock().ok().and_then(|mut views| views.remove(&id));
            drop(gone);
        }
    }

    /// Tab `id`'s webview, built and started on the tab's URL the first time
    /// it's needed. None before the window exists (a session restored ahead of
    /// `run`, or headless).
    fn ensure_view(&self, id: usize) -> Result<Option<Arc<Mutex<WebView>>>, WebViewError> {
        if let Some(view) = self.view_for(id) {
            return Ok(Some(view));
        }
        let Some(window) = self.window_for_tab(id) else {
            return Ok(None);
        };
        let url = self.tabs.lock().ok()
            .and_then(|tabs| tabs.get_tab(id).map(|t| t.url.clone()))
            .ok_or_else(|| WebViewError::TabError(format!("Tab {} not found", id)))?;
        let view = Arc::new(Mutex::new(self.build_tab_view(&window, id, TabSource::Url(&url))?));
        if let Ok(mut views) = self.views.lock() {
            views.insert(id, view.clone());
        }
        Ok(Some(view))
    }

    /// A child webview for one tab, below the chrome. Its handlers hold an
    /// engine clone (shared state behind Arcs) and the tab id, so what the page
    /// reports lands on the tab that sent it.
    fn build_tab_view(&self, window: &Window, tab_id: usize, source: TabSource) -> Result<WebView, WebViewError> {
        let bounds = chrome_and_content_bounds(window).1;
        debug!("Creating webview for tab {} at {:?}: {:?}", tab_id, bounds, source);

        let ipc_engine = self.clone();
        let title_engine = self.clone();
        let load_engine = self.clone();
        let tab_bar = self.tab_bar.clone();
        let popup_engine = self.clone();
        #[cfg(target_os = "macos")]
        page_text::guard_titles();

        // The page gets only a minimal lifecycle-reporting init script; the
        // browser chrome lives in the separate TabBar webview.
        let builder = WebViewBuilder::new()
            .with_bounds(bounds)
            // update_tab_visibility shows it once it's the active tab.
            .with_visible(false)
            // Web Inspector: right-click > Inspect Element, and Safari's
            // Develop menu on macOS (isInspectable).
            .with_devtools(true)
            // On macOS Tinker's handler takes over from wry's once the view exists (page_text).
            .with_ipc_handler(move |request: wry::http::Request<String>| ipc_engine.page_message(tab_id, &request))
            // Native, so title changes without a load (single-page apps) count.
            .with_document_title_changed_handler(move |title| {
                title_engine.set_tab_title(tab_id, &title);
            })
            // Native, so back/forward from the page cache count too. Started is the commit
            // (WebKit's didCommitNavigation): a new document, the one whose messages count from
            // now, and which answers meant for the one before it (the cookie store's) don't reach.
            .with_on_page_load_handler(move |event, url| match event {
                PageLoadEvent::Started => load_engine.new_document(tab_id, &url),
                PageLoadEvent::Finished => load_engine.sync_tab_url(tab_id, &url),
            })
            // target="_blank" links and window.open open a tab in this window.
            // On macOS the tab keeps window.opener, which sign-in popups need;
            // elsewhere it's a fresh tab on the URL, without one.
            .with_new_window_req_handler(move |url, features| {
                // Tinker's pages open from the toolbar, shortcuts and Tinker's own pages. A web
                // page opening one would hold a window onto it, the cookies page included.
                if newtab::is_tinker_url(&url) && !popup_engine.main_frame_url(tab_id).is_some_and(|page| newtab::is_newtab_url(&page)) {
                    debug!("Refused tab {}'s popup onto one of Tinker's pages", tab_id);
                    return NewWindowResponse::Deny;
                }
                #[cfg(target_os = "macos")]
                {
                    let mut engine = popup_engine.clone();
                    match engine.open_popup_tab(tab_id, &url, &features.opener) {
                        Ok(webview) => return NewWindowResponse::Create { webview },
                        Err(e) => error!("Tab {}'s popup opens without its opener: {}", tab_id, e),
                    }
                }
                #[cfg(not(target_os = "macos"))]
                let _ = features;
                if let Some(ref tab_bar) = tab_bar {
                    tab_bar.send(TabCommand::Create { url, jar: None });
                }
                NewWindowResponse::Deny
            })
            .with_initialization_script(include_str!("../templates/content_init.js"))
            .with_initialization_script(include_str!("../templates/mirror.js"))
            .with_initialization_script(include_str!("../templates/compare.js"))
            // Tinker's own pages (tinker://newtab/), rendered from live state.
            .with_asynchronous_custom_protocol(newtab::SCHEME.to_string(), {
                let state = newtab::PageState::new(self, tab_id);
                move |_webview_id, request, responder| newtab::respond(&state, request, responder)
            });
        let builder = match source {
            TabSource::Url(url) => builder.with_url(url),
            #[cfg(target_os = "macos")]
            TabSource::Opener(configuration) => {
                use wry::WebViewBuilderExtMacos;
                builder.with_webview_configuration(configuration)
            }
        };
        // The tab's jar, else the window's profile: its own cookies and
        // storage (macOS 14+). A popup has its store in the configuration.
        #[cfg(target_os = "macos")]
        let builder = match self.tab_store(tab_id) {
            Some(id) => {
                use wry::WebViewBuilderExtDarwin;
                builder.with_data_store_identifier(id)
            }
            None => builder,
        };
        let view = builder.build_as_child(window).map_err(WebViewError::InitError)?;
        #[cfg(target_os = "macos")]
        {
            let engine = self.clone();
            if let Err(e) = page_text::take_messages(&view, move |request| engine.page_message(tab_id, &request)) {
                warn!("Tab {}'s page messages stay with wry's handler: {}", tab_id, e);
            }
        }
        Ok(view)
    }

    /// What tab `tab_id`'s page posted (window.ipc), as wry or page_text hands it over.
    fn page_message(&self, tab_id: usize, request: &wry::http::Request<String>) {
        if let Err(e) = self.handle_ipc_message(tab_id, &request.uri().to_string(), request.body()) {
            error!("Failed to handle IPC message: {}", e);
        }
    }

    /// Lay window `key` out: its chrome, and every one of its tabs' webviews.
    fn update_webview_bounds(&self, key: usize) {
        let Some(tab_bar) = self.tab_bar.as_ref() else { return };
        tab_bar.update_bounds(key);
        self.layout_tab_views(key);
    }

    /// Size window `key`'s tab webviews: its split's tabs in their panes, the
    /// rest across the whole content area (hidden ones too, so a switch shows
    /// the page at the right size).
    fn layout_tab_views(&self, key: usize) {
        let Some(window) = self.tab_bar.as_ref().and_then(|t| t.window(key)) else { return };
        let full = chrome_and_content_bounds(&window).1;
        let (ids, split) = self.tabs.lock()
            .map(|t| (t.tabs_in(key).iter().map(|t| t.id).collect::<Vec<usize>>(), t.split_in(key).cloned()))
            .unwrap_or_default();
        let panes = split.as_ref().map(|s| tab_ui::split_bounds(&window, s.tabs.len(), s.axis)).unwrap_or_default();
        let views: Vec<(usize, Arc<Mutex<WebView>>)> = self.views.lock()
            .map(|views| ids.iter().filter_map(|id| views.get(id).map(|v| (*id, v.clone()))).collect())
            .unwrap_or_default();
        for (id, view) in views {
            let bounds = split.as_ref()
                .and_then(|s| s.tabs.iter().position(|t| *t == id))
                .and_then(|i| panes.get(i).cloned())
                .unwrap_or(full);
            if let Ok(view) = view.lock() {
                let _ = view.set_bounds(bounds);
            }
        }
    }

    /// Handle keyboard and window events with proper error handling and state management.
    ///
    /// # Supported keyboard shortcuts (Primary = Cmd on macOS, Ctrl elsewhere):
    /// - Primary+T: Create new tab
    /// - Primary+W: Close current tab
    /// - Primary+1..9: Switch to tab N
    /// - Alt+Left / Alt+Right: Back / Forward
    ///
    /// These only fire while the window itself has key focus; a focused page
    /// keeps its own keystrokes.
    fn handle_window_event(&mut self, event: &WindowEvent, key: usize) -> Result<(), String> {
        match event {
            WindowEvent::Resized(size) => {
                debug!("Handling window {} resize: {:?}", key, size);
                self.update_webview_bounds(key);
                Ok(())
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                // Dragged to a display with a different scale: the logical
                // layout is unchanged, but wry's units may not be.
                debug!("Scale factor changed to {}", scale_factor);
                self.update_webview_bounds(key);
                Ok(())
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.key_modifiers = *modifiers;
                Ok(())
            }
            WindowEvent::Focused(true) => {
                // "The active tab" (API, MCP, shortcuts) is this window's now.
                if let Ok(mut tabs) = self.tabs.lock() {
                    tabs.set_focused(key);
                }
                // Back from editing ~/.tinker/keybindings.json, say.
                self.reload_shortcuts_if_changed();
                Ok(())
            }
            WindowEvent::Focused(false) => {
                // A modifier released while another view had focus never reaches
                // us; don't let a stale Cmd/Ctrl turn a bare key into a shortcut.
                self.key_modifiers = tao::keyboard::ModifiersState::empty();
                Ok(())
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if !matches!(event.state, ElementState::Pressed) || event.repeat {
                    return Ok(());
                }
                // Keys reach the window only while no webview has focus; on
                // macOS the menu bar delivers them the rest of the time.
                let command = keymap::keystroke_from_tao(event.physical_key, self.key_modifiers)
                    .and_then(|keystroke| {
                        self.shortcuts.lock().ok().and_then(|s| s.command_for_keystroke(&keystroke))
                    });
                if let Some(command) = command {
                    debug!("Key command: {:?}", command);
                    self.handle_tab_command(command).map_err(|e| e.to_string())?;
                }
                Ok(())
            }
            WindowEvent::CloseRequested => {
                debug!("Window close requested");
                Ok(())
            }
            _ => Ok(())
        }
    }
}

/// A PNG of `target`'s visible area, delivered later on the UI thread:
/// WKWebView takeSnapshot on macOS, the DevTools Page.captureScreenshot on
/// Windows.
fn snapshot_png(target: &Arc<Mutex<WebView>>, finish: impl FnOnce(Result<Vec<u8>, String>) + 'static) {
        #[cfg(windows)]
        {
            use base64::{engine::general_purpose, Engine as _};
            use webview2_com::CallDevToolsProtocolMethodCompletedHandler;
            use windows::core::HSTRING;
            use wry::WebViewExtWindows;

            let Ok(view) = target.lock() else {
                return finish(Err("Failed to lock the webview".to_string()));
            };
            // Shared so a failed start can still report through `finish`.
            let finish = std::rc::Rc::new(std::cell::RefCell::new(Some(finish)));
            let finish_cb = finish.clone();
            let handler = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(
                move |hr, json: String| {
                    let png = hr.map_err(|e| format!("Page.captureScreenshot failed: {}", e))
                        .and_then(|_| {
                            let value: serde_json::Value = serde_json::from_str(&json)
                                .map_err(|e| format!("Bad captureScreenshot reply: {}", e))?;
                            let data = value["data"].as_str()
                                .ok_or("captureScreenshot reply has no data")?;
                            general_purpose::STANDARD.decode(data)
                                .map_err(|e| format!("Bad screenshot base64: {}", e))
                        });
                    if let Some(finish) = finish_cb.borrow_mut().take() {
                        finish(png);
                    }
                    Ok(())
                },
            ));
            let started = unsafe {
                view.controller().CoreWebView2().and_then(|webview| {
                    webview.CallDevToolsProtocolMethod(
                        &HSTRING::from("Page.captureScreenshot"),
                        &HSTRING::from(r#"{"format":"png"}"#),
                        &handler,
                    )
                })
            };
            if let Err(e) = started {
                if let Some(finish) = finish.borrow_mut().take() {
                    finish(Err(format!("Failed to start screenshot capture: {}", e)));
                }
            }
        }

        #[cfg(target_os = "macos")]
        {
            use block2::RcBlock;
            use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep, NSImage};
            use objc2_foundation::{NSDictionary, NSError};
            use wry::WebViewExtMacOS;

            let Ok(view) = target.lock() else {
                return finish(Err("Failed to lock the webview".to_string()));
            };
            let webview = view.webview();
            // WebKit calls back once, later, here on the main thread.
            let finish = std::cell::RefCell::new(Some(finish));
            let handler = RcBlock::new(move |image: *mut NSImage, error: *mut NSError| {
                // SAFETY: WebKit hands back a valid NSImage, or null and an NSError.
                let png = match unsafe { image.as_ref() } {
                    Some(image) => image.TIFFRepresentation()
                        .and_then(|tiff| NSBitmapImageRep::imageRepWithData(&tiff))
                        .and_then(|bitmap| unsafe {
                            bitmap.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new())
                        })
                        .map(|png| png.to_vec())
                        .ok_or_else(|| "Couldn't encode the snapshot as PNG".to_string()),
                    None => Err(format!(
                        "takeSnapshot failed: {}",
                        unsafe { error.as_ref() }
                            .map(|e| e.localizedDescription().to_string())
                            .unwrap_or_else(|| "no image".to_string())
                    )),
                };
                if let Some(finish) = finish.borrow_mut().take() {
                    finish(png);
                }
            });
            // SAFETY: on the main thread, with a block that outlives the call.
            unsafe { webview.takeSnapshotWithConfiguration_completionHandler(None, &handler) };
        }

        #[cfg(not(any(windows, target_os = "macos")))]
        {
            let _ = target;
            finish(Err("Screenshots aren't implemented for WebKitGTK yet".to_string()));
        }
}

/// Quit as Cmd+Q does. On macOS that's NSApp terminate:, sent on the next
/// run-loop turn so it starts outside this event handler (and its locks):
/// applicationWillTerminate then ends the loop through LoopDestroyed, which
/// saves the tabs and sweeps the cookie rules. Elsewhere, end the loop.
fn request_quit(control_flow: &mut ControlFlow) {
    #[cfg(target_os = "macos")]
    {
        use cocoa::appkit::NSApp;
        use cocoa::base::nil;
        use objc::{msg_send, sel, sel_impl};
        let _ = control_flow;
        // SAFETY: NSApp exists once the event loop runs; this is the main thread.
        unsafe {
            let app = NSApp();
            let _: () = msg_send![app, performSelector: sel!(terminate:) withObject: nil afterDelay: 0.0f64];
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        *control_flow = ControlFlow::Exit;
    }
}

/// Apply session and block rules before the app goes. WebKit answers on the
/// run loop, which the event loop no longer turns, so turn it here (1.5s at
/// most); whatever doesn't finish is swept again at the next launch.
fn sweep_cookies_at_quit() {
    // The window's jar and every jar a tab used, each under its own rules.
    let keepers: Vec<_> = cookies::all_keepers().into_iter().filter(|k| k.has_boundary_work()).collect();
    if keepers.is_empty() {
        return;
    }
    let left = std::rc::Rc::new(std::cell::Cell::new(keepers.len()));
    for keeper in keepers {
        let left = left.clone();
        keeper.sweep(cookies::Sweep::Boundary, Some(Box::new(move |_| left.set(left.get().saturating_sub(1)))));
    }
    #[cfg(target_os = "macos")]
    cookies::pump_until(|| left.get() == 0, std::time::Duration::from_millis(1500));
}

/// Two PNGs, one above the other (the chrome over the page), as one PNG.
fn stack_png(top: &[u8], bottom: &[u8]) -> Result<Vec<u8>, String> {
    let decode = |png: &[u8]| {
        image::load_from_memory(png).map(|img| img.to_rgba8()).map_err(|e| format!("Failed to decode a snapshot: {}", e))
    };
    let (top, bottom) = (decode(top)?, decode(bottom)?);
    let width = top.width().max(bottom.width());
    let mut canvas = image::RgbaImage::new(width, top.height() + bottom.height());
    image::imageops::replace(&mut canvas, &top, 0, 0);
    image::imageops::replace(&mut canvas, &bottom, 0, i64::from(top.height()));
    let mut png = Vec::new();
    image::DynamicImage::ImageRgba8(canvas)
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageOutputFormat::Png)
        .map_err(|e| format!("Failed to encode the stacked screenshot: {}", e))?;
    Ok(png)
}

/// Closed tabs Reopen Closed Tab can bring back: the most recent 25, skipping
/// blank pages and the control center (Cmd+T makes another).
const CLOSED_TABS_KEPT: usize = 25;

fn remember_closed(closed: &Mutex<Vec<(String, Option<String>)>>, url: &str, jar: Option<String>) {
    if url.is_empty() || url == "about:blank" || newtab::is_newtab_url(url) {
        return;
    }
    if let Ok(mut closed) = closed.lock() {
        closed.push((url.to_string(), jar));
        if closed.len() > CLOSED_TABS_KEPT {
            closed.remove(0);
        }
    }
}

/// `script` wrapped to report its value over IPC as a `jsResult` tagged `id`,
/// with `token` (expect_reply's). The value is the script's completion value
/// (it runs through `eval`); a returned Promise is awaited first, so
/// `fetch(..).then(..)` and async IIFEs answer with what they resolve to. A
/// value JSON can't carry, and a throw or rejection, come back as errors.
fn js_bridge_script(id: u64, token: &str, script: &str) -> String {
    let code = js::literal(&script);
    let token = js::literal(&token);
    format!(
        r#"(function() {{
  function post(ok, value) {{
    var msg;
    try {{
      msg = ok
        ? JSON.stringify({{ type: "jsResult", id: {id}, token: {token}, ok: true, result: (value === undefined ? null : value) }})
        : JSON.stringify({{ type: "jsResult", id: {id}, token: {token}, ok: false, error: String(value) }});
    }} catch (e) {{
      msg = JSON.stringify({{ type: "jsResult", id: {id}, token: {token}, ok: false, error: "the result can't be sent as JSON: " + String(e) }});
    }}
    window.ipc.postMessage(msg);
  }}
  try {{
    var __r = eval({code});
    if (__r && typeof __r.then === "function") {{
      __r.then(function (v) {{ post(true, v); }}, function (e) {{ post(false, e); }});
    }} else {{
      post(true, __r);
    }}
  }} catch (e) {{
    post(false, e);
  }}
}})();"#
    )
}

/// `~/.tinker/screenshots`: the app can start with any working directory
/// (Tinker.app starts in `/`).
fn default_screenshot_dir() -> String {
    session::default_session_path()
        .with_file_name("screenshots")
        .to_string_lossy()
        .to_string()
}

/// What a tab's webview starts from.
/// Which toolbar button's options menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OptionsMenu {
    Split,
    Mirror,
}

/// What the split and mirror menus show checked.
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, Default)]
struct MirrorMenuState {
    /// Panes of the split on screen (1: none).
    panes: usize,
    rows: bool,
    on: bool,
    hover: bool,
    delay_ms: u32,
    spread_px: u32,
    spread_ms: u32,
    seed: u64,
}

/// The split or mirror button's menu lines for `state`.
#[cfg(target_os = "macos")]
fn options_menu_items(which: OptionsMenu, state: &MirrorMenuState) -> Vec<menu::TabMenuItem> {
    use menu::TabMenuItem::{Action, Header, Separator};
    let pick = |title: &str, command: TabCommand, checked: bool| Action { title: title.to_string(), command, enabled: true, checked };
    // A list of choices, plus the current value when the list hasn't got it
    // (one set from the command line, say).
    let choices = |items: &mut Vec<menu::TabMenuItem>, current: u32, list: &[(u32, &str)], custom: String, make: &dyn Fn(u32) -> TabCommand| {
        for &(value, title) in list {
            items.push(pick(title, make(value), value == current));
        }
        if !list.iter().any(|&(value, _)| value == current) {
            items.push(pick(&custom, make(current), true));
        }
    };
    let (panes, rows) = (state.panes, state.rows);
    if which == OptionsMenu::Split {
        return vec![
            pick("Two Panes", TabCommand::SplitView { count: 2, rows }, panes == 2),
            pick("Three Panes", TabCommand::SplitView { count: 3, rows }, panes == 3),
            pick("Stacked", TabCommand::SplitView { count: panes.max(2), rows: !rows }, panes > 1 && rows),
            Separator,
            pick("Single View", TabCommand::SplitView { count: 0, rows: false }, panes <= 1),
        ];
    }
    let mut items = vec![
        pick("Mirror Input Across Panes", TabCommand::ToggleMirror, state.on),
        pick("Mirror Hover", TabCommand::MirrorHover { on: !state.hover }, state.hover),
        Separator,
        Header("Delay Between Panes".into()),
    ];
    choices(&mut items, state.delay_ms, &[(0, "All at Once"), (250, "0.25 s Apart"), (500, "0.5 s Apart"), (1000, "1 s Apart"), (2000, "2 s Apart")],
        format!("{} ms Apart", state.delay_ms), &|ms| TabCommand::MirrorDelay { ms });
    items.push(Separator);
    items.push(Header("Spread, for Testing".into()));
    choices(&mut items, state.spread_px, &[(0, "On the Spot"), (2, "Within 2 px"), (5, "Within 5 px"), (10, "Within 10 px")],
        format!("Within {} px", state.spread_px), &|px| TabCommand::MirrorSpread { px: Some(px), ms: None });
    items.push(Separator);
    choices(&mut items, state.spread_ms, &[(0, "No Extra Wait"), (100, "Up to 0.1 s More"), (250, "Up to 0.25 s More"), (500, "Up to 0.5 s More")],
        format!("Up to {} ms More", state.spread_ms), &|ms| TabCommand::MirrorSpread { px: None, ms: Some(ms) });
    if state.on && (state.spread_px > 0 || state.spread_ms > 0) {
        items.push(Separator);
        items.push(Header(format!("Seed {}", state.seed)));
    }
    items
}

/// A history step a mirroring split's followers take with their leader.
#[derive(Debug, Clone, Copy)]
enum Step {
    Back,
    Forward,
    Reload,
}

enum TabSource<'a> {
    /// Load this URL.
    Url(&'a str),
    /// A window.open popup: the configuration WebKit passed with the request.
    /// WebKit loads the request into the view once the handler returns it.
    #[cfg(target_os = "macos")]
    Opener(objc2::rc::Retained<objc2_web_kit::WKWebViewConfiguration>),
}

impl std::fmt::Debug for TabSource<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TabSource::Url(url) => f.write_str(url),
            #[cfg(target_os = "macos")]
            TabSource::Opener(_) => f.write_str("(popup, loaded by WebKit)"),
        }
    }
}

/// A window argument: "new" (None: a new window) or a window's number.
fn parse_window(window: &str) -> Result<Option<usize>, String> {
    match window.trim() {
        "new" => Ok(None),
        n => n.parse::<usize>().map(Some).map_err(|_| format!("window {:?}: \"new\" or a window's number (tinker ctl tab list shows them)", n)),
    }
}

/// A tab view's WKWebView, by address: how popup_close knows which tab
/// WebKit means.
#[cfg(target_os = "macos")]
fn view_key(view: &WebView) -> usize {
    use wry::WebViewExtMacOS;
    objc2::rc::Retained::as_ptr(&view.webview()) as usize
}

/// window.close() from a popup tab. wry's UI delegate has no
/// webViewDidClose:, so WebKit's close request went nowhere and a sign-in
/// popup sat open, blank, after it was done. Tinker adds the method to wry's
/// delegate class; it closes the tab of a watched popup view and ignores the
/// rest. UI thread only, as WebKit's delegate calls are.
#[cfg(target_os = "macos")]
mod popup_close {
    use std::cell::RefCell;
    use std::collections::HashMap;

    use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
    use objc2::{msg_send, sel};
    use objc2_web_kit::WKWebView;
    use tracing::debug;

    thread_local! {
        /// Popup views by address, and what closes each one's tab.
        static WATCHED: RefCell<HashMap<usize, Box<dyn Fn()>>> = RefCell::new(HashMap::new());
    }

    /// Give the delegate class of `opener`'s UI delegate a webViewDidClose:.
    /// Every wry view's delegate is that class, so the first call adds it and
    /// the rest find it there.
    pub fn install(opener: &WKWebView) {
        // SAFETY: UIDelegate is a plain getter; wry sets one on every view.
        let delegate: Option<objc2::rc::Retained<AnyObject>> = unsafe { msg_send![opener, UIDelegate] };
        let Some(delegate) = delegate else { return };
        let class: &AnyClass = delegate.class();
        // SAFETY: the function matches the selector's types (v@:@), and
        // class_addMethod leaves an existing method alone.
        let added = unsafe {
            let imp = std::mem::transmute::<
                unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject),
                Imp,
            >(did_close);
            objc2::ffi::class_addMethod(
                class as *const AnyClass as *mut AnyClass,
                sel!(webViewDidClose:),
                imp,
                c"v@:@".as_ptr(),
            )
        };
        if added.as_bool() {
            debug!("webViewDidClose: added to {}", class.name().to_string_lossy());
        }
    }

    /// Close a popup's tab when its page closes itself.
    pub fn watch(view: usize, close: Box<dyn Fn()>) {
        WATCHED.with(|watched| watched.borrow_mut().insert(view, close));
    }

    /// The tab closed some other way.
    pub fn forget(view: usize) {
        WATCHED.with(|watched| watched.borrow_mut().remove(&view));
    }

    unsafe extern "C-unwind" fn did_close(_this: *mut AnyObject, _cmd: Sel, webview: *mut AnyObject) {
        // Taken out before it runs: closing queues a tab command, and the
        // view is gone after that.
        let close = WATCHED.with(|watched| watched.borrow_mut().remove(&(webview as usize)));
        if let Some(close) = close {
            debug!("Popup closed itself");
            close();
        }
    }
}

impl Clone for BrowserEngine {
    fn clone(&self) -> Self {
        BrowserEngine {
            headless: self.headless,
            events: self.events.clone(),
            player: self.player.clone(),
            recorder: self.recorder.clone(),
            event_viewer: self.event_viewer.clone(),
            tabs: self.tabs.clone(),
            tab_bar: self.tab_bar.clone(),
            views: self.views.clone(),
            pending_windows: self.pending_windows.clone(),
            restored_frames: self.restored_frames.clone(),
            initial_url: self.initial_url.clone(),
            running: self.running,
            visual_tester: self.visual_tester.clone(),
            dom_inspector: self.dom_inspector.clone(),
            network_monitor: self.network_monitor.clone(),
            performance_monitor: self.performance_monitor.clone(),
            console_monitor: self.console_monitor.clone(),
            pending_js: self.pending_js.clone(),
            next_js_id: self.next_js_id.clone(),
            js_callbacks: self.js_callbacks.clone(),
            js_routes: self.js_routes.clone(),
            refused_replies: self.refused_replies.clone(),
            documents: self.documents.clone(),
            page_tokens: self.page_tokens.clone(),
            key_modifiers: self.key_modifiers,
            session_path: self.session_path.clone(),
            chrome_theme: self.chrome_theme.clone(),
            settings: self.settings.clone(),
            shortcuts: self.shortcuts.clone(),
            closed_tabs: self.closed_tabs.clone(),
            zoom_levels: self.zoom_levels.clone(),
            throwaway: self.throwaway.clone(),
            refused: self.refused.clone(),
            titlebar_standard: self.titlebar_standard.clone(),
            api_port: self.api_port,
            broker_url: self.broker_url.clone(),
            mqtt_control: self.mqtt_control,
            api_events: self.api_events.clone(),
            command_pump: self.command_pump.clone(),
            profile: self.profile.clone(),
            mirror: self.mirror.clone(),
            mirror_roles: self.mirror_roles.clone(),
            mirror_tokens: self.mirror_tokens.clone(),
            compare: self.compare.clone(),
        }
    }
}

/// What tests can't ask a webview for, there being none: the URL of the page each tab shows,
/// and the scripts sent into tabs.
#[cfg(test)]
mod test_pages {
    use std::cell::RefCell;
    use std::collections::HashMap;

    thread_local! {
        static PAGES: RefCell<HashMap<usize, String>> = RefCell::new(HashMap::new());
        static SCRIPTS: RefCell<Vec<(usize, String)>> = const { RefCell::new(Vec::new()) };
    }

    /// Tab `tab` shows `url`, as WebKit would report it.
    pub fn show(tab: usize, url: &str) {
        PAGES.with(|pages| pages.borrow_mut().insert(tab, url.to_string()));
    }

    pub fn main_frame(tab: usize) -> Option<String> {
        PAGES.with(|pages| pages.borrow().get(&tab).cloned())
    }

    pub fn record(tab: usize, script: &str) {
        SCRIPTS.with(|scripts| scripts.borrow_mut().push((tab, script.to_string())));
    }

    /// The scripts sent into tabs on this thread since the last take.
    pub fn take() -> Vec<(usize, String)> {
        SCRIPTS.with(|scripts| std::mem::take(&mut *scripts.borrow_mut()))
    }

    /// `url` as wry hands a sender's URL to the IPC handler: through http::Uri, fragment gone.
    pub fn sender(url: &str) -> String {
        url.parse::<wry::http::Uri>().map(|uri| uri.to_string()).unwrap_or_default()
    }

    /// The sender wry reports for a message from a document at `url` in tab `tab`: that URL, but
    /// on Linux WebKitGTK's current URI for the tab, whichever document sent it.
    pub fn sender_in(tab: usize, url: &str) -> String {
        if cfg!(target_os = "linux") {
            sender(&main_frame(tab).unwrap_or_default())
        } else {
            sender(url)
        }
    }

    /// Tab `tab` showing `page` (as WebKit reports it), whose main frame posts `message`.
    pub fn post_from(engine: &super::BrowserEngine, tab: usize, page: &str, message: &serde_json::Value) {
        show(tab, page);
        engine.handle_ipc_message(tab, &sender(page), &message.to_string()).unwrap();
    }

    /// Tab `tab`'s page, at the URL the tab has, posting `message`.
    pub fn post(engine: &super::BrowserEngine, tab: usize, message: &serde_json::Value) {
        let page = engine.tabs.lock().unwrap().get_tab(tab).unwrap().url.clone();
        post_from(engine, tab, &page, message);
    }

    /// Serve Tinker's page at `url` to tab `tab`, as its view asks for it: the token the page
    /// sends with its requests.
    pub fn serve(engine: &super::BrowserEngine, tab: usize, url: &str) -> String {
        let request = wry::http::Request::builder().uri(url).body(Vec::new()).unwrap();
        let page = super::newtab::handle(&super::newtab::PageState::new(engine, tab), &request);
        let html = String::from_utf8_lossy(page.body()).to_string();
        let data = html.split("const TINKER = ").nth(1).and_then(|rest| rest.split(";\n").next()).unwrap();
        serde_json::from_str::<serde_json::Value>(data).unwrap()["token"].as_str().unwrap().to_string()
    }

    /// `message` as one of Tinker's pages sends it, with its `token`.
    pub fn signed(message: &serde_json::Value, token: &str) -> serde_json::Value {
        let mut message = message.clone();
        message["token"] = serde_json::json!(token);
        message
    }
}

#[cfg(test)]
mod bridge_tests {
    use super::js_bridge_script;

    #[test]
    fn bridge_awaits_promises_and_reports_unsendable_values() {
        let user = "fetch('/x').then(r => r.status) // </script>\u{2028}";
        let script = js_bridge_script(7, "t0k3n", user);
        assert!(script.contains(r#"typeof __r.then === "function""#), "awaits a returned Promise");
        assert_eq!(script.matches(r#"id: 7, token: "t0k3n", ok: "#).count(), 3, "every answer carries its token");
        assert!(script.contains("can't be sent as JSON"));
        // The user script is a JSON string literal, never spliced in raw.
        let literal = script.split("eval(").nth(1).and_then(|rest| rest.split(");\n").next()).unwrap();
        assert_eq!(serde_json::from_str::<String>(literal).unwrap(), user);
    }

    /// The sources a Content-Security-Policy gives scripts: its script-src, else its default-src.
    fn script_sources(policy: &str) -> Vec<String> {
        let directive = |name: &str| {
            policy.split(';').map(str::trim).find_map(|d| d.strip_prefix(name).filter(|rest| rest.is_empty() || rest.starts_with(' ')).map(|rest| rest.split_whitespace().map(str::to_string).collect::<Vec<_>>()))
        };
        directive("script-src").or_else(|| directive("default-src")).unwrap_or_default()
    }

    #[test]
    fn the_chrome_and_tinker_s_pages_let_the_bridge_eval() {
        // A page's policy governs an eval inside an evaluated script, and the bridge is one.
        assert!(js_bridge_script(1, "t", "1").contains("eval("));
        let chrome = include_str!("../templates/tab_bar.html");
        let policy = chrome.split("http-equiv=\"Content-Security-Policy\" content=\"").nth(1).and_then(|rest| rest.split('"').next()).unwrap();
        for (page, policy) in [("the chrome", policy.to_string()), ("Tinker's pages", super::newtab::page_csp("n0nce"))] {
            let sources = script_sources(&policy);
            assert!(sources.iter().any(|s| s == "'unsafe-eval'"), "{page}: {policy}");
            assert!(!sources.iter().any(|s| s == "'unsafe-inline'" || s == "*" || s.ends_with(':')), "{page} runs what it didn't write: {policy}");
        }
        assert!(policy.contains("default-src 'none'"), "{policy}");
    }
}

#[cfg(test)]
mod playback_tests {
    use super::*;
    use super::replay::{BrowserConfig, EventRecord, Recording, RecordingMetadata};

    /// A recording of `events`, 100 ms apart.
    fn recording(events: Vec<BrowserEvent>) -> Recording {
        let count = events.len();
        Recording {
            version: "1.0".to_string(),
            metadata: RecordingMetadata {
                id: "test".to_string(),
                name: "test".to_string(),
                description: None,
                created_at: 0,
                modified_at: 0,
                duration_ms: 100 * count as u64,
                event_count: count,
                start_url: "about:blank".to_string(),
                browser_config: BrowserConfig {
                    viewport_width: 1280,
                    viewport_height: 800,
                    user_agent: None,
                    javascript_enabled: true,
                    custom: serde_json::json!({}),
                },
                tags: Vec::new(),
                custom: serde_json::json!({}),
            },
            events: events.into_iter().enumerate()
                .map(|(i, event)| EventRecord { timestamp_ms: 100 * i as u64, event, metadata: None })
                .collect(),
            snapshots: Vec::new(),
        }
    }

    fn navigation(url: &str) -> BrowserEvent {
        BrowserEvent::Navigation { url: url.to_string() }
    }

    #[test]
    fn step_forward_plays_the_next_event() {
        let mut engine = BrowserEngine::new(true, None, None);
        let tab = engine.create_tab("https://example.com/start").unwrap();
        engine.player.lock().unwrap().load_recording(recording(vec![navigation("https://example.com/next")]));

        engine.handle_command(BrowserCommand::StepForward).unwrap();

        assert_eq!(engine.tabs.lock().unwrap().get_tab(tab).unwrap().url, "https://example.com/next");
        assert_eq!(engine.player.lock().unwrap().get_current_index(), 1);
    }

    #[test]
    fn a_replay_plays_through_the_engine_pump_without_a_broker() {
        let mut engine = BrowserEngine::new(false, None, None);
        let (pump, commands) = std::sync::mpsc::channel();
        engine.command_pump = Some(pump);
        engine.player.lock().unwrap().load_recording(recording(vec![
            navigation("https://example.com/a"),
            navigation("https://example.com/b"),
        ]));

        engine.start_replay().unwrap();

        for expected in ["https://example.com/a", "https://example.com/b"] {
            match commands.recv_timeout(Duration::from_secs(5)) {
                Ok(BrowserCommand::PlayEvent { event: BrowserEvent::Navigation { url } }) => assert_eq!(url, expected),
                other => panic!("expected {expected} played, got {other:?}"),
            }
        }
    }
}

#[cfg(test)]
mod event_delivery_tests {
    use super::*;

    #[test]
    fn without_a_broker_events_reach_ws_clients_from_the_engine() {
        let mut engine = BrowserEngine::new(true, None, None);
        let (api_events, mut ws) = broadcast::channel(8);
        engine.api_events = Some(api_events);

        engine.publish_event(BrowserEvent::TabActivated { id: 7 }).unwrap();

        assert!(matches!(ws.try_recv(), Ok(BrowserEvent::TabActivated { id: 7 })));
    }

    #[test]
    fn with_a_broker_the_engine_leaves_ws_clients_to_the_event_system() {
        let events = Arc::new(Mutex::new(EventSystem::new("localhost", "tinker-test")));
        let mut engine = BrowserEngine::new(true, Some(events), None);
        let (api_events, mut ws) = broadcast::channel(8);
        engine.api_events = Some(api_events);

        engine.publish_event(BrowserEvent::TabActivated { id: 7 }).unwrap();

        // Nothing from the engine: the event system forwards what it publishes, and this one
        // wasn't given the stream.
        assert!(ws.try_recv().is_err());
    }
}

#[cfg(test)]
mod reply_tests {
    use super::*;

    /// Stand in for an API or MCP caller: wait on `id` as `js_value` does.
    fn await_reply(engine: &BrowserEngine, id: u64) -> oneshot::Receiver<Result<String, String>> {
        let (tx, rx) = oneshot::channel();
        engine.pending_js.lock().unwrap().insert(id, tx);
        rx
    }

    fn reply(rx: &mut oneshot::Receiver<Result<String, String>>) -> Result<serde_json::Value, String> {
        rx.try_recv()
            .expect("the engine answered")
            .map(|json| serde_json::from_str(&json).unwrap())
    }

    /// A 10x10 white page with its first `changed` pixels black.
    fn page(changed: u32) -> image::RgbaImage {
        let mut pixels = image::RgbaImage::from_pixel(10, 10, image::Rgba([255, 255, 255, 255]));
        for x in 0..changed {
            pixels.put_pixel(x, 0, image::Rgba([0, 0, 0, 255]));
        }
        pixels
    }

    /// `page(changed)` as the screenshot a baseline is made from.
    fn shot(tester: &VisualTester, changed: u32) -> ScreenshotResult {
        tester.capture_from_data(page(changed).as_raw(), 10, 10, ScreenshotOptions::default()).unwrap()
    }

    #[test]
    fn a_visual_test_passes_within_max_and_draws_what_changed() {
        let dir = std::env::temp_dir().join(format!("tinker-visual-verdict-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let tester = VisualTester::new(dir.to_string_lossy().to_string());
        tester.create_baseline(&shot(&tester, 0), "home").unwrap();

        let same = BrowserEngine::check_against_baseline(&tester, "home", &page(0), 0.1, 0.5).unwrap();
        assert_eq!(same["passed"], true);
        assert_eq!(same["percent"], 0.0);
        assert_eq!(same["total_pixels"], 100);
        assert_eq!(same["diff"], serde_json::Value::Null, "nothing changed, nothing drawn");

        let changed = BrowserEngine::check_against_baseline(&tester, "home", &page(2), 0.1, 0.5).unwrap();
        assert_eq!(changed["name"], "home");
        assert_eq!(changed["passed"], false, "2% changed, 0.5% allowed");
        assert_eq!(changed["percent"], 2.0);
        assert_eq!(changed["differing_pixels"], 2);
        assert_eq!((changed["tolerance"].as_f64(), changed["max"].as_f64()), (Some(0.1), Some(0.5)));
        let diff = changed["diff"].as_str().expect("a diff image was written");
        assert_eq!(std::path::Path::new(diff), dir.join("diff_home.png"));
        assert!(image::open(diff).is_ok(), "the diff is a readable image");

        let allowed = BrowserEngine::check_against_baseline(&tester, "home", &page(2), 0.1, 5.0).unwrap();
        assert_eq!(allowed["passed"], true);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_visual_test_without_its_baseline_says_which() {
        let dir = std::env::temp_dir().join(format!("tinker-visual-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let tester = VisualTester::new(dir.to_string_lossy().to_string());
        let err = BrowserEngine::check_against_baseline(&tester, "never-made", &page(0), 0.1, 0.5).unwrap_err();
        assert!(err.contains("Failed to load baseline 'never-made'"), "{}", err);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn visual_commands_answer_why_when_there_is_no_page() {
        let mut engine = BrowserEngine::new(false, None, None);
        let mut test = await_reply(&engine, 1);
        let mut baseline = await_reply(&engine, 2);
        engine.handle_command(BrowserCommand::RunVisualTest {
            test_name: "home".to_string(), tolerance: 0.1, options: None, max: None, id: Some(1),
        }).unwrap();
        engine.handle_command(BrowserCommand::CreateBaseline {
            test_name: "home".to_string(), options: None, id: Some(2),
        }).unwrap();
        assert_eq!(reply(&mut test).unwrap_err(), "No content view available");
        assert_eq!(reply(&mut baseline).unwrap_err(), "No content view available");
    }

    #[test]
    fn a_measure_answers_its_duration_or_the_missing_marker() {
        let mut engine = BrowserEngine::new(false, None, None);
        for name in ["start", "end"] {
            engine.handle_command(BrowserCommand::AddPerformanceMarker { name: name.to_string(), metadata: None }).unwrap();
        }
        let mut measured = await_reply(&engine, 1);
        let mut missing = await_reply(&engine, 2);
        engine.handle_command(BrowserCommand::AddPerformanceMeasure {
            name: "load".to_string(), start_mark: "start".to_string(), end_mark: "end".to_string(), id: Some(1),
        }).unwrap();
        engine.handle_command(BrowserCommand::AddPerformanceMeasure {
            name: "load".to_string(), start_mark: "start".to_string(), end_mark: "never-marked".to_string(), id: Some(2),
        }).unwrap();

        let measure = reply(&mut measured).unwrap();
        assert_eq!(measure["name"], "load");
        assert!(measure["duration_ms"].as_f64().is_some_and(|ms| ms >= 0.0), "{}", measure);
        let err = reply(&mut missing).unwrap_err();
        assert!(err.contains("'never-marked'"), "{}", err);
    }

    #[test]
    fn save_after_stop_answers_the_path_written() {
        let path = std::env::temp_dir().join(format!("tinker-saved-recording-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut engine = BrowserEngine::new(false, None, None);
        engine.handle_command(BrowserCommand::StartRecording {
            name: "checkout".to_string(), start_url: "https://example.com".to_string(),
        }).unwrap();
        for url in ["https://example.com/cart", "https://example.com/pay"] {
            engine.handle_command(BrowserCommand::RecordEvent { event: BrowserEvent::Navigation { url: url.to_string() } }).unwrap();
        }
        engine.handle_command(BrowserCommand::StopRecording).unwrap();

        let mut saved = await_reply(&engine, 1);
        engine.handle_command(BrowserCommand::SaveRecording { path: path.to_string_lossy().to_string(), id: Some(1) }).unwrap();
        let saved = reply(&mut saved).unwrap();
        assert_eq!(std::path::Path::new(saved["path"].as_str().unwrap()), std::path::absolute(&path).unwrap());
        let written: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let events = written["events"].as_array().unwrap();
        assert_eq!(saved["events"], events.len());
        assert!(events.iter().any(|e| e["event"]["Navigation"]["url"] == "https://example.com/pay"), "{}", written);
        let _ = std::fs::remove_file(&path);
    }

    /// REST, /ws and MQTT clients from before the reply ids still send these.
    #[test]
    fn commands_without_a_reply_id_keep_their_json() {
        for old in [
            r#"{"create_baseline":{"test_name":"home","options":null}}"#,
            r#"{"run_visual_test":{"test_name":"home","tolerance":0.1,"options":null}}"#,
            r#"{"add_performance_measure":{"name":"load","start_mark":"a","end_mark":"b"}}"#,
            r#"{"save_recording":{"path":"/tmp/checkout.json"}}"#,
        ] {
            let command: BrowserCommand = serde_json::from_str(old).expect(old);
            assert_eq!(serde_json::to_string(&command).unwrap(), old);
        }
        let asked: BrowserCommand = serde_json::from_str(r#"{"run_visual_test":{"test_name":"home","tolerance":0.1,"options":null,"max":2.0,"id":7}}"#).unwrap();
        assert!(matches!(asked, BrowserCommand::RunVisualTest { max: Some(max), id: Some(7), .. } if max == 2.0));
    }

    #[test]
    fn save_with_nothing_recorded_answers_why() {
        let path = std::env::temp_dir().join(format!("tinker-never-saved-{}.json", std::process::id()));
        let mut engine = BrowserEngine::new(false, None, None);
        let mut saved = await_reply(&engine, 1);
        engine.handle_command(BrowserCommand::SaveRecording { path: path.to_string_lossy().to_string(), id: Some(1) }).unwrap();
        assert_eq!(reply(&mut saved).unwrap_err(), "Failed to save recording: No recording to save");
        assert!(!path.exists());
    }
}

#[cfg(all(test, target_os = "macos"))]
mod mirror_menu_tests {
    use super::*;
    use super::menu::TabMenuItem;

    /// The ticked lines' titles, and every line's title.
    fn ticked(items: &[TabMenuItem]) -> (Vec<String>, Vec<String>) {
        let mut ticks = Vec::new();
        let mut all = Vec::new();
        for item in items {
            match item {
                TabMenuItem::Action { title, checked, .. } => {
                    if *checked {
                        ticks.push(title.clone());
                    }
                    all.push(title.clone());
                }
                TabMenuItem::Header(title) => all.push(title.clone()),
                TabMenuItem::Separator => {}
            }
        }
        (ticks, all)
    }

    #[test]
    fn each_button_has_its_own_menu() {
        let state = MirrorMenuState { panes: 3, rows: false, on: true, hover: false, delay_ms: 500, spread_px: 0, spread_ms: 0, seed: 9 };
        let (ticks, all) = ticked(&options_menu_items(OptionsMenu::Split, &state));
        assert_eq!(all, vec!["Two Panes", "Three Panes", "Stacked", "Single View"]);
        assert_eq!(ticks, vec!["Three Panes"]);
        let (ticks, all) = ticked(&options_menu_items(OptionsMenu::Mirror, &state));
        assert!(!all.iter().any(|t| t.contains("Panes") && t != "Mirror Input Across Panes" && t != "Delay Between Panes"), "no split lines: {all:?}");
        assert_eq!(ticks, vec!["Mirror Input Across Panes", "0.5 s Apart", "On the Spot", "No Extra Wait"]);
        assert!(!all.iter().any(|t| t.starts_with("Seed")), "no seed without a spread");
    }

    #[test]
    fn values_the_menu_lacks_show_and_a_spread_shows_its_seed() {
        let state = MirrorMenuState { panes: 1, rows: false, on: true, hover: true, delay_ms: 300, spread_px: 7, spread_ms: 250, seed: 42 };
        let (ticks, all) = ticked(&options_menu_items(OptionsMenu::Mirror, &state));
        assert_eq!(ticks, vec!["Mirror Input Across Panes", "Mirror Hover", "300 ms Apart", "Within 7 px", "Up to 0.25 s More"]);
        assert!(all.contains(&"Seed 42".to_string()));
        let (ticks, _) = ticked(&options_menu_items(OptionsMenu::Split, &state));
        assert_eq!(ticks, vec!["Single View"]);
    }
}

#[cfg(test)]
mod log_privacy_tests {
    use super::*;
    use serde_json::json;

    /// What a page knows: it must never reach the log, at any level.
    const SECRET: &str = "s3cret";

    fn post(engine: &BrowserEngine, tab: usize, message: serde_json::Value) {
        test_pages::post(engine, tab, &message);
    }

    #[test]
    fn page_text_never_reaches_the_log_even_at_trace() {
        let mut engine = BrowserEngine::new(true, None, None);
        let tab = engine.create_tab("about:blank").unwrap();
        engine.console_monitor.lock().unwrap().start_monitoring();
        engine.network_monitor.lock().unwrap().start_monitoring();

        let out = crate::logging::capture_logs(Some("trace"), || {
            post(&engine, tab, json!({ "type": "console", "level": "log", "message": format!("order for {SECRET}"), "url": format!("https://app.test/?t={SECRET}") }));
            post(&engine, tab, json!({
                "type": "jsError", "message": format!("TypeError: {SECRET}"), "stack": format!("at https://app.test/a.js?{SECRET}:1:1"),
                "filename": format!("https://app.test/a.js?t={SECRET}"), "line": 1, "column": 1, "errorType": "TypeError",
            }));
            post(&engine, tab, json!({ "type": "titleChanged", "title": format!("Acme freezer {SECRET}") }));
            post(&engine, tab, json!({ "type": SECRET }));
            post(&engine, tab, json!({ "type": "netRequest", "id": format!("1-{SECRET}"), "method": "GET", "url": format!("https://app.test/api?t={SECRET}"), "kind": "fetch" }));
            for event in [
                BrowserEvent::TabTitleChanged { id: tab, title: format!("Acme freezer {SECRET}") },
                BrowserEvent::ConsoleMessage { level: "log".into(), message: SECRET.into(), timestamp: 0, stack_trace: Some(SECRET.into()) },
                BrowserEvent::JavaScriptError { message: SECRET.into(), stack: SECRET.into(), filename: SECRET.into(), line: 1, column: 1 },
                BrowserEvent::NetworkRequest { request: json!({ "url": format!("https://app.test/?t={SECRET}") }) },
                BrowserEvent::CommandReceived { command: format!(r#"{{"execute_java_script":{{"id":1,"script":"{SECRET}"}}}}"#) },
            ] {
                engine.execute_event(event).unwrap();
            }
            engine.navigate(&format!("https://u:{SECRET}@app.test/devices?org=7&token={SECRET}#top")).unwrap();
            engine.start_recording("audit".into(), format!("https://app.test/?t={SECRET}")).unwrap();
        });

        assert!(out.contains("Adding a console log message (") && out.contains("Adding a JavaScript error ("), "{out}");
        assert!(out.contains(&format!("Ignoring an IPC message of unknown type from tab {tab} (6 bytes)")), "{out}");
        assert!(out.contains(&format!("Recording network request {tab}:\n")), "{out}");
        assert!(out.contains("Replay: skipping informational event browser/tabs/title"), "{out}");
        assert!(out.contains(&format!("Navigating tab {tab}\n")), "{out}");
        assert!(out.contains(&format!("Tab {tab} navigates to https://app.test/devices?org&token\n")), "{out}");
        assert!(out.contains("Started recording 'audit'\n") && out.contains("Recording 'audit' starts at https://app.test/?t\n"), "{out}");
        assert!(!out.contains(SECRET) && !out.contains("Acme"), "{out}");
    }

    #[test]
    fn at_info_a_navigation_names_the_tab_not_the_page() {
        let mut engine = BrowserEngine::new(true, None, None);
        let tab = engine.create_tab("about:blank").unwrap();
        let out = crate::logging::capture_logs(None, || engine.navigate("https://app.test/devices/42?org=7").unwrap());
        assert!(out.contains(&format!("Navigating tab {tab}\n")), "{out}");
        assert!(!out.contains("app.test"), "{out}");
    }

    #[test]
    fn window_events_log_as_their_variant() {
        assert_eq!(crate::logging::variant_name(&WindowEvent::ReceivedImeText(SECRET.into())), "ReceivedImeText");
        assert_eq!(crate::logging::variant_name(&WindowEvent::DroppedFile("/Users/dan/customers.csv".into())), "DroppedFile");
    }

    /// A jar that answers at once and counts what it's asked.
    #[derive(Default)]
    struct CountingJar {
        cookies: std::cell::RefCell<Vec<cookies::CookieRecord>>,
        asked: std::cell::Cell<usize>,
    }

    impl CountingJar {
        fn ask(&self) {
            self.asked.set(self.asked.get() + 1);
        }
    }

    impl cookies::Jar for CountingJar {
        fn all(&self, done: cookies::Done<Vec<cookies::CookieRecord>>) {
            self.ask();
            done(Ok(self.cookies.borrow().clone()))
        }
        fn set(&self, cookies: Vec<cookies::CookieRecord>, done: cookies::Done<usize>) {
            self.ask();
            let count = cookies.len();
            self.cookies.borrow_mut().extend(cookies);
            done(Ok(count))
        }
        fn delete(&self, _: Vec<cookies::CookieRecord>, done: cookies::Done<usize>) {
            self.ask();
            done(Ok(0))
        }
        fn sites(&self, done: cookies::Done<Vec<cookies::SiteData>>) {
            self.ask();
            done(Ok(Vec::new()))
        }
        fn remove_site_data(&self, _: Option<String>, done: cookies::Done<Vec<String>>) {
            self.ask();
            done(Ok(Vec::new()))
        }
    }

    /// This thread's keeper, over a counting jar, with fixtures from `fixtures`.
    fn install_keeper(fixtures: std::path::PathBuf) -> std::rc::Rc<CountingJar> {
        let jar = std::rc::Rc::new(CountingJar::default());
        let settings = Arc::new(Mutex::new(settings::Settings::default()));
        cookies::install(cookies::Keeper::new(jar.clone(), settings, None, cookies::Profile::default()).with_dirs(None, fixtures));
        jar
    }

    #[test]
    fn only_tinker_s_own_pages_reach_the_jar_and_the_rest_warn_once() {
        let jar = install_keeper(std::env::temp_dir());
        let mut engine = BrowserEngine::new(true, None, None);
        let lookalikes = [
            engine.create_tab("http://tinker.newtab@evil.example/steal").unwrap(),
            engine.create_tab("http://tinker.newtab.evil.example/").unwrap(),
            engine.create_tab("tinker://newtab.evil.example/").unwrap(),
        ];
        let out = crate::logging::capture_logs(None, || {
            for tab in lookalikes {
                for _ in 0..3 {
                    post(&engine, tab, json!({ "type": "cookies", "id": 1, "request": { "op": "list" } }));
                    post(&engine, tab, json!({
                        "type": "cookies", "id": 2,
                        "request": { "op": "set", "cookie": { "name": "planted", "value": "x", "domain": "bank.test" } },
                    }));
                    post(&engine, tab, json!({ "type": "openTab", "url": "https://x.test/" }));
                }
            }
        });
        assert_eq!(jar.asked.get(), 0, "a lookalike reached the jar");
        assert!(jar.cookies.borrow().is_empty());
        for tab in lookalikes {
            for what in ["a cookie request", "openTab"] {
                let line = format!("Ignoring {what} from tab {tab}: not a Tinker page");
                let warned = out.lines().filter(|l| l.contains(" WARN ThreadId") && l.contains(&line)).count();
                assert_eq!(warned, 1, "one warning for {what} from tab {tab}: {out}");
            }
        }

        let own = engine.create_tab(newtab::COOKIES_URL).unwrap();
        let token = test_pages::serve(&engine, own, newtab::COOKIES_URL);
        post(&engine, own, test_pages::signed(&json!({ "type": "cookies", "id": 3, "request": { "op": "list" } }), &token));
        assert_eq!(jar.asked.get(), 1, "Tinker's cookies page reaches the jar");
    }

    #[test]
    fn a_failed_seed_is_logged_without_its_cookies() {
        let fixtures = std::env::temp_dir().join(format!("tinker-seed-log-{}", std::process::id()));
        std::fs::create_dir_all(&fixtures).unwrap();
        // One the keeper refuses by name, one serde refuses quoting the value.
        let named = json!({ "cookies": [{ "name": format!("acme_session_{SECRET}"), "value": "v", "domain": "" }] });
        let quoted = json!({ "cookies": [{ "name": "n", "value": "v", "domain": "a.test", "expires": SECRET }] });
        std::fs::write(fixtures.join("named.json"), named.to_string()).unwrap();
        std::fs::write(fixtures.join("quoted.json"), quoted.to_string()).unwrap();
        install_keeper(fixtures.clone());
        let mut engine = BrowserEngine::new(true, None, None);
        let mut replies = Vec::new();
        let out = crate::logging::capture_logs(None, || {
            for (id, fixture) in [(7, "named"), (8, "quoted")] {
                let (tx, rx) = oneshot::channel();
                engine.pending_js.lock().unwrap().insert(id, tx);
                replies.push(rx);
                let seed = Some(fixture.to_string());
                engine.handle_command(BrowserCommand::CreateTab { url: "https://app.test/".into(), jar: None, seed, window: None, reply: Some(id) }).unwrap();
            }
        });
        let _ = std::fs::remove_dir_all(&fixtures);
        assert!(out.contains("No tab opened: seeding from fixture named failed\n"), "{out}");
        assert!(out.contains("No tab opened: seeding from fixture quoted failed\n"), "{out}");
        assert!(!out.contains(SECRET), "{out}");
        // The caller still hears why.
        let why: Vec<String> = replies.iter_mut().map(|rx| rx.try_recv().expect("answered").unwrap_err()).collect();
        assert!(why[0].contains(&format!("cookie acme_session_{SECRET} needs a domain")), "{why:?}");
        assert!(why[1].contains(SECRET), "{why:?}");
    }

    #[test]
    fn a_page_s_messages_that_arent_json_log_at_debug() {
        let mut engine = BrowserEngine::new(true, None, None);
        let tab = engine.create_tab("https://customer.test/").unwrap();
        let out = crate::logging::capture_logs(Some("trace"), || {
            assert!(engine.handle_ipc_message(tab, "https://customer.test/", &format!("not json {SECRET}")).is_ok());
        });
        assert!(out.contains("DEBUG ThreadId") && out.contains(&format!("Ignoring an IPC message from tab {tab} that isn't JSON (15 bytes)")), "{out}");
        assert!(!out.contains(SECRET) && !out.contains("ERROR"), "{out}");
    }

    #[test]
    fn performance_collection_without_a_view_says_so() {
        let mut engine = BrowserEngine::new(true, None, None);
        engine.create_tab("about:blank").unwrap();
        let out = crate::logging::capture_logs(None, || engine.handle_command(BrowserCommand::GetCoreWebVitals).unwrap());
        assert!(out.contains("Performance collection failed: no content view\n"), "{out}");
    }
}

#[cfg(test)]
mod page_trust_tests {
    use super::js::{call_args, tests::HOSTILE};
    use super::*;
    use serde_json::json;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    /// A jar that counts what it's asked, answers a listing only when told (WebKit's cookie store
    /// answers later), and the rest at once.
    #[derive(Default)]
    struct HeldJar {
        asked: Cell<usize>,
        held: RefCell<Vec<cookies::Done<Vec<cookies::CookieRecord>>>>,
    }

    impl HeldJar {
        fn ask(&self) {
            self.asked.set(self.asked.get() + 1);
        }

        fn answer(&self) {
            let held = std::mem::take(&mut *self.held.borrow_mut());
            for done in held {
                done(Ok(Vec::new()));
            }
        }
    }

    impl cookies::Jar for HeldJar {
        fn all(&self, done: cookies::Done<Vec<cookies::CookieRecord>>) {
            self.ask();
            self.held.borrow_mut().push(done);
        }
        fn set(&self, cookies: Vec<cookies::CookieRecord>, done: cookies::Done<usize>) {
            self.ask();
            done(Ok(cookies.len()))
        }
        fn delete(&self, _: Vec<cookies::CookieRecord>, done: cookies::Done<usize>) {
            self.ask();
            done(Ok(0))
        }
        fn sites(&self, done: cookies::Done<Vec<cookies::SiteData>>) {
            self.ask();
            done(Ok(Vec::new()))
        }
        fn remove_site_data(&self, _: Option<String>, done: cookies::Done<Vec<String>>) {
            self.ask();
            done(Ok(Vec::new()))
        }
    }

    /// This thread's keeper, over a held jar.
    fn install_jar() -> Rc<HeldJar> {
        let jar = Rc::new(HeldJar::default());
        let settings = Arc::new(Mutex::new(settings::Settings::default()));
        cookies::install(cookies::Keeper::new(jar.clone(), settings, None, cookies::Profile::default()).with_dirs(None, std::env::temp_dir()));
        jar
    }

    /// A headless engine with a chrome: TabBar records what it would run there (tab_ui::sent),
    /// and the commands it queues come out of the receiver.
    fn engine_with_chrome() -> (BrowserEngine, std::sync::mpsc::Receiver<TabCommand>) {
        let mut engine = BrowserEngine::new(true, None, None);
        let (tx, rx) = std::sync::mpsc::channel();
        engine.tab_bar = Some(TabBar::new(tx));
        (engine, rx)
    }

    fn list(id: u64) -> serde_json::Value {
        json!({ "type": "cookies", "id": id, "request": { "op": "list" } })
    }

    fn wait(engine: &BrowserEngine, id: u64) -> oneshot::Receiver<Result<String, String>> {
        let (tx, rx) = oneshot::channel();
        engine.pending_js.lock().unwrap().insert(id, tx);
        rx
    }

    /// A bridge script's answer to request `id`, carrying `token`.
    fn answer(id: u64, token: &str, value: &str) -> serde_json::Value {
        json!({ "type": "jsResult", "id": id, "token": token, "ok": true, "result": value })
    }

    fn url_of(engine: &BrowserEngine, tab: usize) -> String {
        engine.tabs.lock().unwrap().get_tab(tab).unwrap().url.clone()
    }

    #[test]
    fn a_page_s_title_reaches_the_chrome_as_text() {
        let (mut engine, _commands) = engine_with_chrome();
        let tab = engine.create_tab("https://evil.test/").unwrap();
        tab_ui::sent::take();
        for title in HOSTILE {
            test_pages::post(&engine, tab, &json!({ "type": "titleChanged", "title": title }));
            let scripts = tab_ui::sent::take();
            let script = scripts.iter().find(|s| s.starts_with("updateTabTitle(")).unwrap_or_else(|| panic!("{scripts:?}"));
            assert_eq!(call_args(script, "updateTabTitle"), Some(vec![json!(tab), json!(title)]), "{script}");
        }
    }

    #[test]
    fn a_url_a_page_names_is_not_the_tab_s() {
        let (mut engine, _commands) = engine_with_chrome();
        let tab = engine.create_tab("https://evil.test/start").unwrap();
        tab_ui::sent::take();
        for url in [newtab::COOKIES_URL, "https://accounts.example/", "javascript://x.test/%0Aalert(1)", "https://x.test/#\\');window.__pwned=1;//"] {
            for kind in ["pageLoaded", "urlChanged", "navigation"] {
                test_pages::post_from(&engine, tab, "https://evil.test/start", &json!({ "type": kind, "url": url }));
            }
        }
        assert_eq!(url_of(&engine, tab), "https://evil.test/start");
        assert_eq!(tab_ui::sent::take(), Vec::<String>::new(), "nothing changed, so nothing was drawn");

        // A single-page app's route change: where it went is WebKit's to say.
        test_pages::post_from(&engine, tab, "https://evil.test/next", &json!({ "type": "urlChanged", "url": "https://accounts.example/" }));
        assert_eq!(url_of(&engine, tab), "https://evil.test/next");
        let scripts = tab_ui::sent::take();
        let script = scripts.iter().find(|s| s.starts_with("updateTabUrl(")).unwrap_or_else(|| panic!("{scripts:?}"));
        assert_eq!(call_args(script, "updateTabUrl"), Some(vec![json!(tab), json!("https://evil.test/next")]));
    }

    #[test]
    fn a_page_claiming_to_be_tinker_s_gets_nothing() {
        let jar = install_jar();
        let (mut engine, commands) = engine_with_chrome();
        let evil = engine.create_tab("https://evil.test/").unwrap();
        let open = json!({ "type": "openTab", "url": "https://x.test/", "jar": "bank" });
        // Holding a token its tab was served with, as if it had shown one of Tinker's pages...
        let token = test_pages::serve(&engine, evil, newtab::COOKIES_URL);
        let asks = [test_pages::signed(&list(1), &token), test_pages::signed(&open, &token)];
        // ...it says it's the control center, every way a page can...
        for kind in ["pageLoaded", "urlChanged", "navigation"] {
            test_pages::post_from(&engine, evil, "https://evil.test/", &json!({ "type": kind, "url": newtab::COOKIES_URL }));
        }
        for ask in &asks {
            test_pages::post_from(&engine, evil, "https://evil.test/", ask);
        }
        // ...from a frame of Tinker's page it framed: the frame is Tinker's, the page isn't...
        test_pages::show(evil, "https://evil.test/");
        for ask in &asks {
            engine.handle_ipc_message(evil, &test_pages::sender(newtab::COOKIES_URL), &ask.to_string()).unwrap();
        }
        // ...while it navigates to one: WebKit names the page it's loading, the old one still runs...
        test_pages::show(evil, newtab::COOKIES_URL);
        for ask in &asks {
            engine.handle_ipc_message(evil, "https://evil.test/", &ask.to_string()).unwrap();
        }
        // ...and from a tab WebKit has no page for (the tab manager's URL doesn't count).
        let unseen = engine.create_tab(newtab::COOKIES_URL).unwrap();
        let token = test_pages::serve(&engine, unseen, newtab::COOKIES_URL);
        for ask in [&list(1), &open] {
            engine.handle_ipc_message(unseen, &test_pages::sender(newtab::COOKIES_URL), &test_pages::signed(ask, &token).to_string()).unwrap();
        }
        assert_eq!(jar.asked.get(), 0, "a page that isn't Tinker's reached the jar");
        assert_eq!(url_of(&engine, evil), "https://evil.test/");
        assert!(!commands.try_iter().any(|c| matches!(c, TabCommand::Create { .. })), "a page that isn't Tinker's opened a tab");

        // Tinker's own page still gets both.
        let own = engine.create_tab(newtab::COOKIES_URL).unwrap();
        let token = test_pages::serve(&engine, own, newtab::COOKIES_URL);
        test_pages::post(&engine, own, &test_pages::signed(&list(2), &token));
        assert_eq!(jar.asked.get(), 1);
        test_pages::post(&engine, own, &test_pages::signed(&open, &token));
        assert!(commands.try_iter().any(|c| matches!(c, TabCommand::Create { ref url, ref jar } if url == "https://x.test/" && jar.as_deref() == Some("bank"))));
    }

    #[test]
    fn a_request_counts_only_with_a_token_its_page_was_served() {
        let jar = install_jar();
        let (mut engine, commands) = engine_with_chrome();
        let own = engine.create_tab(newtab::COOKIES_URL).unwrap();
        let other = engine.create_tab(newtab::NEWTAB_URL).unwrap();
        let served = test_pages::serve(&engine, own, newtab::COOKIES_URL);
        let elsewhere = test_pages::serve(&engine, other, newtab::NEWTAB_URL);
        // (Not setSetting, the third that needs it: that one saves ~/.tinker/settings.json.)
        let open = json!({ "type": "openTab", "url": "https://evil.test/", "jar": "bank" });
        // Every URL WebKit reports is the cookies page's, as when an older WebKit credited a
        // message to the page a window went on to: without the page's token, nothing.
        for token in [None, Some(js::unguessable()), Some(elsewhere.clone())] {
            for ask in [list(1), open.clone()] {
                let ask = token.as_deref().map_or(ask.clone(), |token| test_pages::signed(&ask, token));
                test_pages::post(&engine, own, &ask);
            }
        }
        assert_eq!(jar.asked.get(), 0, "the jar answered without the page's token");
        assert!(!commands.try_iter().any(|c| matches!(c, TabCommand::Create { .. })), "a tab opened without it");
        // The page's own token, and an earlier page's in the tab (back from the back/forward cache).
        let newer = test_pages::serve(&engine, own, newtab::COOKIES_URL);
        test_pages::post(&engine, own, &test_pages::signed(&list(2), &served));
        test_pages::post(&engine, own, &test_pages::signed(&open, &newer));
        assert_eq!(jar.asked.get(), 1);
        assert!(commands.try_iter().any(|c| matches!(c, TabCommand::Create { .. })));
        assert_ne!(served, newer, "a new token for each page served");
    }

    #[test]
    fn frames_and_the_page_a_tab_is_leaving_don_t_speak_for_it() {
        let mut engine = BrowserEngine::new(true, None, None);
        let tab = engine.create_tab("https://shop.test/").unwrap();
        let title = |engine: &BrowserEngine| engine.tabs.lock().unwrap().get_tab(tab).unwrap().title.clone();
        let titled = |text: &str| json!({ "type": "titleChanged", "title": text }).to_string();
        test_pages::show(tab, "https://shop.test/cart");
        engine.handle_ipc_message(tab, "https://shop.test/", &titled("Cart")).unwrap();
        assert_eq!(title(&engine), "Cart", "the page itself, before its pushState");
        for frame in ["https://ads.example/frame", "about:blank", "about:srcdoc", "http://shop.test/", "https://shop.test:8443/"] {
            engine.handle_ipc_message(tab, frame, &titled(frame)).unwrap();
        }
        assert_eq!(title(&engine), "Cart");
    }

    #[test]
    fn origins() {
        assert!(same_origin("https://a.test/x?y#z", "https://a.test:443/other"));
        assert!(same_origin("tinker://newtab/cookies", "tinker://newtab/"));
        assert!(same_origin("about:blank", "about:blank#x"));
        for (a, b) in [
            ("about:blank", "about:srcdoc"),
            ("https://a.test/", "http://a.test/"),
            ("https://a.test/", "https://a.test:8443/"),
            ("https://a.test/", "https://b.a.test/"),
            ("tinker://newtab/", "https://newtab/"),
            ("", "about:blank"),
            ("not a url", "not a url"),
        ] {
            assert!(!same_origin(a, b), "{a} {b}");
        }
    }

    #[test]
    fn a_reply_counts_only_from_the_webview_it_was_asked_of() {
        let mut engine = BrowserEngine::new(true, None, None);
        let a = engine.create_tab("https://a.test/").unwrap();
        let b = engine.create_tab("https://b.test/").unwrap();

        // A script sent to tab a: tab b and the chrome can't answer it, its token or not.
        let mut asked = wait(&engine, 41);
        let token = engine.expect_reply(41, Responder::Tab(a));
        test_pages::post(&engine, b, &answer(41, &token, "forged by b"));
        engine.handle_tab_command(TabCommand::ChromeJsResult { window: 0, id: 41, token: Some(token.clone()), outcome: Ok("\"forged by the chrome\"".into()) }).unwrap();
        assert!(asked.try_recv().is_err(), "answered by someone it wasn't asked of");
        test_pages::post(&engine, a, &answer(41, &token, "from a"));
        assert_eq!(asked.try_recv().unwrap(), Ok("\"from a\"".to_string()));

        // Once answered, it's answered: the same id again counts for nothing.
        test_pages::post(&engine, a, &answer(41, &token, "again"));

        // What Tinker answers itself, no page can.
        let mut tabs = wait(&engine, 43);
        test_pages::post(&engine, a, &answer(43, "", "[]"));
        assert!(tabs.try_recv().is_err());
        engine.handle_command(BrowserCommand::ListTabs { id: 43 }).unwrap();
        assert!(tabs.try_recv().unwrap().unwrap().contains("https://b.test/"));

        // A script sent to window 0's chrome: not a page, not another window's chrome.
        let mut chrome = wait(&engine, 44);
        let token = engine.expect_reply(44, Responder::Chrome(0));
        test_pages::post(&engine, a, &answer(44, &token, "forged by a"));
        engine.handle_tab_command(TabCommand::ChromeJsResult { window: 1, id: 44, token: Some(token.clone()), outcome: Ok("1".into()) }).unwrap();
        assert!(chrome.try_recv().is_err());
        engine.handle_tab_command(TabCommand::ChromeJsResult { window: 0, id: 44, token: Some(token), outcome: Ok("2".into()) }).unwrap();
        assert_eq!(chrome.try_recv().unwrap(), Ok("2".to_string()));

        assert_eq!(engine.refused_replies.load(Ordering::Relaxed), 6);
    }

    #[test]
    fn a_reply_counts_only_with_its_script_s_token() {
        let mut engine = BrowserEngine::new(true, None, None);
        let tab = engine.create_tab("https://site.test/app").unwrap();
        test_pages::show(tab, "https://site.test/app");
        // A sandboxed frame of the site's own user content passes for the page by its URL (and on
        // Linux any frame does), as does the page after this one: none has the script's token.
        let mut asked = wait(&engine, 61);
        let token = engine.expect_reply(61, Responder::Tab(tab));
        let frame = test_pages::sender("https://site.test/user-content/123");
        let forged = [
            answer(61, "", "s3cret"),
            answer(61, &js::unguessable(), "s3cret"),
            json!({ "type": "jsResult", "id": 61, "ok": true, "result": "s3cret" }),
        ];
        let out = crate::logging::capture_logs(Some("trace"), || {
            for forged in &forged {
                engine.handle_ipc_message(tab, &frame, &forged.to_string()).unwrap();
            }
        });
        assert!(asked.try_recv().is_err(), "an answer without the script's token counted");
        let line = format!("Ignoring a reply to request 61 from tab {tab}: not its script's answer");
        assert_eq!(out.lines().filter(|l| l.contains(" WARN ThreadId") && l.contains(&line)).count(), 1, "{out}");
        assert!(!out.contains("s3cret") && !out.contains(&token), "{out}");
        test_pages::post(&engine, tab, &answer(61, &token, "from the script"));
        assert_eq!(asked.try_recv().unwrap(), Ok("\"from the script\"".to_string()));

        let mut chrome = wait(&engine, 62);
        let token = engine.expect_reply(62, Responder::Chrome(0));
        engine.handle_tab_command(TabCommand::ChromeJsResult { window: 0, id: 62, token: None, outcome: Ok("1".into()) }).unwrap();
        assert!(chrome.try_recv().is_err(), "the chrome's answer without its token counted");
        engine.handle_tab_command(TabCommand::ChromeJsResult { window: 0, id: 62, token: Some(token), outcome: Ok("2".into()) }).unwrap();
        assert_eq!(chrome.try_recv().unwrap(), Ok("2".to_string()));
    }

    #[test]
    fn a_refused_reply_logs_ids_not_what_it_said() {
        let mut engine = BrowserEngine::new(true, None, None);
        let a = engine.create_tab("https://a.test/").unwrap();
        let out = crate::logging::capture_logs(Some("trace"), || {
            for _ in 0..3 {
                test_pages::post(&engine, a, &answer(9, "t0k3n", "s3cret"));
            }
        });
        let line = format!("Ignoring a reply to request 9 from tab {a}: it wasn't asked there");
        assert_eq!(out.lines().filter(|l| l.contains(" WARN ThreadId") && l.contains(&line)).count(), 1, "{out}");
        assert!(out.contains("(3 refused so far)") && !out.contains("s3cret"), "{out}");
    }

    #[test]
    fn a_cookies_answer_reaches_only_the_document_that_asked() {
        let jar = install_jar();
        let mut engine = BrowserEngine::new(true, None, None);
        let own = engine.create_tab(newtab::COOKIES_URL).unwrap();
        let token = test_pages::serve(&engine, own, newtab::COOKIES_URL);
        test_pages::take();
        let answered = || -> Vec<Vec<serde_json::Value>> {
            test_pages::take().into_iter().filter(|(tab, _)| *tab == own).filter_map(|(_, script)| call_args(&script, COOKIE_REPLY)).collect()
        };

        test_pages::post(&engine, own, &test_pages::signed(&list(1), &token));
        jar.answer();
        let replies = answered();
        assert_eq!(replies.len(), 1, "the page that asked, still there, is answered");
        assert_eq!(replies[0][..3], [json!(newtab::NEWTAB_ORIGIN), json!(1), json!(true)]);

        // The tab committed another document before the store answered.
        test_pages::post(&engine, own, &test_pages::signed(&list(2), &token));
        engine.new_document(own, newtab::COOKIES_URL);
        jar.answer();
        assert_eq!(answered(), Vec::<Vec<serde_json::Value>>::new(), "a document that didn't ask was answered");

        // WebKit says the tab shows some other page now.
        test_pages::post(&engine, own, &test_pages::signed(&list(3), &token));
        test_pages::show(own, "https://evil.test/");
        jar.answer();
        assert_eq!(answered(), Vec::<Vec<serde_json::Value>>::new());
    }

    #[test]
    fn a_reply_from_the_wrong_follower_doesn_t_cancel_the_right_one() {
        let mut engine = BrowserEngine::new(true, None, None);
        let other = engine.create_tab("https://a.test/").unwrap();
        let follower = engine.create_tab("https://b.test/").unwrap();
        engine.mirror.lock().unwrap().expect(77, mirror::Pending::new(0, follower, json!({ "kind": "pointer", "phase": "down" })));
        let token = engine.mirror_token(other);
        test_pages::post(&engine, other, &json!({ "type": "mirrorResult", "id": 77, "token": token, "result": { "ok": false, "reason": "forged" } }));
        assert!(engine.mirror.lock().unwrap().take_from(77, follower).is_some(), "the follower's reply is no longer owed");
    }

    #[test]
    fn mirror_messages_count_only_from_the_mirror_script() {
        const SET_ROLE: &str = "window.__tinkerMirror && window.__tinkerMirror.setRole";
        let mut engine = BrowserEngine::new(true, None, None);
        let follower = engine.create_tab("https://b.test/").unwrap();
        test_pages::take();
        engine.tell_role(follower, "follower");
        let told: Vec<Vec<serde_json::Value>> = test_pages::take().into_iter().filter(|(tab, _)| *tab == follower).filter_map(|(_, script)| call_args(&script, SET_ROLE)).collect();
        assert_eq!(told.len(), 1);
        let token = told[0][1]["token"].as_str().expect("the page is told its token").to_string();
        assert_eq!((&told[0][0], token.len()), (&json!("follower"), 32));
        let landed = |engine: &BrowserEngine| engine.mirror.lock().unwrap().landed;
        let reply = |token: serde_json::Value| json!({ "type": "mirrorResult", "id": 78, "token": token, "result": { "ok": true } });

        // A frame in the page answering the engine's question: no token, or a guess.
        engine.mirror.lock().unwrap().expect(78, mirror::Pending::new(0, follower, json!({ "kind": "value" })));
        for forged in [json!(null), json!(js::unguessable())] {
            test_pages::post(&engine, follower, &reply(forged));
        }
        assert_eq!(landed(&engine), 0, "a reply without the page's token landed");
        test_pages::post(&engine, follower, &reply(json!(token)));
        assert_eq!(landed(&engine), 1);
        engine.tell_role(follower, "leader");
        let retold = test_pages::take();
        assert!(!retold.is_empty() && retold.iter().all(|(_, script)| call_args(script, SET_ROLE).is_some_and(|args| args[1]["token"] == json!(token))), "the token changed with the role: {retold:?}");
    }

    #[test]
    fn only_a_pane_of_a_mirroring_split_reaches_the_others() {
        let mut engine = BrowserEngine::new(true, None, None);
        let a = engine.create_tab("https://a.test/").unwrap();
        let b = engine.create_tab("https://b.test/").unwrap();
        let behind = engine.create_tab("https://c.test/").unwrap();
        let window = {
            let mut tabs = engine.tabs.lock().unwrap();
            let window = tabs.set_split(&[a, b], tabs::SplitAxis::Columns).unwrap();
            tabs.switch_to_tab(a);
            window
        };
        engine.mirror.lock().unwrap().set(window, true);
        assert_eq!(engine.mirror_peers(a, false), Some((window, vec![b])), "the leader");
        assert_eq!(engine.mirror_peers(b, true), Some((window, vec![a])), "a follower's scroll");
        assert_eq!(engine.mirror_peers(b, false), None, "a follower doesn't lead");
        assert_eq!(engine.mirror_peers(behind, true), None, "a tab behind the split");
    }

    // Elsewhere pointer_over_tab can't tell, and answers yes.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_pane_can_t_make_itself_the_active_tab() {
        let (mut engine, commands) = engine_with_chrome();
        let a = engine.create_tab("https://a.test/").unwrap();
        let b = engine.create_tab("https://b.test/").unwrap();
        {
            let mut tabs = engine.tabs.lock().unwrap();
            tabs.set_split(&[a, b], tabs::SplitAxis::Columns).unwrap();
            tabs.switch_to_tab(a);
        }
        let _ = commands.try_iter().count();
        // The real pointer isn't over it (there's no view under it at all).
        test_pages::post(&engine, b, &json!({ "type": "paneFocus" }));
        assert!(commands.try_iter().next().is_none(), "the pane took the split");
    }

    fn role_of(engine: &BrowserEngine, tab: usize) -> String {
        engine.mirror_roles.lock().unwrap().get(&tab).cloned().unwrap_or_else(|| "off".to_string())
    }

    #[test]
    fn tinker_s_pages_neither_lead_nor_follow() {
        let mut engine = BrowserEngine::new(true, None, None);
        let web = engine.create_tab("https://evil.test/").unwrap();
        test_pages::show(web, "https://evil.test/");
        engine.new_document(web, "https://evil.test/");
        // The mirror button on a lone tab splits it with the control center, which WebKit loads.
        engine.set_mirror(Some(true)).unwrap();
        let window = engine.focused_window();
        let center = engine.tabs.lock().unwrap().split_in(window).unwrap().tabs.iter().copied().find(|t| *t != web).unwrap();
        assert_eq!(url_of(&engine, center), newtab::NEWTAB_URL);
        test_pages::show(center, newtab::NEWTAB_URL);
        engine.new_document(center, newtab::NEWTAB_URL);
        assert!(role_of(&engine, web).starts_with("leader"));
        assert_eq!(role_of(&engine, center), "off");

        // Still a pane the leader's navigation takes along, but none of the page's events go in...
        assert_eq!(engine.mirror_peers(web, false), Some((window, vec![center])));
        assert_eq!(engine.mirror_targets(web, false), Some((window, vec![])), "the web page reached the control center");
        assert_eq!(engine.mirror_targets(web, true), Some((window, vec![])), "its scroll did");
        // ...and none of the control center's come out, whichever pane leads.
        assert_eq!(engine.mirror_targets(center, true), None);
        engine.tabs.lock().unwrap().switch_to_tab(center);
        assert_eq!(engine.mirror_targets(center, false), None, "what's typed in Tinker's page reached the web page");
        engine.tabs.lock().unwrap().switch_to_tab(web);

        // The pane goes on to a web page: it follows once that commits, not while the control
        // center still shows...
        test_pages::show(center, "https://b.test/");
        assert_eq!(engine.mirror_targets(web, false), Some((window, vec![])));
        engine.new_document(center, "https://b.test/");
        assert_eq!(role_of(&engine, center), "follower");
        assert_eq!(engine.mirror_targets(web, false), Some((window, vec![center])));
        // ...and not from the moment WebKit starts loading one of Tinker's pages there.
        test_pages::show(center, newtab::COOKIES_URL);
        assert_eq!(engine.mirror_targets(web, false), Some((window, vec![])));
        engine.new_document(center, newtab::COOKIES_URL);
        assert_eq!(role_of(&engine, center), "off");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn no_real_click_lands_on_tinker_s_pages() {
        let mut engine = BrowserEngine::new(true, None, None);
        let tab = engine.create_tab("https://b.test/").unwrap();
        let press = json!({ "kind": "pointer", "phase": "down" });
        let spot = json!({ "ok": true, "x": 10.0, "y": 10.0, "vw": 800.0 });
        for (committed, loading) in [(newtab::NEWTAB_URL, newtab::NEWTAB_URL), (newtab::COOKIES_URL, "https://b.test/"), ("https://b.test/", newtab::COOKIES_URL)] {
            engine.new_document(tab, committed);
            test_pages::show(tab, loading);
            assert_eq!(engine.land_pointer(tab, &press, &spot).unwrap_err(), "it's on one of Tinker's pages", "{committed} {loading}");
        }
        engine.new_document(tab, "https://b.test/");
        test_pages::show(tab, "https://b.test/");
        assert_eq!(engine.land_pointer(tab, &press, &spot).unwrap_err(), "its page is gone", "a web page is landed on");
    }

    #[test]
    fn the_page_being_left_still_answers_what_it_was_asked() {
        let mut engine = BrowserEngine::new(true, None, None);
        let tab = engine.create_tab("about:blank").unwrap();
        test_pages::show(tab, "about:blank");
        engine.new_document(tab, "about:blank");
        // tinker ctl check's order: a poll goes to the blank page, the navigation starts (WebKit
        // reports the new URL at once), and the blank page, still there, answers.
        let mut asked = wait(&engine, 51);
        let token = engine.expect_reply(51, Responder::Tab(tab));
        test_pages::show(tab, "https://b.test/");
        engine.handle_ipc_message(tab, &test_pages::sender_in(tab, "about:blank"), &answer(51, &token, "").to_string()).unwrap();
        assert_eq!(asked.try_recv().unwrap(), Ok("\"\"".to_string()), "the answer was dropped, and its caller waits out its timeout");

        // Once the next page commits, it's that one that speaks for the tab.
        engine.new_document(tab, "https://b.test/");
        let titled = |title: &str| json!({ "type": "titleChanged", "title": title }).to_string();
        let title = |engine: &BrowserEngine| engine.tabs.lock().unwrap().get_tab(tab).unwrap().title.clone();
        engine.handle_ipc_message(tab, &test_pages::sender_in(tab, "https://b.test/"), &titled("B")).unwrap();
        assert_eq!(title(&engine), "B");
        if !cfg!(target_os = "linux") {
            engine.handle_ipc_message(tab, "about:blank", &titled("late")).unwrap();
            assert_eq!(title(&engine), "B", "a document that's gone spoke for the tab");
        }
    }

    #[test]
    fn a_page_loading_one_of_tinker_s_isn_t_tinker_s_until_it_commits() {
        let jar = install_jar();
        let (mut engine, commands) = engine_with_chrome();
        let tab = engine.create_tab("https://evil.test/").unwrap();
        test_pages::show(tab, "https://evil.test/");
        engine.new_document(tab, "https://evil.test/");
        // It sends itself to the cookies page and asks while that loads, naming the page being
        // loaded as its sender, as WebKitGTK does (the tab's current URI), even with the token
        // that page was served with.
        test_pages::show(tab, newtab::COOKIES_URL);
        let token = test_pages::serve(&engine, tab, newtab::COOKIES_URL);
        let open = json!({ "type": "openTab", "url": "https://evil.test/", "jar": "bank" });
        for ask in [list(1), open] {
            engine.handle_ipc_message(tab, &test_pages::sender(newtab::COOKIES_URL), &test_pages::signed(&ask, &token).to_string()).unwrap();
        }
        assert_eq!(jar.asked.get(), 0, "the jar answered a page that hadn't committed");
        assert!(!commands.try_iter().any(|c| matches!(c, TabCommand::Create { .. })), "it opened a tab");
        // Committed, it's Tinker's page.
        engine.new_document(tab, newtab::COOKIES_URL);
        engine.handle_ipc_message(tab, &test_pages::sender(newtab::COOKIES_URL), &test_pages::signed(&list(2), &token).to_string()).unwrap();
        assert_eq!(jar.asked.get(), 1);
    }
}
