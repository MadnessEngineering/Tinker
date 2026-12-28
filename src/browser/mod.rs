//! Browser engine implementation

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
use tao::{
    event::{Event, WindowEvent, ElementState},
    event_loop::{ControlFlow, EventLoop, EventLoopBuilder},
    window::{WindowBuilder, Window},
    dpi::LogicalSize,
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
    /// From the API/MCP servers.
    Command(BrowserCommand),
    /// From the tab bar webview's IPC handler.
    Tab(TabCommand),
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
    pub window: Option<Arc<Window>>,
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
    /// Throwaway cookie jars (temp-N) alive this run.
    pub(crate) throwaway: Arc<Mutex<jars::Throwaway>>,
    /// macOS traffic-light layout measured before any title bar change, used
    /// to put the standard title bar back.
    pub titlebar_standard: Arc<Mutex<Option<titlebar::ButtonLayout>>>,
    /// REST API port, when the API server is running (shown on the new-tab page).
    pub api_port: Option<u16>,
    /// MQTT broker, when one was given (shown on the new-tab page).
    pub broker_url: Option<String>,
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
            window: None,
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
            key_modifiers: tao::keyboard::ModifiersState::empty(),
            session_path: None,
            chrome_theme: Arc::new(Mutex::new(None)),
            settings: Arc::new(Mutex::new(settings::Settings::default())),
            shortcuts: Arc::new(Mutex::new(keymap::Shortcuts::default())),
            closed_tabs: Arc::new(Mutex::new(Vec::new())),
            zoom_levels: Arc::new(Mutex::new(HashMap::new())),
            throwaway: Arc::new(Mutex::new(jars::Throwaway::default())),
            titlebar_standard: Arc::new(Mutex::new(None)),
            api_port: None,
            broker_url: None,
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
            // In headless mode or when events are disabled, just log
            debug!("Event published (no event system): {:?}", event);
            Ok(())
        }
    }

    pub fn navigate(&self, url: &str) -> Result<(), String> {
        info!("Navigating to: {}", url);

        // Push URL into active tab's history and update URL
        if let Ok(mut tabs) = self.tabs.lock() {
            let active_id = tabs.get_active_tab().map(|t| t.id);
            if let Some(id) = active_id {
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
                    error!("Failed to load {}: {}", url, e);
                }
            }
        }

        // Update the chrome: tab label + address bar.
        if let Some(ref tab_bar) = self.tab_bar {
            if let Ok(tabs) = self.tabs.lock() {
                if let Some(id) = tabs.get_active_tab().map(|t| t.id) {
                    tab_bar.update_tab_url(id, url);
                }
            }
            tab_bar.update_address_bar(url);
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
            info!("Started recording '{}' from URL: {}", name, start_url);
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

    pub fn save_recording(&self, path: &str) -> Result<(), Box<dyn std::error::Error>> {
        if let Ok(recorder) = self.recorder.lock() {
            recorder.save(path)?;
            info!("Saved recording to: {}", path);
        }
        // Publish AFTER releasing recorder lock
        self.publish_event(BrowserEvent::RecordingSaved { path: path.to_string() }).ok();
        Ok(())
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

            // Clone necessary handles for the replay thread
            let player = self.player.clone();
            let cmd_tx = if let Some(ref events) = self.events {
                if let Ok(events) = events.lock() {
                    events.get_command_sender()
                } else {
                    None
                }
            } else {
                None
            };

            // In GUI mode: spawn a thread that forwards events via the command channel.
            // In headless mode (no cmd_tx): run_headless() polls the player directly.
            if let Some(cmd_tx) = cmd_tx {
                std::thread::spawn(move || {
                    loop {
                        let (should_break, next_event) = match player.lock() {
                            Ok(mut p) => {
                                let state = p.get_state();
                                if state == PlaybackState::Completed || state == PlaybackState::Stopped {
                                    (true, None)
                                } else {
                                    (false, p.next_event())
                                }
                            }
                            Err(_) => (true, None),
                        };

                        if should_break {
                            break;
                        }

                        if let Some(event) = next_event {
                            if let Err(e) = cmd_tx.send(BrowserCommand::PlayEvent { event }) {
                                error!("Failed to send replay event: {}", e);
                                break;
                            }
                        } else {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                    }
                    info!("Replay completed");
                });
            }

            Ok(())
        } else {
            Err("Failed to lock player".to_string())
        }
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
                debug!("Replay: skipping informational event {:?}", event);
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

        debug!("Building window with WindowBuilder");
        let builder = WindowBuilder::new()
            .with_title("Tinker")
            .with_inner_size(LogicalSize::new(800, 600))
            .with_visible(true)
            .with_resizable(true)
            .with_decorations(true)
            .with_transparent(false)
            .with_maximized(false)
            // A wall monitor: the page alone, edge to edge.
            .with_fullscreen(is_kiosk().then(|| tao::window::Fullscreen::Borderless(None)));
        #[cfg(not(target_os = "macos"))]
        let builder = builder.with_window_icon(app_icon::window_icon());
        let window = builder
            .build(&event_loop)
            .map_err(|e| {
                error!("Failed to create window: {}", e);
                WebViewError::WindowError(e.to_string())
            })?;
        // Shared from the start: the tab bar's drag handler and the engine
        // clones held by IPC handlers all need the window.
        let window = Arc::new(window);
        self.window = Some(window.clone());

        debug!("Window properties - size: {:?}, position: {:?}, visible: {}",
            window.inner_size(),
            window.outer_position().unwrap_or_default(),
            window.is_visible()
        );

        // Create command channel for tab bar
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<TabCommand>();
        debug!("Created command channel for tab bar");
        // The menu's own items (Cmd+T, Cmd+W, Settings…) feed the same queue.
        #[cfg(target_os = "macos")]
        menu::set_macos_menu_commands(cmd_tx.clone());

        // Create tab bar BEFORE the content view: the content view's IPC handler
        // captures a clone of this engine, and that clone must already hold the
        // tab bar or titleChanged messages can't update the tab labels.
        if !self.headless {
            debug!("Creating tab bar");
            match TabBar::new(&window, cmd_tx) {
                Ok(tab_bar) => {
                    // Wear the last madnessinteractive.cc scheme until the site reports one.
                    if let Some(saved) = theme::load(&theme::default_theme_path()) {
                        debug!("Chrome theme from last run: {:?}", saved.scheme);
                        tab_bar.apply_theme(&saved);
                        if let Ok(mut current) = self.chrome_theme.lock() {
                            *current = Some(saved);
                        }
                    }
                    self.tab_bar = Some(tab_bar);
                    debug!("Tab bar created successfully");
                }
                Err(e) => {
                    error!("Failed to create tab bar: {}", e);
                    return Err(WebViewError::TabBarError(e.to_string()));
                }
            }
        }

        // Settings, then the title bar style they ask for. The window always
        // starts standard so the traffic lights' default layout can be measured
        // (and restored if the setting is switched off later).
        let loaded = settings::load(&settings::default_settings_path());
        let unified = loaded.unified_titlebar;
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
        #[cfg(target_os = "macos")]
        {
            if let Ok(mut standard) = self.titlebar_standard.lock() {
                *standard = titlebar::measure(&window).map(|(layout, _)| layout);
                debug!("Standard traffic-light layout: {:?}", *standard);
            }
            if unified && !is_kiosk() {
                self.set_unified_titlebar(true);
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = unified;

        // Tabs restored from a saved session were created before the chrome
        // existed, so the tab bar has never heard of them: register them in
        // order and show the active one (only its page loads; the others load
        // when first opened). Otherwise open the initial tab.
        let restored: Vec<(usize, String, String, Option<String>)> = self.tabs.lock()
            .map(|tabs| tabs.get_all_tabs().iter()
                .map(|t| (t.id, t.url.clone(), t.title.clone(), t.jar.clone()))
                .collect())
            .unwrap_or_default();
        if !restored.is_empty() {
            debug!("Showing {} restored tab(s)", restored.len());
            if let Some(ref tab_bar) = self.tab_bar {
                for (id, url, title, jar) in &restored {
                    let label = if title.is_empty() { url } else { title };
                    tab_bar.add_tab(*id as u32, label, url, jar.as_deref());
                }
            }
            self.update_tab_visibility()?;
        } else if let Some(url) = self.initial_url.clone() {
            debug!("Creating initial tab with URL: {}", url);
            self.create_tab(&url)?;
        } else {
            debug!("Creating default blank tab");
            self.create_tab("about:blank")?;
        }

        let browser = Arc::new(Mutex::new(self.clone()));
        debug!("Created browser Arc<Mutex>");

        // Force window to front and request focus
        window.set_visible(true);
        window.set_focus();
        debug!("Window set to visible and focused");

        window.request_redraw();
        debug!("Initial redraw requested");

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

        event_loop.run(move |event, _window_target, control_flow| {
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
                Event::WindowEvent { event, .. } => {
                    // trace: cursor moves alone flood debug logs.
                    trace!("Window event received: {:?}", event);
                    if let Ok(mut browser) = browser.lock() {
                        if let Err(e) = browser.handle_window_event(&event, &window) {
                            error!("Error handling window event: {}", e);
                        }

                        if let WindowEvent::CloseRequested = event {
                            debug!("Window close requested, exiting");
                            *control_flow = ControlFlow::Exit;
                        }
                    } else {
                        error!("Failed to lock browser in event loop");
                    }
                }
                Event::MainEventsCleared => {}
                Event::RedrawRequested(_) => {
                    if let Ok(browser) = browser.lock() {
                        if let Some(window) = &browser.window {
                            if !window.is_visible() {
                                window.set_visible(true);
                                window.set_focus();
                            }
                        }
                    }
                }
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

        // Navigate to initial URL (this logs "Navigating to: ...")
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
        let jar = jar.map(|name| self.open_jar(name)).transpose().map_err(WebViewError::TabError)?;
        let id = {
            let mut tabs = self.tabs.lock()
                .map_err(|_| WebViewError::LockError("Failed to lock tab manager".to_string()))?;
            tabs.create_tab_in(url.to_string(), jar)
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
    fn create_tab_command(&mut self, url: String, jar: Option<String>, seed: Option<String>, reply: Option<u64>) {
        let answer = {
            let engine = self.clone();
            move |result: Result<(usize, Option<String>), String>, url: &str| {
                if let Err(ref e) = result {
                    warn!("No tab for {}: {}", url, e);
                }
                if let Some(reply) = reply {
                    engine.resolve_js(reply, result.map(|(id, jar)| serde_json::json!({ "id": id, "url": url, "jar": jar }).to_string()));
                }
            }
        };
        // The jar first: "temp" becomes the throwaway jar the seed goes into.
        let jar = match jar.map(|name| self.open_jar(&name)).transpose() {
            Ok(jar) => jar,
            Err(e) => return answer(Err(e), &url),
        };
        let Some(fixture) = seed else {
            let made = self.create_tab_in(&url, jar.as_deref()).map_err(|e| e.to_string());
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
                    answer(Err(format!("seeding from fixture {}: {}", fixture, e)), &url)
                }
                Ok(_) => {
                    let made = engine.create_tab_in(&url, jar.as_deref()).map_err(|e| e.to_string());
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
            let jar = self.tabs.lock().ok().and_then(|tabs| tabs.get_tab(id).and_then(|t| t.jar.clone()));
            tab_bar.add_tab(id as u32, url, url, jar.as_deref());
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

        let window = self.window.clone()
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

        if was_active {
            self.update_tab_visibility()?;
            if let Some(next) = self.tabs.lock().ok().and_then(|tabs| tabs.get_active_tab().map(|t| t.id)) {
                self.publish_event(BrowserEvent::TabActivated { id: next }).ok();
            }
        }
        Ok(())
    }

    /// Save current tabs to a session file.
    pub fn save_session(&self, path: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
        use session::{Session, SavedTab, save_session};
        let tabs_snapshot = self.tabs.lock()
            .map_err(|_| "Failed to lock tabs")?;
        let active_id = tabs_snapshot.get_active_tab().map(|t| t.id);
        // Throwaway jars don't outlive the run, so neither do their tabs.
        let all_tabs: Vec<_> = tabs_snapshot.get_all_tabs().into_iter()
            .filter(|t| !t.jar.as_deref().is_some_and(jars::is_throwaway))
            .collect();
        let saved_tabs: Vec<SavedTab> = all_tabs.iter().map(|t| SavedTab {
            url: t.url.clone(),
            title: t.title.clone(),
            jar: t.jar.clone(),
        }).collect();
        // Determine active index by position in the collected vec
        let active_index = all_tabs.iter()
            .position(|t| Some(t.id) == active_id)
            .unwrap_or(0);
        let session = Session { tabs: saved_tabs, active_index };
        save_session(&session, path)
    }

    /// Restore tabs from a session file, replacing any existing tabs.
    pub fn restore_session(&mut self, path: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
        use session::load_session;
        let session = match load_session(path) {
            Some(s) if !s.tabs.is_empty() => s,
            _ => return Ok(()),
        };
        // Create a tab for each saved entry
        let mut last_id = None;
        for (i, saved) in session.tabs.iter().enumerate() {
            let id = match self.create_tab_in(&saved.url, saved.jar.as_deref()) {
                Ok(id) => id,
                // Saved on a Mac that had per-store support, say: the page
                // still opens, in the window's jar.
                Err(WebViewError::TabError(e)) => {
                    warn!("Restoring {} without jar {:?}: {}", saved.url, saved.jar, e);
                    self.create_tab(&saved.url)?
                }
                Err(e) => return Err(e.into()),
            };
            if !saved.title.is_empty() {
                if let Ok(mut tabs) = self.tabs.lock() {
                    tabs.update_tab_title(id, saved.title.clone());
                }
            }
            if i == session.active_index {
                last_id = Some(id);
            }
        }
        // Switch to the previously active tab
        if let Some(id) = last_id {
            self.switch_to_tab(id).ok();
        }
        info!("Session restored: {} tab(s)", session.tabs.len());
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
    /// to `done`. Capture is asynchronous: on Windows it goes through the
    /// DevTools `Page.captureScreenshot` call on the underlying WebView2, whose
    /// completion arrives later on the UI thread. The PNG it returns is decoded
    /// and run through `VisualTester::capture_from_data`, so `options` cropping,
    /// scaling and output format all apply.
    pub fn capture_screenshot(
        &self,
        options: Option<ScreenshotOptions>,
        done: impl FnOnce(Result<ScreenshotResult, String>) + 'static,
    ) {
        let options = options.unwrap_or_default();
        info!("Taking screenshot with options: {:?}", options);

        let Some(content_view) = self.active_view() else {
            return done(Err("No content view available".to_string()));
        };
        let include_chrome = options.include_chrome;
        let visual_tester = self.visual_tester.clone();
        let finish = move |png: Result<Vec<u8>, String>| {
            let result = png.and_then(|png| {
                let img = image::load_from_memory(&png)
                    .map_err(|e| format!("Failed to decode screenshot: {}", e))?
                    .to_rgba8();
                let (width, height) = img.dimensions();
                let tester = visual_tester.lock()
                    .map_err(|_| "Failed to lock visual tester".to_string())?;
                tester.capture_from_data(img.as_raw(), width, height, options)
                    .map_err(|e| format!("Failed to capture screenshot: {}", e))
            });
            done(result);
        };

        // With the chrome: snapshot the toolbar's own webview, then the page,
        // and stack them as the window shows them. Neither needs the screen
        // (WebKit renders offscreen), so this works with the Mac locked too.
        let chrome = (include_chrome && !is_kiosk())
            .then(|| self.tab_bar.as_ref().map(TabBar::webview))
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

    /// Create a baseline screenshot for visual regression testing
    pub fn create_baseline(
        &self,
        test_name: &str,
        options: Option<ScreenshotOptions>,
        done: impl FnOnce(Result<String, String>) + 'static,
    ) {
        let visual_tester = self.visual_tester.clone();
        let test_name = test_name.to_string();
        self.capture_screenshot(options, move |shot| {
            done(shot.and_then(|screenshot| {
                let tester = visual_tester.lock()
                    .map_err(|_| "Failed to lock visual tester".to_string())?;
                tester.create_baseline(&screenshot, &test_name)
                    .map_err(|e| format!("Failed to create baseline: {}", e))
            }));
        });
    }

    /// Run a visual regression test against a baseline
    pub fn run_visual_test(
        &self,
        test_name: &str,
        tolerance: f64,
        options: Option<ScreenshotOptions>,
        done: impl FnOnce(Result<visual::VisualComparisonResult, String>) + 'static,
    ) {
        let visual_tester = self.visual_tester.clone();
        let test_name = test_name.to_string();
        self.capture_screenshot(options, move |shot| {
            done(shot.and_then(|current_screenshot| {
                let tester = visual_tester.lock()
                    .map_err(|_| "Failed to lock visual tester".to_string())?;
                let baseline = tester.load_baseline(&test_name)
                    .map_err(|e| format!("Failed to load baseline '{}': {}", test_name, e))?;
                tester.compare_screenshots(&baseline, &current_screenshot, tolerance)
                    .map_err(|e| format!("Failed to compare with baseline: {}", e))
            }));
        });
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
        let wrapped = js_bridge_script(id, script);
        if let Some(view) = self.active_view() {
            if let Ok(view) = view.lock() {
                if let Err(e) = view.evaluate_script(&wrapped) {
                    let msg = format!("evaluate_script failed: {}", e);
                    error!("{}", msg);
                    self.resolve_js(id, Err(msg));
                }
            } else {
                self.resolve_js(id, Err("Failed to lock content view".to_string()));
            }
        } else {
            self.resolve_js(id, Err("No content view available".to_string()));
        }
    }

    /// Resolve a pending JavaScript request by id, delivering its result to the
    /// awaiting caller (if still present). No-op if the id is unknown (e.g. the
    /// caller timed out, or the request was fire-and-forget).
    pub fn resolve_js(&self, id: u64, result: Result<String, String>) {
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
        info!("Highlighting element: {:?}", selector);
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
        let script = self.performance_monitor.lock()
            .map(|monitor| monitor.generate_collection_script())
            .unwrap_or_default();
        let engine = self.clone();
        self.dispatch_js_then(&script, move |result| {
            match result.and_then(|raw| serde_json::from_str(&raw).map_err(|e| e.to_string())) {
                Ok(metrics) => { engine.publish_event(make(metrics)).ok(); }
                Err(e) => warn!("Performance collection failed: {}", e),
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

    /// Add a custom performance measure
    pub fn add_performance_measure(&self, name: String, start_mark: String, end_mark: String) -> Result<(), String> {
        if let Ok(mut monitor) = self.performance_monitor.lock() {
            monitor.add_measure(name, start_mark, end_mark)
                .map_err(|e| e.to_string())
        } else {
            Err("Failed to lock performance monitor".to_string())
        }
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
                let id = self.tabs.lock().ok().and_then(|tabs| tabs.get_all_tabs().get(index).map(|t| t.id));
                if let Some(id) = id {
                    self.switch_to_tab(id)?;
                }
            }
            TabCommand::UpdateUrl { id, url } => {
                if let Some(ref tab_bar) = self.tab_bar {
                    tab_bar.update_tab_url(id, &url);
                }
            }
            TabCommand::UpdateTitle { id, title } => {
                if let Some(ref tab_bar) = self.tab_bar {
                    tab_bar.update_tab_title(id, &title);
                }
            }
            TabCommand::Navigate { url } => {
                self.navigate(&url).map_err(WebViewError::GenericError)?;
            }
            TabCommand::Back => {
                self.go_back().map_err(WebViewError::GenericError)?;
            }
            TabCommand::Forward => {
                self.go_forward().map_err(WebViewError::GenericError)?;
            }
            TabCommand::Reload => {
                self.reload().map_err(WebViewError::GenericError)?;
            }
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
            TabCommand::JsResult { id, ok, result, error } => {
                let outcome = if ok { Ok(result.to_string()) } else { Err(error.unwrap_or_else(|| "unknown JavaScript error".to_string())) };
                self.resolve_js(id, outcome);
            }
            TabCommand::FocusAddress => {
                if let Some(ref tab_bar) = self.tab_bar {
                    tab_bar.focus_address_bar();
                }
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
            BrowserCommand::CreateTab { url, jar, seed, reply } => {
                // A user-requested tab becomes the active one, like Ctrl+T; no
                // URL opens the control center, like the + button.
                let url = if url.is_empty() { newtab::NEWTAB_URL.to_string() } else { url };
                self.create_tab_command(url, jar, seed, reply);
            }
            BrowserCommand::GoBack => {
                self.go_back().map_err(WebViewError::GenericError)?;
            }
            BrowserCommand::GoForward => {
                self.go_forward().map_err(WebViewError::GenericError)?;
            }
            BrowserCommand::Reload => {
                self.reload().map_err(WebViewError::GenericError)?;
            }
            BrowserCommand::ListTabs { id } => {
                self.resolve_js(id, Ok(self.tabs_json().to_string()));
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
                // Same path as the address bar: history, address bar, events.
                self.navigate(&url).map_err(WebViewError::GenericError)?;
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
            BrowserCommand::CreateBaseline { test_name, options } => {
                let screenshot_options = if let Some(opts) = options {
                    serde_json::from_value(opts).unwrap_or_default()
                } else {
                    ScreenshotOptions::default()
                };

                self.create_baseline(&test_name, Some(screenshot_options), |result| match result {
                    Ok(path) => info!("Baseline created: {}", path),
                    Err(e) => error!("Baseline failed: {}", e),
                });
            }
            BrowserCommand::RunVisualTest { test_name, tolerance, options } => {
                let screenshot_options = if let Some(opts) = options {
                    serde_json::from_value(opts).unwrap_or_default()
                } else {
                    ScreenshotOptions::default()
                };

                let name = test_name.clone();
                self.run_visual_test(&test_name, tolerance, Some(screenshot_options), move |result| match result {
                    Ok(result) => info!("Visual test '{}' completed: {:.2}% difference",
                                        name, result.difference_percentage * 100.0),
                    Err(e) => error!("Visual test '{}' failed: {}", name, e),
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
                        if let Err(e) = tab_bar.evaluate(&js_bridge_script(id, &script)) {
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
                    info!("Network stats: {:?}", stats);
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
            BrowserCommand::AddPerformanceMeasure { name, start_mark, end_mark } => {
                if let Ok(_) = self.add_performance_measure(name.clone(), start_mark, end_mark) {
                    // Get the duration from the monitor
                    if let Ok(monitor) = self.performance_monitor.lock() {
                        if let Some(measure) = monitor.get_measures().last() {
                            self.publish_event(BrowserEvent::PerformanceMeasureAdded {
                                name,
                                duration: measure.duration
                            }).ok();
                        }
                    }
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
            BrowserCommand::SaveRecording { path } => {
                if let Ok(_) = self.save_recording(&path) {
                    info!("Recording saved to: {}", path);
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
                    info!("Stepped forward, playing event: {:?}", event);
                    // Play the event
                    if let Ok(mut recorder) = self.recorder.lock() {
                        recorder.record_event(event);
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

    /// A message from the page in tab `tab_id` (window.ipc.postMessage).
    fn handle_ipc_message(&self, tab_id: usize, msg: &str) -> Result<(), String> {
        let data: serde_json::Value = serde_json::from_str(msg)
            .map_err(|e| format!("Failed to parse IPC message: {}", e))?;

        match data["type"].as_str() {
            Some("pageLoaded") => {
                if let Some(url) = data["url"].as_str() {
                    self.sync_tab_url(tab_id, url);
                    self.publish_event(BrowserEvent::PageLoaded {
                        url: url.to_string(),
                    })?;
                }
            }
            Some("titleChanged") => {
                if let Some(title) = data["title"].as_str() {
                    self.set_tab_title(tab_id, title);
                }
            }
            // A single-page app changed the URL without a load (pushState,
            // back/forward within the app).
            Some("urlChanged") | Some("navigation") => {
                if let Some(url) = data["url"].as_str() {
                    self.sync_tab_url(tab_id, url);
                    self.publish_event(BrowserEvent::Navigation { url: url.to_string() })?;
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
                self.apply_site_theme(tab_id, &data);
            }
            Some("setSetting") => {
                self.apply_setting(tab_id, &data);
            }
            Some("cookies") => {
                self.cookie_request_from_page(tab_id, &data);
            }
            Some("openTab") => {
                self.open_tab_from_page(tab_id, &data);
            }
            Some("jsResult") => {
                let id = data["id"].as_u64().unwrap_or(0);
                let result = if data["ok"].as_bool().unwrap_or(false) {
                    // Pass through the JSON representation of the result value.
                    Ok(data["result"].to_string())
                } else {
                    Err(data["error"].as_str().unwrap_or("unknown JavaScript error").to_string())
                };
                self.resolve_js(id, result);
            }
            Some(type_) => {
                error!("Unknown IPC message type: {}", type_);
            }
            None => {
                error!("IPC message missing type field");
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
        // Page-local ids restart with every document; scope them to the tab.
        let id = format!("{}:{}", tab_id, data["id"].as_str().unwrap_or(""));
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

    /// The main frame's URL in tab `id` as WebKit sees it, for deciding
    /// whether to trust an IPC message (any page can post one). Falls back to
    /// the tab's last known URL.
    fn tab_page_url(&self, id: usize) -> String {
        self.view_for(id)
            .and_then(|view| view.try_lock().ok().and_then(|view| view.url().ok()))
            .or_else(|| self.tabs.lock().ok().and_then(|tabs| tabs.get_tab(id).map(|t| t.url.clone())))
            .unwrap_or_default()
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
    fn open_tab_from_page(&self, tab_id: usize, data: &serde_json::Value) {
        let page_url = self.tab_page_url(tab_id);
        if !newtab::is_newtab_url(&page_url) {
            warn!("Ignoring openTab from {}", page_url);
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
        let mut items = vec![
            Action { title: "Duplicate Tab".into(), command: TabCommand::Create { url: url.clone(), jar: jar.clone() }, enabled: true, checked: false },
            Action { title: "Close Tab".into(), command: TabCommand::Close { id }, enabled: true, checked: false },
            Separator,
            Header("Open in Jar".into()),
            Action {
                title: format!("This window's jar ({})", self.profile.label()),
                command: TabCommand::Create { url: url.clone(), jar: None },
                enabled: jar.is_some(),
                checked: jar.is_none(),
            },
        ];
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
        let Some(view) = tab_bar.webview().lock().ok().map(|chrome| chrome.webview()) else { return };
        menu::show_tab_menu(objc2::rc::Retained::as_ptr(&view) as cocoa::base::id, x, y, items);
    }

    #[cfg(not(target_os = "macos"))]
    fn show_tab_menu(&self, _id: usize, _x: f64, _y: f64) {}

    fn cookie_request_from_page(&self, tab_id: usize, data: &serde_json::Value) {
        let page_url = self.tab_page_url(tab_id);
        if !newtab::is_newtab_url(&page_url) {
            warn!("Ignoring a cookie request from {}", page_url);
            return;
        }
        let request_id = data["id"].clone();
        let views = self.views.clone();
        let reply = move |result: Result<serde_json::Value, String>| {
            let (ok, payload) = match result {
                Ok(value) => (true, value),
                Err(e) => (false, serde_json::Value::String(e)),
            };
            let script = format!(
                "window.__tinkerCookies && window.__tinkerCookies.reply({}, {}, {});",
                request_id, ok, payload
            );
            let view = views.lock().ok().and_then(|views| views.get(&tab_id).cloned());
            if let Some(view) = view {
                if let Ok(view) = view.lock() {
                    if let Err(e) = view.evaluate_script(&script) {
                        warn!("Couldn't answer the cookies page: {}", e);
                    }
                }
            }
        };
        // Jar operations and a request's `jar` are honoured here too.
        self.cookie_request(data["request"].clone(), Box::new(reply));
    }

    /// A settings switch on the new-tab page was flipped. Only that page may
    /// change settings.
    fn apply_setting(&self, tab_id: usize, data: &serde_json::Value) {
        let page_url = self.tab_page_url(tab_id);
        if !newtab::is_newtab_url(&page_url) {
            debug!("Ignoring setSetting from {}", page_url);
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
                    other => {
                        warn!("Ignoring palette {:?}", other);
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
            (key, value) => warn!("Ignoring setting {:?} = {:?}", key, value),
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
        #[cfg(target_os = "macos")]
        {
            let standard = self.titlebar_standard.lock().ok().and_then(|s| *s);
            let (Some(window), Some(standard)) = (self.window.as_ref(), standard) else {
                warn!("Can't change the title bar: window or button layout unknown");
                return;
            };
            let before = window.inner_size();
            let clearance = titlebar::apply(window, on, standard);
            if let Some(ref tab_bar) = self.tab_bar {
                tab_bar.set_unified(on, clearance);
            }
            self.update_webview_bounds(window);
            info!("Title bar: {}", if on { "unified" } else { "standard" });
            debug!("Title bar change: inner size {:?} -> {:?}, content {:?}",
                before, window.inner_size(), chrome_and_content_bounds(window).1);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = on;
    }

    /// The content page reported a madnessinteractive.cc color scheme. Believe
    /// it only if the content view really is on the site: ask WebKit for the
    /// main frame's URL rather than trusting the message, since any page can
    /// post one.
    fn apply_site_theme(&self, tab_id: usize, data: &serde_json::Value) {
        let page_url = self.tab_page_url(tab_id);
        if !theme::is_madness_url(&page_url) {
            debug!("Ignoring themeChanged from {}", page_url);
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
                    tab_bar.update_address_bar(url);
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
        let active = self.tabs.lock()
            .map_err(|_| WebViewError::LockError("Failed to lock tab manager".to_string()))?
            .get_active_tab()
            .map(|t| (t.id, t.url.clone(), t.title.clone()));
        let Some((active_id, url, title)) = active else {
            return Ok(());
        };

        if let Some(view) = self.ensure_view(active_id)? {
            if let Ok(view) = view.lock() {
                let _ = view.set_visible(true);
                let _ = view.focus();
            }
        }
        let others: Vec<Arc<Mutex<WebView>>> = self.views.lock()
            .map(|views| views.iter().filter(|(id, _)| **id != active_id).map(|(_, v)| v.clone()).collect())
            .unwrap_or_default();
        for view in others {
            if let Ok(view) = view.lock() {
                let _ = view.set_visible(false);
            }
        }

        if let Some(ref tab_bar) = self.tab_bar {
            tab_bar.update_tab_url(active_id, &url);
            // Title is empty until the page reports one; keep the URL label.
            if !title.is_empty() {
                tab_bar.update_tab_title(active_id, &title);
            }
            tab_bar.set_active_tab(active_id as u32);
            tab_bar.update_address_bar(&url);
        }
        Ok(())
    }

    /// Tab `id`'s webview, built and started on the tab's URL the first time
    /// it's needed. None before the window exists (a session restored ahead of
    /// `run`, or headless).
    fn ensure_view(&self, id: usize) -> Result<Option<Arc<Mutex<WebView>>>, WebViewError> {
        if let Some(view) = self.view_for(id) {
            return Ok(Some(view));
        }
        let Some(window) = self.window.clone() else {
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
        #[cfg(target_os = "macos")]
        let popup_engine = self.clone();

        // The page gets only a minimal lifecycle-reporting init script; the
        // browser chrome lives in the separate TabBar webview.
        let builder = WebViewBuilder::new()
            .with_bounds(bounds)
            // update_tab_visibility shows it once it's the active tab.
            .with_visible(false)
            // Web Inspector: right-click > Inspect Element, and Safari's
            // Develop menu on macOS (isInspectable).
            .with_devtools(true)
            .with_ipc_handler(move |request: wry::http::Request<String>| {
                if let Err(e) = ipc_engine.handle_ipc_message(tab_id, request.body()) {
                    error!("Failed to handle IPC message: {}", e);
                }
            })
            // Native, so title changes without a load (single-page apps) count.
            .with_document_title_changed_handler(move |title| {
                title_engine.set_tab_title(tab_id, &title);
            })
            // Native, so back/forward from the page cache count too.
            .with_on_page_load_handler(move |event, url| {
                if let PageLoadEvent::Finished = event {
                    load_engine.sync_tab_url(tab_id, &url);
                }
            })
            // target="_blank" links and window.open open a tab in this window.
            // On macOS the tab keeps window.opener, which sign-in popups need;
            // elsewhere it's a fresh tab on the URL, without one.
            .with_new_window_req_handler(move |url, features| {
                #[cfg(target_os = "macos")]
                {
                    let mut engine = popup_engine.clone();
                    match engine.open_popup_tab(tab_id, &url, &features.opener) {
                        Ok(webview) => return NewWindowResponse::Create { webview },
                        Err(e) => error!("Opening {} without its opener: {}", url, e),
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
            // Tinker's own pages (tinker://newtab/), rendered from live state.
            .with_custom_protocol(newtab::SCHEME.to_string(), {
                let state = newtab::PageState::new(self);
                move |_webview_id, request| newtab::handle(&state, &request)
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
        builder.build_as_child(window).map_err(WebViewError::InitError)
    }

    fn update_webview_bounds(&self, window: &Window) {
        // Update tab bar bounds
        if let Some(ref tab_bar) = self.tab_bar {
            tab_bar.update_bounds(window);
        }

        // Every tab's webview, hidden ones included, so a switch shows the
        // page at the right size.
        let bounds = chrome_and_content_bounds(window).1;
        let views: Vec<Arc<Mutex<WebView>>> = self.views.lock()
            .map(|views| views.values().cloned().collect())
            .unwrap_or_default();
        for view in views {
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
    fn handle_window_event(&mut self, event: &WindowEvent, window: &Window) -> Result<(), String> {
        match event {
            WindowEvent::Resized(size) => {
                debug!("Handling window resize: {:?}", size);
                self.update_webview_bounds(window);
                Ok(())
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                // Dragged to a display with a different scale: the logical
                // layout is unchanged, but wry's units may not be.
                debug!("Scale factor changed to {}", scale_factor);
                self.update_webview_bounds(window);
                Ok(())
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.key_modifiers = *modifiers;
                Ok(())
            }
            WindowEvent::Focused(true) => {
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

/// `script` wrapped to report its value over IPC as a `jsResult` tagged `id`.
/// The value is the script's completion value (it runs through `eval`); a
/// returned Promise is awaited first, so `fetch(..).then(..)` and async IIFEs
/// answer with what they resolve to. A value JSON can't carry, and a throw or
/// rejection, come back as errors.
fn js_bridge_script(id: u64, script: &str) -> String {
    // JSON-encode the user script into a safe JS string literal for eval().
    let code = serde_json::to_string(script).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        r#"(function() {{
  function post(ok, value) {{
    var msg;
    try {{
      msg = ok
        ? JSON.stringify({{ type: "jsResult", id: {id}, ok: true, result: (value === undefined ? null : value) }})
        : JSON.stringify({{ type: "jsResult", id: {id}, ok: false, error: String(value) }});
    }} catch (e) {{
      msg = JSON.stringify({{ type: "jsResult", id: {id}, ok: false, error: "the result can't be sent as JSON: " + String(e) }});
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
            window: self.window.clone(),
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
            key_modifiers: self.key_modifiers,
            session_path: self.session_path.clone(),
            chrome_theme: self.chrome_theme.clone(),
            settings: self.settings.clone(),
            shortcuts: self.shortcuts.clone(),
            closed_tabs: self.closed_tabs.clone(),
            zoom_levels: self.zoom_levels.clone(),
            throwaway: self.throwaway.clone(),
            titlebar_standard: self.titlebar_standard.clone(),
            api_port: self.api_port,
            broker_url: self.broker_url.clone(),
            profile: self.profile.clone(),
        }
    }
}

#[cfg(test)]
mod bridge_tests {
    use super::js_bridge_script;

    #[test]
    fn bridge_awaits_promises_and_reports_unsendable_values() {
        let script = js_bridge_script(7, "fetch('/x').then(r => r.status)");
        assert!(script.contains(r#"typeof __r.then === "function""#), "awaits a returned Promise");
        assert!(script.contains("id: 7"));
        assert!(script.contains("can't be sent as JSON"));
        // The user script is a JSON string literal, never spliced in raw.
        assert!(script.contains(r#"eval("fetch('/x').then(r => r.status)")"#));
    }
}
