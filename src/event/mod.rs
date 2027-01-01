//! MQTT event system

use rumqttc::{Client, MqttOptions, QoS};
use serde::{Deserialize, Serialize};
use tracing::{info, error, debug};
use std::time::Duration;
use url::Url;
use serde_json::json;
use std::sync::mpsc::Sender;
use tokio::sync::broadcast;
use std::env;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserCommand {
    Navigate { url: String },
    /// `jar`: the cookie jar to open it in (a `--profile` name); none, the window's.
    CreateTab {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        jar: Option<String>,
        /// A cookie fixture to load into the jar before the page opens.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seed: Option<String>,
        /// The window to open it in: "new", or a window's number; none, the
        /// focused window.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<String>,
        /// Answer {id, url, jar, window} (or why not) through the JS-result channel.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply: Option<u64>,
    },
    /// Move tab `id` to window `window` ("new", or a window's number); its
    /// page moves live. Answers {id, window} through `reply`.
    MoveTab {
        id: usize,
        window: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply: Option<u64>,
    },
    CloseTab { id: usize },
    SwitchTab { id: usize },
    RecordEvent { event: BrowserEvent },
    PlayEvent { event: BrowserEvent },
    TakeScreenshot { id: u64, options: Option<serde_json::Value> },
    CreateBaseline {
        test_name: String,
        options: Option<serde_json::Value>,
        /// Answer {name, path, width, height} (or why not) through the JS-result channel.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<u64>,
    },
    RunVisualTest {
        test_name: String,
        /// How different one pixel must be to count as changed (0-1).
        tolerance: f64,
        options: Option<serde_json::Value>,
        /// Percent of pixels allowed to change before the test fails; none, 0.5
        /// (as `tinker ctl diff`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max: Option<f64>,
        /// Answer the verdict {name, passed, percent, tolerance, max,
        /// differing_pixels, total_pixels, diff} (or why there is none) through
        /// the JS-result channel.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<u64>,
    },
    FindElement { id: u64, selector: serde_json::Value },
    InteractElement { id: u64, selector: serde_json::Value, interaction: serde_json::Value },
    HighlightElement { selector: serde_json::Value, color: Option<String> },
    WaitForCondition { condition: serde_json::Value },
    GetPageInfo { id: u64 },
    /// Open tabs in order, as JSON, resolved through the JS-result channel.
    ListTabs { id: u64 },
    /// Windows: number, focused, tabs, frame; the same way.
    ListWindows { id: u64 },
    /// Split a window's view or end its split (`{count, rows}`, `{tabs:
    /// [ids], rows}` or `{off}`, optionally `window`); answers the window's
    /// split as JSON the same way.
    Split { id: u64, request: serde_json::Value },
    /// Mirror mode: `{on: true|false}` sets it (optionally in `window`), `{}`
    /// reports; answers the window's mirror state as JSON the same way.
    Mirror { id: u64, request: serde_json::Value },
    /// Compare runs: `{op: start|checkpoint|stop|status|list, ...}`; answers
    /// as JSON the same way.
    Compare { id: u64, request: serde_json::Value },
    /// Shortcuts and keybindings-file problems, as JSON, the same way.
    ListKeys { id: u64 },
    /// A cookie operation (cookies.rs `CookieRequest`), its JSON answer
    /// resolved through the JS-result channel.
    Cookies { id: u64, request: serde_json::Value },
    /// Quit the way Cmd+Q does: tabs saved, cookie rules swept, then exit.
    Quit,
    /// The active tab's own history, and reload.
    GoBack,
    GoForward,
    Reload,
    ExecuteJavaScript { id: u64, script: String },
    /// The same, in Tinker's own chrome (toolbar and tab strip), for debugging it.
    ExecuteChromeJavaScript { id: u64, script: String },
    StartNetworkMonitoring,
    StopNetworkMonitoring,
    GetNetworkStats,
    ExportNetworkHAR,
    AddNetworkFilter { filter: serde_json::Value },
    ClearNetworkFilters,
    // Performance monitoring commands
    StartPerformanceMonitoring,
    StopPerformanceMonitoring,
    CollectPerformanceMetrics { id: u64 },
    GetCoreWebVitals,
    GetMemoryMetrics,
    GetPerformanceSummary,
    StartJSProfiling { script_url: String },
    StopJSProfiling,
    AddPerformanceMarker { name: String, metadata: Option<serde_json::Value> },
    AddPerformanceMeasure {
        name: String,
        start_mark: String,
        end_mark: String,
        /// Answer {name, duration_ms} (or the marker that doesn't exist) through
        /// the JS-result channel.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<u64>,
    },
    // Console monitoring commands
    StartConsoleMonitoring,
    StopConsoleMonitoring,
    GetConsoleLogs { level: Option<String> },
    ClearConsoleLogs,
    SetConsoleFilter { level: Option<String> },
    // Recording/Replay commands
    StartRecording { name: String, start_url: String },
    StopRecording,
    PauseRecording,
    ResumeRecording,
    /// Write the recording in progress, or else the one stopped last.
    SaveRecording {
        path: String,
        /// Answer {path, events} with the path made absolute (or why nothing
        /// was written) through the JS-result channel.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<u64>,
    },
    LoadRecording { path: String },
    AddRecordingAssertion { expected_state: serde_json::Value, description: Option<String> },
    EnableRecordingSnapshots { interval_ms: u64 },
    StartPlayback,
    StopPlayback,
    PausePlayback,
    ResumePlayback,
    SeekPlayback { timestamp_ms: u64 },
    StepForward,
    StepBackward,
    SetPlaybackSpeed { speed: f32 },
    SetPlaybackLoop { enable: bool },
    GetPlaybackState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum BrowserEvent {
    Navigation { url: String },
    PageLoaded { url: String },
    TitleChanged { title: String },
    TabCreated { id: usize, url: String },
    TabClosed { id: usize },
    TabActivated { id: usize },
    TabUrlChanged { id: usize, url: String },
    TabTitleChanged { id: usize, title: String },
    Error { message: String },
    CommandReceived { command: String },
    CommandExecuted { command: String, success: bool },
    NetworkRequest { request: serde_json::Value },
    NetworkResponse { response: serde_json::Value },
    NetworkError { error: String },
    // Performance monitoring events
    PerformanceMetricsCollected { metrics: serde_json::Value },
    CoreWebVitalsUpdated { vitals: serde_json::Value },
    MemoryMetricsUpdated { metrics: serde_json::Value },
    JSProfilingStarted { profile_id: String },
    JSProfilingCompleted { profile: serde_json::Value },
    PerformanceMarkerAdded { name: String },
    PerformanceMeasureAdded { name: String, duration: f64 },
    // Console monitoring events
    ConsoleMessage { level: String, message: String, timestamp: u64, stack_trace: Option<String> },
    JavaScriptError { message: String, stack: String, filename: String, line: u32, column: u32 },
    ConsoleCleared,
    // Recording/Replay events
    RecordingStarted { name: String, start_url: String },
    RecordingStopped { name: String, event_count: usize, duration_ms: u64 },
    RecordingPaused,
    RecordingResumed,
    RecordingSaved { path: String },
    RecordingLoaded { path: String },
    PlaybackStarted,
    PlaybackStopped,
    PlaybackPaused,
    PlaybackResumed,
    PlaybackSeeked { timestamp_ms: u64 },
    PlaybackSpeedChanged { speed: f32 },
    PlaybackCompleted,
}

pub struct EventSystem {
    pub client: Option<Client>,
    pub options: MqttOptions,
    pub broker_url: String,
    client_id: String,
    command_sender: Option<Sender<BrowserCommand>>,
    last_reconnect_attempt: Option<std::time::Instant>,
    event_broadcast: Option<broadcast::Sender<BrowserEvent>>,
    command_broadcast: Option<broadcast::Receiver<BrowserCommand>>,
}

impl EventSystem {
    pub fn new(broker_url: &str, client_id: &str) -> Self {
        info!("Creating new event system with broker: {}", broker_url);

        // Use environment variables or fallback to provided values
        let default_port = env::var("DEFAULT_BROKER_PORT")
            .unwrap_or_else(|_| "3003".to_string())
            .parse::<u16>()
            .unwrap_or(3003);

        let default_broker = env::var("DEFAULT_BROKER_URL")
            .unwrap_or_else(|_| "localhost".to_string());

        // Ensure URL has mqtt:// scheme
        let broker_url = if !broker_url.starts_with("mqtt://") {
            format!("mqtt://{}", broker_url)
        } else {
            broker_url.to_string()
        };

        // Parse the MQTT URL
        let url = match Url::parse(&broker_url) {
            Ok(url) => url,
            Err(e) => {
                error!("Failed to parse broker URL: {}", e);
                // Default to environment variable if URL is invalid
                Url::parse(&default_broker).unwrap_or_else(|_| {
                    Url::parse(&format!("mqtt://localhost:{}", default_port)).unwrap()
                })
            }
        };

        let host = url.host_str().unwrap_or("localhost");
        let port = url.port().unwrap_or(default_port);

        debug!("MQTT configuration - host: {}, port: {}", host, port);

        let mut options = MqttOptions::new(client_id, host, port);
        options.set_keep_alive(Duration::from_secs(5));
        options.set_clean_session(true);

        Self {
            client: None,
            options,
            broker_url: broker_url.to_string(),
            client_id: client_id.to_string(),
            command_sender: None,
            last_reconnect_attempt: None,
            event_broadcast: None,
            command_broadcast: None,
        }
    }

    pub fn connect(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        debug!("Connecting to MQTT broker at {}", self.broker_url);
        let (client, mut connection) = Client::new(self.options.clone(), 10);

        // Store client first so we can publish the connection message
        self.client = Some(client);

        // Subscribe to command topic
        if let Some(ref mut client) = self.client {
            client.subscribe("browser/command", QoS::AtLeastOnce)?;
        }

        // Publish connection status
        let status = json!({
            "status": "connected",
            "client_id": self.options.client_id(),
            "timestamp": chrono::Utc::now().to_rfc3339(),
            "broker": self.broker_url
        });
        if let Some(ref mut client) = self.client {
            debug!("Publishing connection status");
            client.publish(
                "browser/connection",
                QoS::AtLeastOnce,
                false,
                serde_json::to_string(&status)?.as_bytes(),
            )?;
        }

        // Clone necessary fields for the event loop
        let mut event_system = self.clone();

        // Spawn a thread to handle incoming messages
        std::thread::spawn(move || {
            debug!("Starting MQTT event loop");
            for notification in connection.iter() {
                match notification {
                    Ok(rumqttc::Event::Incoming(rumqttc::Packet::Publish(msg))) => {
                        if let Err(e) = event_system.handle_incoming_message(&msg.topic, &msg.payload) {
                            error!("Failed to handle incoming message: {}", e);
                        }
                    }
                    Ok(event) => debug!("Received MQTT event: {:?}", event),
                    Err(e) => error!("MQTT error: {:?}", e),
                }
            }
        });

        Ok(())
    }

    fn try_reconnect(&mut self) -> bool {
        const RECONNECT_DELAY: Duration = Duration::from_secs(3);
        
        // Check if enough time has passed since last attempt
        if let Some(last_attempt) = self.last_reconnect_attempt {
            if last_attempt.elapsed() < RECONNECT_DELAY {
                return false;
            }
        }

        // Update last attempt time
        self.last_reconnect_attempt = Some(std::time::Instant::now());

        // Attempt reconnection
        match self.connect() {
            Ok(_) => {
                info!("Successfully reconnected to MQTT broker");
                true
            }
            Err(e) => {
                error!("Failed to reconnect to MQTT broker: {}. Will retry in {:?}", e, RECONNECT_DELAY);
                false
            }
        }
    }

    pub fn publish(&mut self, event: BrowserEvent) -> Result<(), Box<dyn std::error::Error>> {
        // If we're in test mode, just log and return success
        if cfg!(test) {
            debug!("Event published (test mode): {:?}", event);
            return Ok(());
        }

        // Broadcast to API server if available
        if let Some(ref broadcast_tx) = self.event_broadcast {
            if let Err(e) = broadcast_tx.send(event.clone()) {
                debug!("Failed to broadcast event to API server: {}", e);
            }
        }

        // If no client, try to reconnect
        if self.client.is_none() && !self.try_reconnect() {
            debug!("Event not published to MQTT (no broker connection): {:?}", event);
            return Ok(());
        }

        let topic = self.get_topic(&event);
        let payload = serde_json::to_string(&event)?;

        if let Some(ref mut client) = self.client {
            debug!("Publishing event to MQTT {}: {}", topic, payload);
            match client.publish(topic, QoS::AtLeastOnce, false, payload.as_bytes()) {
                Ok(_) => Ok(()),
                Err(e) => {
                    error!("Failed to publish event to MQTT: {}. Will retry connection later.", e);
                    self.client = None;
                    Ok(())
                }
            }
        } else {
            debug!("Event not published to MQTT (no broker): {:?}", event);
            Ok(())
        }
    }

    pub fn subscribe(&mut self, topic: &str) -> Result<(), Box<dyn std::error::Error>> {
        if let Some(ref mut client) = self.client {
            debug!("Subscribing to topic: {}", topic);
            client.subscribe(topic, QoS::AtLeastOnce)?;
            Ok(())
        } else {
            error!("Cannot subscribe: MQTT client not connected");
            Err("MQTT client not connected".into())
        }
    }

    pub fn set_command_sender(&mut self, sender: Sender<BrowserCommand>) {
        self.command_sender = Some(sender);
    }

    pub fn set_broadcast_channels(&mut self, event_tx: broadcast::Sender<BrowserEvent>, command_rx: broadcast::Receiver<BrowserCommand>) {
        self.event_broadcast = Some(event_tx);
        self.command_broadcast = Some(command_rx);
    }

    pub fn get_topic(&self, event: &BrowserEvent) -> &'static str {
        match event {
            BrowserEvent::Navigation { .. } => "browser/navigation",
            BrowserEvent::PageLoaded { .. } => "browser/page/loaded",
            BrowserEvent::TitleChanged { .. } => "browser/page/title",
            BrowserEvent::TabCreated { .. } => "browser/tabs/created",
            BrowserEvent::TabClosed { .. } => "browser/tabs/closed",
            BrowserEvent::TabActivated { .. } => "browser/tabs/activated",
            BrowserEvent::TabUrlChanged { .. } => "browser/tabs/url",
            BrowserEvent::TabTitleChanged { .. } => "browser/tabs/title",
            BrowserEvent::Error { .. } => "browser/error",
            BrowserEvent::CommandReceived { .. } => "browser/command/received",
            BrowserEvent::CommandExecuted { .. } => "browser/command/executed",
            BrowserEvent::NetworkRequest { .. } => "browser/network/request",
            BrowserEvent::NetworkResponse { .. } => "browser/network/response",
            BrowserEvent::NetworkError { .. } => "browser/network/error",
            BrowserEvent::PerformanceMetricsCollected { .. } => "browser/performance/metrics",
            BrowserEvent::CoreWebVitalsUpdated { .. } => "browser/performance/core-web-vitals",
            BrowserEvent::MemoryMetricsUpdated { .. } => "browser/performance/memory",
            BrowserEvent::JSProfilingStarted { .. } => "browser/performance/js-profiling/started",
            BrowserEvent::JSProfilingCompleted { .. } => "browser/performance/js-profiling/completed",
            BrowserEvent::PerformanceMarkerAdded { .. } => "browser/performance/marker",
            BrowserEvent::PerformanceMeasureAdded { .. } => "browser/performance/measure",
            // Console monitoring events
            BrowserEvent::ConsoleMessage { .. } => "browser/console/message",
            BrowserEvent::JavaScriptError { .. } => "browser/console/error",
            BrowserEvent::ConsoleCleared => "browser/console/cleared",
            // Recording/Replay events
            BrowserEvent::RecordingStarted { .. } => "browser/recording/started",
            BrowserEvent::RecordingStopped { .. } => "browser/recording/stopped",
            BrowserEvent::RecordingPaused => "browser/recording/paused",
            BrowserEvent::RecordingResumed => "browser/recording/resumed",
            BrowserEvent::RecordingSaved { .. } => "browser/recording/saved",
            BrowserEvent::RecordingLoaded { .. } => "browser/recording/loaded",
            BrowserEvent::PlaybackStarted => "browser/playback/started",
            BrowserEvent::PlaybackStopped => "browser/playback/stopped",
            BrowserEvent::PlaybackPaused => "browser/playback/paused",
            BrowserEvent::PlaybackResumed => "browser/playback/resumed",
            BrowserEvent::PlaybackSeeked { .. } => "browser/playback/seeked",
            BrowserEvent::PlaybackSpeedChanged { .. } => "browser/playback/speed",
            BrowserEvent::PlaybackCompleted => "browser/playback/completed",
        }
    }

    fn handle_incoming_message(&mut self, topic: &str, payload: &[u8]) -> Result<(), Box<dyn std::error::Error>> {
        match topic {
            "browser/command" => {
                let command_str = String::from_utf8_lossy(payload);
                // Log that we received a command
                self.publish(BrowserEvent::CommandReceived {
                    command: command_str.to_string(),
                })?;

                // Parse and handle the command
                if let Ok(command) = serde_json::from_str::<BrowserCommand>(&command_str) {
                    if let Some(sender) = &self.command_sender {
                        match sender.send(command) {
                            Ok(_) => {
                                self.publish(BrowserEvent::CommandExecuted {
                                    command: command_str.to_string(),
                                    success: true,
                                })?;
                            }
                            Err(e) => {
                                self.publish(BrowserEvent::Error {
                                    message: format!("Failed to send command: {}", e),
                                })?;
                                self.publish(BrowserEvent::CommandExecuted {
                                    command: command_str.to_string(),
                                    success: false,
                                })?;
                            }
                        }
                    }
                } else {
                    self.publish(BrowserEvent::Error {
                        message: format!("Invalid command format: {}", command_str),
                    })?;
                    self.publish(BrowserEvent::CommandExecuted {
                        command: command_str.to_string(),
                        success: false,
                    })?;
                }
            }
            _ => debug!("Received message on unhandled topic: {}", topic),
        }
        Ok(())
    }

    pub fn get_command_sender(&self) -> Option<Sender<BrowserCommand>> {
        self.command_sender.clone()
    }
}

// Add Clone implementation for EventSystem
impl Clone for EventSystem {
    fn clone(&self) -> Self {
        Self {
            client: None, // New connection will be created in event loop
            options: self.options.clone(),
            broker_url: self.broker_url.clone(),
            client_id: self.client_id.clone(),
            command_sender: self.command_sender.clone(),
            last_reconnect_attempt: self.last_reconnect_attempt.clone(),
            event_broadcast: self.event_broadcast.clone(),
            command_broadcast: None, // Receiver can't be cloned, will be set up separately
        }
    }
}
