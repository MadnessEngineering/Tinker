//! MQTT event system

use rumqttc::{
    Client, Connection, Event, EventLoop, MqttOptions, Packet, QoS, Request, Subscribe, SubscribeFilter,
};
use serde::{Deserialize, Serialize};
use tracing::{info, error, debug, trace, warn};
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

impl BrowserCommand {
    /// The command's name as the wire spells it (`navigate`, `go_back`), for logs: its fields
    /// carry URLs, scripts, typed text and cookie values.
    pub fn kind(&self) -> String {
        match serde_json::to_value(self) {
            Ok(serde_json::Value::String(name)) => name,
            Ok(serde_json::Value::Object(fields)) => fields.into_iter().next().map(|(name, _)| name).unwrap_or_default(),
            _ => String::new(),
        }
    }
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

impl BrowserEvent {
    /// What happened, as its MQTT topic, for logs: the fields carry page URLs, titles and
    /// console text.
    pub fn kind(&self) -> &'static str {
        match self {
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
}

/// Where commands for this browser arrive. No other subscription may match it: a broker may
/// send a message once per matching subscription (Mosquitto 2.x does), and every copy runs.
const COMMAND_TOPIC: &str = "browser/command";

/// Requests the connection holds before `publish` drops events rather than wait for room:
/// enough for a burst of them (a page logging in a loop) while the connection catches up.
const REQUEST_QUEUE: usize = 1000;

/// The pause after a failed connection attempt, doubling up to `RETRY_MAX` while they keep
/// failing: rumqttc tries again as soon as it is polled.
const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(5);

/// Whether a subscription to `filter` would also deliver the command topic's messages.
fn covers_command_topic(filter: &str) -> bool {
    rumqttc::matches(COMMAND_TOPIC, filter)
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
    /// Topic filters held on the broker. The session is clean, so the broker forgets them when
    /// the connection drops; the listener subscribes them again on every connect. Shared with
    /// the listener thread's copy.
    subscriptions: Arc<Mutex<Vec<String>>>,
    /// Events dropped since one last reached the request queue.
    dropped: usize,
    last_reconnect_attempt: Option<std::time::Instant>,
    event_broadcast: Option<broadcast::Sender<BrowserEvent>>,
    command_broadcast: Option<broadcast::Receiver<BrowserCommand>>,
}

impl EventSystem {
    pub fn new(broker_url: &str, client_id: &str) -> Self {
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

        // The parsed host: the broker URL as given may carry user:password.
        info!("MQTT broker {}:{}", host, port);

        let mut options = MqttOptions::new(client_id, host, port);
        options.set_keep_alive(Duration::from_secs(5));
        options.set_clean_session(true);

        Self {
            client: None,
            options,
            broker_url: broker_url.to_string(),
            client_id: client_id.to_string(),
            command_sender: Arc::default(),
            subscriptions: Arc::new(Mutex::new(vec![COMMAND_TOPIC.to_string()])),
            dropped: 0,
            last_reconnect_attempt: None,
            event_broadcast: None,
            command_broadcast: None,
        }
    }

    pub fn connect(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        let (host, port) = self.options.broker_address();
        debug!("Connecting to MQTT broker at {}:{}", host, port);
        let (client, mut connection) = Client::new(self.options.clone(), REQUEST_QUEUE);

        // Store client first so we can publish the connection message
        self.client = Some(client);

        let status = self.connection_status();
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
        std::thread::Builder::new()
            .name("tinker-mqtt".into())
            .spawn(move || event_system.listen(&mut connection))?;

        Ok(())
    }

    /// What `browser/connection` says on connecting. The broker as host and port: the URL as
    /// given may carry a user:password, and every subscriber reads this.
    fn connection_status(&self) -> serde_json::Value {
        let (host, port) = self.options.broker_address();
        json!({
            "status": "connected",
            "client_id": self.options.client_id(),
            "timestamp": chrono::Utc::now().to_rfc3339(),
            "broker": format!("mqtt://{host}:{port}"),
        })
    }

    /// Drive the connection and act on what arrives. rumqttc connects when polled, and
    /// reconnects the same way after a failure.
    fn listen(&mut self, connection: &mut Connection) {
        debug!("Starting MQTT event loop");
        let mut retry = RETRY_MIN;
        let mut failing = false;
        while let Ok(notification) = connection.recv() {
            match notification {
                Ok(Event::Incoming(Packet::ConnAck(_))) => {
                    info!("Connected to the MQTT broker");
                    retry = RETRY_MIN;
                    failing = false;
                    self.resubscribe(&mut connection.eventloop);
                }
                Ok(Event::Incoming(Packet::Publish(msg))) => {
                    if let Err(e) = self.handle_incoming_message(&msg.topic, &msg.payload) {
                        error!("Failed to handle incoming message: {}", e);
                    }
                }
                // trace: two per published event (its publish and its ack), two per keep-alive.
                Ok(event) => trace!("Received MQTT event: {:?}", event),
                Err(e) => {
                    if failing {
                        debug!("MQTT connection still failing: {}", e);
                    } else {
                        warn!("MQTT connection failed: {}; retrying", e);
                        failing = true;
                    }
                    std::thread::sleep(retry);
                    retry = (retry * 2).min(RETRY_MAX);
                }
            }
        }
    }

    /// Subscribe every held filter ahead of anything already waiting: rumqttc sends the
    /// eventloop's `pending` before its request queue, which may be full of events held while
    /// the broker was away.
    fn resubscribe(&self, eventloop: &mut EventLoop) {
        let filters: Vec<SubscribeFilter> = match self.subscriptions.lock() {
            Ok(filters) => filters
                .iter()
                .map(|filter| SubscribeFilter::new(filter.clone(), QoS::AtLeastOnce))
                .collect(),
            Err(_) => return,
        };
        // rumqttc takes an empty SUBSCRIBE for a protocol error and drops the connection.
        if filters.is_empty() {
            return;
        }
        let mut pending = vec![Request::Subscribe(Subscribe::new_many(filters))];
        pending.extend(eventloop.pending.by_ref());
        eventloop.pending = pending.into_iter();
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
            debug!("Event published (test mode) on {}", self.get_topic(&event));
            return Ok(());
        }

        // Broadcast to API server if available
        if let Some(ref broadcast_tx) = self.event_broadcast {
            // Err: no /ws client is listening.
            let _ = broadcast_tx.send(event.clone());
        }

        // If no client, try to reconnect
        if self.client.is_none() && !self.try_reconnect() {
            debug!("Event on {} not published to MQTT (no broker connection)", self.get_topic(&event));
            return Ok(());
        }

        self.forward(&event);
        Ok(())
    }

    /// Queue `event` for the broker, or drop it if the queue is full. The UI thread publishes,
    /// so this never waits (rumqttc takes from the queue only while connected), and a full
    /// queue isn't a lost connection: rumqttc reconnects by itself.
    fn forward(&mut self, event: &BrowserEvent) {
        if self.enqueue(event) {
            if self.dropped > 0 {
                info!("MQTT: dropped {} events while the request queue was full", self.dropped);
                self.dropped = 0;
            }
        } else {
            if self.dropped == 0 {
                warn!("MQTT request queue full (is the broker away?): dropping events until it has room");
            }
            self.dropped += 1;
        }
    }

    /// Put `event` in the connection's request queue if it has room, without waiting; whether
    /// it went in.
    fn enqueue(&mut self, event: &BrowserEvent) -> bool {
        let topic = self.get_topic(event);
        let Some(ref mut client) = self.client else {
            return false;
        };
        match serde_json::to_string(event) {
            Ok(payload) => client.try_publish(topic, QoS::AtLeastOnce, false, payload).is_ok(),
            Err(e) => {
                error!("Failed to serialize an event for {}: {}", topic, e);
                false
            }
        }
    }

    /// Subscribe to `topic`, now and after every reconnect. A filter that also matches the
    /// command topic is refused (see `COMMAND_TOPIC`).
    pub fn subscribe(&mut self, topic: &str) -> Result<(), Box<dyn std::error::Error>> {
        if covers_command_topic(topic) {
            return Err(format!("a subscription to {topic} would deliver every command on {COMMAND_TOPIC} twice").into());
        }
        if let Some(ref mut client) = self.client {
            debug!("Subscribing to topic: {}", topic);
            client.subscribe(topic, QoS::AtLeastOnce)?;
            if let Ok(mut filters) = self.subscriptions.lock() {
                if !filters.iter().any(|filter| filter == topic) {
                    filters.push(topic.to_string());
                }
            }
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
        if !self.enqueue(&event) {
            debug!("Dropped a report on {}", self.get_topic(&event));
        }
    }

    pub fn set_broadcast_channels(&mut self, event_tx: broadcast::Sender<BrowserEvent>, command_rx: broadcast::Receiver<BrowserCommand>) {
        self.event_broadcast = Some(event_tx);
        self.command_broadcast = Some(command_rx);
    }

    pub fn get_topic(&self, event: &BrowserEvent) -> &'static str {
        event.kind()
    }

    fn handle_incoming_message(&mut self, topic: &str, payload: &[u8]) -> Result<(), Box<dyn std::error::Error>> {
        match topic {
            COMMAND_TOPIC => {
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
            subscriptions: self.subscriptions.clone(),
            dropped: 0,
            last_reconnect_attempt: self.last_reconnect_attempt.clone(),
            event_broadcast: self.event_broadcast.clone(),
            command_broadcast: None, // Receiver can't be cloned, will be set up separately
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;
    use std::time::Instant;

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
    fn an_event_s_kind_is_its_topic_and_a_command_s_its_wire_name() {
        let title = BrowserEvent::TabTitleChanged { id: 1, title: "Acme Freezer 3".into() };
        assert_eq!(title.kind(), "browser/tabs/title");
        assert_eq!(EventSystem::new("localhost", "tinker-test").get_topic(&title), "browser/tabs/title");
        assert_eq!(BrowserCommand::GoBack.kind(), "go_back");
        assert_eq!(BrowserCommand::ExecuteJavaScript { id: 1, script: "s3cret".into() }.kind(), "execute_java_script");
    }

    #[test]
    fn broker_credentials_and_mqtt_payloads_never_reach_the_log() {
        let out = crate::logging::capture_logs(Some("trace"), || {
            let mut events = EventSystem::new("mqtt://user:s3cret@127.0.0.1:1883", "tinker-test");
            events.handle_incoming_message(COMMAND_TOPIC, br#"{"execute_java_script":{"id":1,"script":"s3cret()"}}"#).unwrap();
            events.handle_incoming_message(COMMAND_TOPIC, b"s3cret, not a command").unwrap();
            events.publish(BrowserEvent::ConsoleMessage { level: "log".into(), message: "s3cret".into(), timestamp: 0, stack_trace: None }).unwrap();
        });
        assert!(out.contains("MQTT broker 127.0.0.1:1883"), "{out}");
        assert!(out.contains("Command from browser/command not run"), "{out}");
        assert!(!out.contains("s3cret") && !out.contains("user:"), "{out}");
    }

    #[test]
    fn the_connection_status_names_the_broker_without_its_credentials() {
        let status = EventSystem::new("mqtt://user:s3cret@broker.local:1884", "tinker-test").connection_status();
        assert_eq!(status["broker"], "mqtt://broker.local:1884");
        assert!(!status.to_string().contains("s3cret") && !status.to_string().contains("user"), "{status}");
    }

    #[test]
    fn connecting_logs_the_broker_s_host_not_its_credentials() {
        let broker = FakeBroker::start();
        let url = broker.url().replace("mqtt://", "mqtt://user:s3cret@");
        let out = crate::logging::capture_logs(Some("trace"), || {
            EventSystem::new(&url, "tinker-test").connect().unwrap();
        });
        assert!(out.contains("Connecting to MQTT broker at 127.0.0.1:"), "{out}");
        assert!(!out.contains("s3cret") && !out.contains("user:"), "{out}");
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

    /// How long a test waits for the client to do something it should do at once.
    const WAIT: Duration = Duration::from_secs(5);

    /// Just enough of an MQTT 3.1.1 broker to run the real client and listener against, one
    /// client connection at a time. Sessions are clean: a new connection starts with no
    /// subscriptions. Like Mosquitto 2.x, it sends a message once per matching subscription.
    struct FakeBroker {
        listener: TcpListener,
    }

    /// One client connection, and the filters subscribed on it.
    struct Session {
        stream: TcpStream,
        filters: Vec<String>,
    }

    impl FakeBroker {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            Self { listener }
        }

        fn url(&self) -> String {
            format!("mqtt://127.0.0.1:{}", self.listener.local_addr().unwrap().port())
        }

        fn next_connection(&self, within: Duration) -> Option<TcpStream> {
            let deadline = Instant::now() + within;
            while Instant::now() < deadline {
                match self.listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        return Some(stream);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(5)),
                    Err(e) => panic!("accept: {e}"),
                }
            }
            None
        }

        /// The client's next connection, its CONNECT accepted.
        fn accept(&self) -> Session {
            let stream = self.next_connection(WAIT).expect("the client connects");
            let mut session = Session { stream, filters: Vec::new() };
            let (header, _) = session.read_packet(WAIT).unwrap().expect("CONNECT");
            assert_eq!(header >> 4, 1, "CONNECT first");
            session.stream.write_all(&[0x20, 0x02, 0x00, 0x00]).unwrap();
            session
        }

        /// Close every connection the client opens for `span`; how many it opened.
        fn hang_up_on_every_connection(&self, span: Duration) -> usize {
            let deadline = Instant::now() + span;
            let mut attempts = 0;
            while let Some(stream) = self.next_connection(deadline.saturating_duration_since(Instant::now())) {
                drop(stream);
                attempts += 1;
            }
            attempts
        }
    }

    impl Session {
        /// The next packet's first byte and body, or None if none starts within `wait`.
        fn read_packet(&mut self, wait: Duration) -> io::Result<Option<(u8, Vec<u8>)>> {
            self.stream.set_read_timeout(Some(wait))?;
            let mut header = [0u8; 1];
            match self.stream.read(&mut header) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(_) => {}
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => return Ok(None),
                Err(e) => return Err(e),
            }
            self.stream.set_read_timeout(Some(WAIT))?;
            let (mut length, mut shift) = (0usize, 0);
            loop {
                let mut byte = [0u8; 1];
                self.stream.read_exact(&mut byte)?;
                length |= usize::from(byte[0] & 0x7f) << shift;
                if byte[0] & 0x80 == 0 {
                    break;
                }
                shift += 7;
            }
            let mut body = vec![0u8; length];
            self.stream.read_exact(&mut body)?;
            Ok(Some((header[0], body)))
        }

        /// Read the client's next packet, if one comes within `wait`, and answer it.
        fn serve_one(&mut self, wait: Duration) {
            let Some((header, body)) = self.read_packet(wait).unwrap() else {
                return;
            };
            match header >> 4 {
                // SUBSCRIBE: packet id, then (filter, QoS) pairs; all granted at QoS 1.
                8 => {
                    let mut rest = &body[2..];
                    let mut suback = vec![0x90, 2, body[0], body[1]];
                    while rest.len() > 2 {
                        let length = usize::from(u16::from_be_bytes([rest[0], rest[1]]));
                        self.filters.push(String::from_utf8_lossy(&rest[2..2 + length]).into_owned());
                        suback.push(1);
                        suback[1] += 1;
                        rest = &rest[3 + length..];
                    }
                    self.stream.write_all(&suback).unwrap();
                }
                // PUBLISH (the client's status and reports): QoS 1 wants a PUBACK.
                3 if (header >> 1) & 0x03 == 1 => {
                    let length = usize::from(u16::from_be_bytes([body[0], body[1]]));
                    self.stream.write_all(&[0x40, 0x02, body[2 + length], body[3 + length]]).unwrap();
                }
                // PINGREQ
                12 => self.stream.write_all(&[0xd0, 0x00]).unwrap(),
                _ => {}
            }
        }

        /// Answer the client for `span`.
        fn serve(&mut self, span: Duration) {
            let deadline = Instant::now() + span;
            while Instant::now() < deadline {
                self.serve_one(Duration::from_millis(50));
            }
        }

        /// Answer the client until one of its subscriptions matches `topic`; whether one did
        /// within `within`.
        fn await_subscription(&mut self, topic: &str, within: Duration) -> bool {
            let deadline = Instant::now() + within;
            while !self.filters.iter().any(|filter| rumqttc::matches(topic, filter)) {
                if Instant::now() >= deadline {
                    return false;
                }
                self.serve_one(Duration::from_millis(50));
            }
            true
        }

        /// Send a message on `topic` at QoS 0, once per matching subscription.
        fn deliver(&mut self, topic: &str, payload: &str) {
            let mut body = (topic.len() as u16).to_be_bytes().to_vec();
            body.extend_from_slice(topic.as_bytes());
            body.extend_from_slice(payload.as_bytes());
            let mut packet = vec![0x30];
            let mut length = body.len();
            loop {
                let byte = (length % 128) as u8;
                length /= 128;
                packet.push(if length > 0 { byte | 0x80 } else { byte });
                if length == 0 {
                    break;
                }
            }
            packet.extend_from_slice(&body);
            for _ in self.filters.iter().filter(|filter| rumqttc::matches(topic, filter)) {
                self.stream.write_all(&packet).unwrap();
            }
        }
    }

    /// Commands that reach the pump: the first within `WAIT`, the rest until half a second
    /// passes without another.
    fn commands_run(commands: &mpsc::Receiver<BrowserCommand>) -> usize {
        if commands.recv_timeout(WAIT).is_err() {
            return 0;
        }
        let mut count = 1;
        while commands.recv_timeout(Duration::from_millis(500)).is_ok() {
            count += 1;
        }
        count
    }

    /// An event system connected to `broker`, its commands going to the returned pump.
    fn connected(broker: &FakeBroker) -> (EventSystem, mpsc::Receiver<BrowserCommand>) {
        let mut events = EventSystem::new(&broker.url(), "tinker-test");
        events.connect().unwrap();
        let (pump, commands) = mpsc::channel();
        events.set_command_sender(pump);
        (events, commands)
    }

    #[test]
    fn a_command_published_once_runs_once() {
        let broker = FakeBroker::start();
        let (mut events, commands) = connected(&broker);
        // A wildcard that also matches the command topic.
        let _ = events.subscribe("browser/#");

        let mut session = broker.accept();
        assert!(session.await_subscription(COMMAND_TOPIC, WAIT), "the command topic is subscribed");
        session.serve(Duration::from_millis(300));
        session.deliver(COMMAND_TOPIC, NAVIGATE);

        assert_eq!(commands_run(&commands), 1);
    }

    /// Forward `count` events from another thread, as the UI thread publishes them; how many
    /// were dropped. Fails rather than hangs if forwarding waits.
    fn forward_on_another_thread(mut events: EventSystem, count: usize) -> usize {
        let (done, finished) = mpsc::channel();
        std::thread::spawn(move || {
            for id in 0..count {
                events.forward(&BrowserEvent::TabActivated { id });
            }
            let _ = done.send(events.dropped);
        });
        finished.recv_timeout(WAIT).expect("publishing waited for the broker")
    }

    #[test]
    fn commands_still_arrive_after_the_broker_drops_the_connection() {
        let broker = FakeBroker::start();
        let (events, commands) = connected(&broker);
        let mut session = broker.accept();
        assert!(session.await_subscription(COMMAND_TOPIC, WAIT));
        session.deliver(COMMAND_TOPIC, NAVIGATE);
        assert_eq!(commands_run(&commands), 1);

        // A broker restart: the connection and its clean session are gone. The client sees that
        // at once and waits to retry, while events fill its queue.
        drop(session);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(forward_on_another_thread(events, REQUEST_QUEUE + 1), 1, "the queue is full");
        let mut session = broker.accept();
        assert!(session.await_subscription(COMMAND_TOPIC, WAIT), "the command topic is subscribed again");
        session.deliver(COMMAND_TOPIC, NAVIGATE);

        assert_eq!(commands_run(&commands), 1);
    }

    #[test]
    fn publishing_never_waits_for_a_broker_that_is_away() {
        let mut events = EventSystem::new("localhost", "tinker-test");
        // A connection nobody polls, as while the broker is away: rumqttc reads its request
        // queue only while connected.
        let (client, _connection) = Client::new(events.options.clone(), REQUEST_QUEUE);
        events.client = Some(client);

        let dropped = forward_on_another_thread(events, REQUEST_QUEUE + 50);

        assert_eq!(dropped, 50, "the queue holds {REQUEST_QUEUE}; the rest are dropped");
    }

    #[test]
    fn a_subscription_that_would_deliver_commands_twice_is_refused() {
        for filter in ["browser/#", "browser/+", "#", "+/command", "browser/command", "browser/command/#"] {
            assert!(covers_command_topic(filter), "{filter}");
        }
        for filter in ["browser/navigation", "browser/command/received", "browser/+/received", "display/#"] {
            assert!(!covers_command_topic(filter), "{filter}");
        }
        let mut events = EventSystem::new("localhost", "tinker-test");
        let reason = events.subscribe("browser/#").unwrap_err().to_string();
        assert!(reason.contains("twice"), "{reason}");
    }

    #[test]
    fn a_broker_that_keeps_hanging_up_is_retried_after_a_pause() {
        let broker = FakeBroker::start();
        let (_events, _commands) = connected(&broker);

        let attempts = broker.hang_up_on_every_connection(Duration::from_secs(3));

        assert!((1..=4).contains(&attempts), "{attempts} connection attempts in 3 s");
    }
}
