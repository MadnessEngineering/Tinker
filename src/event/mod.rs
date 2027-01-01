//! MQTT event system

use rumqttc::{Client, MqttOptions, QoS};
use serde::{Deserialize, Serialize};
use tracing::{info, error, debug};
use std::time::Duration;
use url::Url;
use serde_json::json;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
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
    CreateBaseline { test_name: String, options: Option<serde_json::Value> },
    RunVisualTest { test_name: String, tolerance: f64, options: Option<serde_json::Value> },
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
    AddPerformanceMeasure { name: String, start_mark: String, end_mark: String },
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
    SaveRecording { path: String },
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

/// Why commands from browser/command aren't run, and how to change that.
const MQTT_CONTROL_OFF: &str =
    "MQTT control is off: start Tinker with --mqtt-control (or TINKER_MQTT_CONTROL=1) to let browser/command drive it";

/// The command a message on browser/command asks for, or why it isn't run. Nothing from the
/// broker runs unless MQTT control is on: whoever can publish to the topic drives the browser.
fn broker_command(payload: &str, control: bool) -> Result<BrowserCommand, String> {
    if !control {
        return Err(MQTT_CONTROL_OFF.to_string());
    }
    serde_json::from_str(payload).map_err(|_| format!("Invalid command format: {}", payload))
}

pub struct EventSystem {
    pub client: Option<Client>,
    pub options: MqttOptions,
    pub broker_url: String,
    client_id: String,
    /// Where commands from browser/command go: the engine's command pump, handed over only
    /// with MQTT control on. Shared with the listener thread's copy, which is made at connect,
    /// before the engine runs.
    command_sender: Arc<Mutex<Option<Sender<BrowserCommand>>>>,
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
            command_sender: Arc::default(),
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
        if let Ok(mut slot) = self.command_sender.lock() {
            *slot = Some(sender);
        }
    }

    /// Publish from the listener thread: a command's receipt and outcome. That thread drives
    /// the connection, so it can't wait on the client's request queue (a full one would never
    /// drain): a busy moment drops the report. It never reconnects either; a second connection
    /// under the same client id makes the broker drop the first.
    fn report(&mut self, event: BrowserEvent) {
        if let Some(ref broadcast_tx) = self.event_broadcast {
            // Err: no /ws client is listening.
            let _ = broadcast_tx.send(event.clone());
        }
        let topic = self.get_topic(&event);
        let Some(ref mut client) = self.client else {
            return;
        };
        match serde_json::to_string(&event) {
            Ok(payload) => {
                if let Err(e) = client.try_publish(topic, QoS::AtLeastOnce, false, payload) {
                    debug!("Dropped a report on {}: {}", topic, e);
                }
            }
            Err(e) => error!("Failed to serialize a report for {}: {}", topic, e),
        }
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
                self.report(BrowserEvent::CommandReceived {
                    command: command_str.to_string(),
                });

                let pump = self.command_sender.lock().ok().and_then(|sender| sender.clone());
                let outcome = broker_command(&command_str, pump.is_some()).and_then(|command| match pump {
                    Some(pump) => pump.send(command).map_err(|e| format!("Failed to send command: {}", e)),
                    None => Err(MQTT_CONTROL_OFF.to_string()),
                });
                if let Err(ref reason) = outcome {
                    debug!("Command from browser/command not run");
                    self.report(BrowserEvent::Error { message: reason.clone() });
                }
                self.report(BrowserEvent::CommandExecuted {
                    command: command_str.to_string(),
                    success: outcome.is_ok(),
                });
            }
            _ => debug!("Received message on unhandled topic: {}", topic),
        }
        Ok(())
    }

    pub fn get_command_sender(&self) -> Option<Sender<BrowserCommand>> {
        self.command_sender.lock().ok().and_then(|sender| sender.clone())
    }
}

// Add Clone implementation for EventSystem
impl Clone for EventSystem {
    fn clone(&self) -> Self {
        Self {
            // The same connection: the listener thread's copy reports over it (see `report`).
            client: self.client.clone(),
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

#[cfg(test)]
mod tests {
    use super::*;

    const NAVIGATE: &str = r#"{"navigate":{"url":"https://example.com/"}}"#;

    /// An event system set up as main.rs does when the API runs, and the API's /ws stream.
    fn with_ws_stream() -> (EventSystem, broadcast::Receiver<BrowserEvent>) {
        let mut events = EventSystem::new("localhost", "tinker-test");
        let (event_tx, event_rx) = broadcast::channel(8);
        let (_command_tx, command_rx) = broadcast::channel(8);
        events.set_broadcast_channels(event_tx, command_rx);
        (events, event_rx)
    }

    #[test]
    fn broker_commands_are_refused_while_mqtt_control_is_off() {
        let reason = broker_command(NAVIGATE, false).unwrap_err();
        assert!(reason.starts_with("MQTT control is off"), "{reason}");
        assert!(reason.contains("--mqtt-control") && reason.contains("TINKER_MQTT_CONTROL"), "says how to turn it on: {reason}");
    }

    #[test]
    fn broker_commands_run_when_mqtt_control_is_on() {
        match broker_command(NAVIGATE, true) {
            Ok(BrowserCommand::Navigate { url }) => assert_eq!(url, "https://example.com/"),
            other => panic!("expected the navigate command, got {other:?}"),
        }
        assert!(broker_command("navigate please", true).unwrap_err().starts_with("Invalid command format"));
    }

    #[test]
    fn a_pump_handed_over_after_connect_reaches_the_listener() {
        let (mut events, mut ws) = with_ws_stream();
        // connect() gives the listener thread its copy before the engine runs.
        let mut listener = events.clone();
        let (pump, commands) = std::sync::mpsc::channel();
        events.set_command_sender(pump);

        listener.handle_incoming_message("browser/command", NAVIGATE.as_bytes()).unwrap();

        assert!(matches!(commands.try_recv(), Ok(BrowserCommand::Navigate { .. })));
        assert!(matches!(ws.try_recv(), Ok(BrowserEvent::CommandReceived { .. })));
        assert!(matches!(ws.try_recv(), Ok(BrowserEvent::CommandExecuted { success: true, .. })));
    }

    #[test]
    fn without_mqtt_control_a_command_is_not_run_and_the_reply_says_why() {
        let (mut events, mut ws) = with_ws_stream();

        events.handle_incoming_message("browser/command", NAVIGATE.as_bytes()).unwrap();

        assert!(matches!(ws.try_recv(), Ok(BrowserEvent::CommandReceived { .. })));
        match ws.try_recv() {
            Ok(BrowserEvent::Error { message }) => assert!(message.starts_with("MQTT control is off"), "{message}"),
            other => panic!("expected the reason, got {other:?}"),
        }
        assert!(matches!(ws.try_recv(), Ok(BrowserEvent::CommandExecuted { success: false, .. })));
    }
}
