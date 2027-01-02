//! Shared displays: Tinker on a lab monitor, driven by agents over MQTT.
//!
//! A display Tinker (`tinker --display`) owns one screen. It keeps one small
//! retained message on the broker describing itself, and takes three
//! commands: show a named view for a while, extend, release. Agents read the
//! retained states (a line per screen), pick the least recently used free
//! screen, and send it a command; the screen alone decides and reports back.
//!
//! Views are names each screen maps to URLs itself (`~/.tinker/display.json`),
//! so nothing on the broker can make a screen open an arbitrary page.
//!
//! Topics, under `tinker/display/<site>/<room>/<name>/`:
//! - `state` (retained): [`ScreenState`]; `health: "offline"` via the last will
//! - `cmd`: [`ScreenCommand`]
//! - `event`: the outcome of each command, tagged with its `request` id

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rumqttc::{AsyncClient, Event, LastWill, MqttOptions, Packet, QoS};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::broadcast;
use tracing::{debug, info, warn};

use crate::event::BrowserCommand;

pub const TOPIC_ROOT: &str = "tinker/display";
/// Longest a routine claim may run before it must be extended.
pub const MAX_MINUTES: u64 = 60;
/// A screen whose state is older than this is treated as gone.
pub const STALE_SECS: u64 = 90;
/// How often a screen refreshes its retained state.
const HEARTBEAT_SECS: u64 = 15;

// ---- Configuration --------------------------------------------------------

/// `~/.tinker/display.json` on a display Tinker.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplayConfig {
    /// `site/room/name`, e.g. `boston/freezer-room/wall-1`.
    pub screen: String,
    /// `mqtt://host:port`. Optional: falls back to [`broker_url`].
    #[serde(default)]
    pub broker: Option<String>,
    /// The view shown when nobody holds the screen.
    pub home: String,
    /// View name -> URL. The only pages the screen will open.
    pub views: BTreeMap<String, String>,
    /// Claim length when a command doesn't say.
    #[serde(default = "default_minutes")]
    pub default_minutes: u64,
}

fn default_minutes() -> u64 {
    5
}

pub fn default_config_path() -> PathBuf {
    crate::browser::session::default_session_path().with_file_name("display.json")
}

impl DisplayConfig {
    pub fn load(path: &std::path::Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {}", path.display(), e))?;
        let config: Self = serde_json::from_str(&text).map_err(|e| format!("{}: {}", path.display(), e))?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<(), String> {
        if screen_topic_base(&self.screen).is_none() {
            return Err(format!("screen must be site/room/name, got {:?}", self.screen));
        }
        if !self.views.contains_key(&self.home) {
            return Err(format!("home view {:?} isn't in views", self.home));
        }
        Ok(())
    }
}

/// The broker: an explicit URL, else TINKER_BROKER, else the workshop's
/// AWSIP/AWSPORT, else `broker` in ~/.tinker/settings.json (the app doesn't see
/// shell variables), else the display config's.
pub fn broker_url(explicit: Option<&str>) -> Option<String> {
    if let Some(url) = explicit {
        return Some(url.to_string());
    }
    if let Ok(url) = std::env::var("TINKER_BROKER") {
        return Some(url);
    }
    if let Ok(host) = std::env::var("AWSIP") {
        let port = std::env::var("AWSPORT").unwrap_or_else(|_| "1883".to_string());
        return Some(format!("mqtt://{}:{}", host, port));
    }
    let settings = crate::browser::session::default_session_path().with_file_name("settings.json");
    let from_settings = std::fs::read_to_string(settings).ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|v| v["broker"].as_str().map(str::to_string));
    from_settings.or_else(|| DisplayConfig::load(&default_config_path()).ok().and_then(|c| c.broker))
}

/// `mqtt://host:port` or `host:port` -> (host, port).
pub fn parse_broker(url: &str) -> Result<(String, u16), String> {
    let rest = url.strip_prefix("mqtt://").unwrap_or(url);
    let (host, port) = match rest.rsplit_once(':') {
        Some((host, port)) => (
            host,
            port.trim_end_matches('/').parse::<u16>().map_err(|e| format!("bad port in broker URL {}: {}", broker_label(url), e))?,
        ),
        None => (rest.trim_end_matches('/'), 1883),
    };
    if host.is_empty() {
        return Err(format!("no host in broker URL {:?}", broker_label(url)));
    }
    Ok((host.to_string(), port))
}

/// What logs and errors show of a broker URL: host:port, never a user:password, path or query.
pub fn broker_label(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    // Past the last `@` first: a password may hold a raw `/`, `?` or `#`. An `@` in a path
    // then shows less than the host, never a password.
    let host = rest.rsplit_once('@').map_or(rest, |(_, host)| host);
    host.split(['/', '?', '#']).next().unwrap_or(host)
}

/// `tinker/display/<site>/<room>/<name>` for a `site/room/name` screen id.
pub fn screen_topic_base(screen: &str) -> Option<String> {
    let parts: Vec<&str> = screen.split('/').collect();
    let ok = parts.len() == 3
        && parts.iter().all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    ok.then(|| format!("{}/{}", TOPIC_ROOT, screen))
}

// ---- The screen's state and its rules -------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    #[default]
    Routine,
    /// Takes a screen from a routine holder (a freezer alarm, say).
    Alarm,
}

/// What a screen tells everyone about itself (retained).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScreenState {
    pub screen: String,
    /// The view on screen.
    pub showing: String,
    /// Who holds the screen; None when it's free (showing its home view).
    pub owner: Option<String>,
    pub priority: Priority,
    /// Unix seconds the claim ends.
    pub until: Option<u64>,
    /// Unix seconds a claim last started or ended: least recently used first.
    pub last_used: u64,
    /// Unix seconds of the screen's last heartbeat.
    pub seen: u64,
    /// "ok", or "offline" (the broker publishes that if the screen drops).
    pub health: String,
    /// The views this screen can show.
    pub views: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ScreenCommand {
    Show {
        view: String,
        by: String,
        #[serde(default)]
        minutes: Option<u64>,
        #[serde(default)]
        priority: Priority,
        #[serde(default)]
        request: Option<String>,
    },
    Extend {
        by: String,
        minutes: u64,
        #[serde(default)]
        request: Option<String>,
    },
    Release {
        by: String,
        #[serde(default)]
        request: Option<String>,
    },
}

impl ScreenCommand {
    pub fn request(&self) -> Option<&str> {
        match self {
            Self::Show { request, .. } | Self::Extend { request, .. } | Self::Release { request, .. } => request.as_deref(),
        }
    }

    pub fn by(&self) -> &str {
        match self {
            Self::Show { by, .. } | Self::Extend { by, .. } | Self::Release { by, .. } => by,
        }
    }

    /// The command's `op`, for logs: its other fields are whatever the publisher sent.
    pub fn op(&self) -> &'static str {
        match self {
            Self::Show { .. } => "show",
            Self::Extend { .. } => "extend",
            Self::Release { .. } => "release",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Accepted,
    Refused(String),
}

impl ScreenState {
    pub fn new(config: &DisplayConfig, now: u64) -> Self {
        Self {
            screen: config.screen.clone(),
            showing: config.home.clone(),
            owner: None,
            priority: Priority::Routine,
            until: None,
            last_used: 0,
            seen: now,
            health: "ok".to_string(),
            views: config.views.keys().cloned().collect(),
        }
    }

    /// Free: nobody holds it, or the claim has run out.
    pub fn is_free(&self, now: u64) -> bool {
        self.owner.is_none() || self.until.map_or(false, |until| until <= now)
    }

    /// Could a claim at `priority` take this screen now?
    pub fn available_to(&self, priority: Priority, now: u64) -> bool {
        self.is_free(now) || priority > self.priority
    }

    /// Apply a command. On acceptance the state is updated; the caller shows
    /// `self.showing`. Views must be ones this screen knows.
    pub fn apply(&mut self, command: &ScreenCommand, config: &DisplayConfig, now: u64) -> Outcome {
        match command {
            ScreenCommand::Show { view, by, minutes, priority, .. } => {
                if !config.views.contains_key(view) {
                    return Outcome::Refused(format!("unknown view {:?}", view));
                }
                let mine = self.owner.as_deref() == Some(by.as_str());
                if !mine && !self.available_to(*priority, now) {
                    return Outcome::Refused(format!(
                        "held by {} until {}",
                        self.owner.as_deref().unwrap_or("?"),
                        self.until.unwrap_or(0)
                    ));
                }
                let minutes = minutes.unwrap_or(config.default_minutes).clamp(1, MAX_MINUTES);
                self.showing = view.clone();
                self.owner = Some(by.clone());
                self.priority = *priority;
                self.until = Some(now + minutes * 60);
                self.last_used = now;
                Outcome::Accepted
            }
            ScreenCommand::Extend { by, minutes, .. } => {
                if self.owner.as_deref() != Some(by.as_str()) || self.is_free(now) {
                    return Outcome::Refused("not held by you".to_string());
                }
                self.until = Some(now + (*minutes).clamp(1, MAX_MINUTES) * 60);
                Outcome::Accepted
            }
            ScreenCommand::Release { by, .. } => {
                if self.owner.as_deref() != Some(by.as_str()) {
                    return Outcome::Refused("not held by you".to_string());
                }
                self.go_home(config, now);
                Outcome::Accepted
            }
        }
    }

    /// If the claim has run out, return to the home view. Answers whether it did.
    pub fn expire(&mut self, config: &DisplayConfig, now: u64) -> bool {
        if self.owner.is_some() && self.is_free(now) {
            self.go_home(config, now);
            return true;
        }
        false
    }

    fn go_home(&mut self, config: &DisplayConfig, now: u64) {
        self.showing = config.home.clone();
        self.owner = None;
        self.priority = Priority::Routine;
        self.until = None;
        self.last_used = now;
    }

    /// One line an agent can read cheaply.
    pub fn summary(&self, now: u64) -> String {
        let status = if self.health != "ok" || now.saturating_sub(self.seen) > STALE_SECS {
            "OFFLINE".to_string()
        } else if self.is_free(now) {
            "free".to_string()
        } else {
            let left = self.until.unwrap_or(now).saturating_sub(now);
            format!(
                "held by {} ({}m{} left{})",
                self.owner.as_deref().unwrap_or("?"),
                left / 60,
                left % 60,
                if self.priority == Priority::Alarm { ", ALARM" } else { "" }
            )
        };
        let idle = if self.last_used == 0 { "never used".to_string() } else { format!("last used {}s ago", now.saturating_sub(self.last_used)) };
        format!("{}  showing {}  {}  {}", self.screen, self.showing, status, idle)
    }
}

/// Screens under `site` (a `site`, `site/room` or full screen prefix) that a
/// claim at `priority` could take, least recently used first.
pub fn candidates<'a>(states: &'a [ScreenState], site: &str, priority: Priority, now: u64) -> Vec<&'a ScreenState> {
    let mut found: Vec<&ScreenState> = states
        .iter()
        .filter(|s| site.is_empty() || s.screen == site || s.screen.starts_with(&format!("{}/", site)))
        .filter(|s| s.health == "ok" && now.saturating_sub(s.seen) <= STALE_SECS)
        .filter(|s| s.available_to(priority, now))
        .collect();
    // Free screens before ones a higher priority would take over, then oldest use.
    found.sort_by_key(|s| (!s.is_free(now), s.last_used));
    found
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---- The screen side ------------------------------------------------------

/// Run this Tinker as a display: show the home view, publish the state,
/// answer commands. Views open in the active tab through `command_tx`.
pub fn spawn_screen(
    config: DisplayConfig,
    broker: String,
    command_tx: broadcast::Sender<BrowserCommand>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if let Err(e) = run_screen(config, &broker, command_tx).await {
            warn!("Display stopped: {}", e);
        }
    })
}

async fn run_screen(
    config: DisplayConfig,
    broker: &str,
    command_tx: broadcast::Sender<BrowserCommand>,
) -> Result<(), String> {
    let base = screen_topic_base(&config.screen).ok_or("bad screen id")?;
    let (state_topic, cmd_topic, event_topic) = (format!("{}/state", base), format!("{}/cmd", base), format!("{}/event", base));
    let (host, port) = parse_broker(broker)?;

    let mut state = ScreenState::new(&config, now_secs());
    let mut options = MqttOptions::new(format!("tinker-display-{}", config.screen.replace('/', "-")), host, port);
    options.set_keep_alive(Duration::from_secs(20));
    let mut offline = state.clone();
    offline.health = "offline".to_string();
    options.set_last_will(LastWill::new(
        state_topic.clone(),
        serde_json::to_vec(&offline).unwrap_or_default(),
        QoS::AtLeastOnce,
        true,
    ));
    let (client, mut eventloop) = AsyncClient::new(options, 20);

    let show = |view: &str| {
        if let Some(url) = config.views.get(view) {
            let _ = command_tx.send(BrowserCommand::Navigate { url: url.clone() });
        }
    };
    show(&state.showing);
    info!("Display {} on {} (home: {})", config.screen, broker_label(broker), config.home);

    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut last_beat = 0u64;
    loop {
        tokio::select! {
            event = eventloop.poll() => match event {
                Ok(Event::Incoming(Packet::ConnAck(_))) => {
                    info!("Display connected to {}", broker_label(broker));
                    let _ = client.subscribe(cmd_topic.clone(), QoS::AtLeastOnce).await;
                    state.seen = now_secs();
                    publish_state(&client, &state_topic, &state).await;
                    last_beat = state.seen;
                }
                Ok(Event::Incoming(Packet::Publish(message))) if message.topic == cmd_topic => {
                    let now = now_secs();
                    let reply = match serde_json::from_slice::<ScreenCommand>(&message.payload) {
                        Ok(command) => {
                            let before = state.showing.clone();
                            let outcome = state.apply(&command, &config, now);
                            if outcome == Outcome::Accepted && state.showing != before {
                                show(&state.showing);
                            }
                            // The op and outcome only: a refusal quotes the view and holder sent.
                            info!(
                                "Display {}: {} {} (showing {})",
                                config.screen,
                                command.op(),
                                if outcome == Outcome::Accepted { "accepted" } else { "refused" },
                                state.showing
                            );
                            json!({
                                "request": command.request(),
                                "by": command.by(),
                                "screen": config.screen,
                                "accepted": outcome == Outcome::Accepted,
                                "reason": match &outcome { Outcome::Refused(why) => Some(why.clone()), Outcome::Accepted => None },
                            })
                        }
                        Err(e) => json!({ "screen": config.screen, "accepted": false, "reason": format!("bad command: {}", e) }),
                    };
                    let _ = client.publish(event_topic.clone(), QoS::AtLeastOnce, false, reply.to_string()).await;
                    state.seen = now;
                    publish_state(&client, &state_topic, &state).await;
                    last_beat = now;
                }
                Ok(_) => {}
                Err(e) => {
                    // rumqttc reconnects on the next poll; don't spin.
                    debug!("Display connection: {}", e);
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            },
            _ = tick.tick() => {
                let now = now_secs();
                if state.expire(&config, now) {
                    show(&state.showing);
                    state.seen = now;
                    publish_state(&client, &state_topic, &state).await;
                    last_beat = now;
                } else if now.saturating_sub(last_beat) >= HEARTBEAT_SECS {
                    state.seen = now;
                    publish_state(&client, &state_topic, &state).await;
                    last_beat = now;
                }
            }
        }
    }
}

async fn publish_state(client: &AsyncClient, topic: &str, state: &ScreenState) {
    if let Ok(payload) = serde_json::to_vec(state) {
        let _ = client.publish(topic.to_string(), QoS::AtLeastOnce, true, payload).await;
    }
}

// ---- The agent side -------------------------------------------------------

/// A broker connection that keeps every screen's latest state and sends
/// commands. Used by `tinker ctl` and the MCP display tools.
#[derive(Clone)]
pub struct DisplayClient {
    client: AsyncClient,
    states: Arc<Mutex<BTreeMap<String, ScreenState>>>,
    events: broadcast::Sender<Value>,
}

impl DisplayClient {
    pub async fn connect(broker: &str, client_id: &str) -> Result<Self, String> {
        let (host, port) = parse_broker(broker)?;
        let mut options = MqttOptions::new(client_id, host, port);
        options.set_keep_alive(Duration::from_secs(20));
        let (client, mut eventloop) = AsyncClient::new(options, 20);
        let states: Arc<Mutex<BTreeMap<String, ScreenState>>> = Arc::default();
        let (events, _) = broadcast::channel(64);
        let (connected_tx, connected_rx) = tokio::sync::oneshot::channel::<Result<(), String>>();

        let (task_states, task_events, task_client) = (states.clone(), events.clone(), client.clone());
        let task_broker = broker_label(broker).to_string();
        tokio::spawn(async move {
            let mut connected = Some(connected_tx);
            loop {
                match eventloop.poll().await {
                    Ok(Event::Incoming(Packet::ConnAck(_))) => {
                        let _ = task_client.subscribe(format!("{}/#", TOPIC_ROOT), QoS::AtLeastOnce).await;
                        if let Some(tx) = connected.take() {
                            let _ = tx.send(Ok(()));
                        }
                    }
                    Ok(Event::Incoming(Packet::Publish(message))) => {
                        if message.topic.ends_with("/state") {
                            if let Ok(state) = serde_json::from_slice::<ScreenState>(&message.payload) {
                                if let Ok(mut states) = task_states.lock() {
                                    states.insert(state.screen.clone(), state);
                                }
                            }
                        } else if message.topic.ends_with("/event") {
                            if let Ok(event) = serde_json::from_slice::<Value>(&message.payload) {
                                let _ = task_events.send(event);
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        if let Some(tx) = connected.take() {
                            let _ = tx.send(Err(format!("can't reach the broker at {}: {}", task_broker, e)));
                            return;
                        }
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                }
            }
        });

        match tokio::time::timeout(Duration::from_secs(5), connected_rx).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(e))) => return Err(e),
            _ => return Err(format!("no answer from the broker at {}", broker_label(broker))),
        }
        let this = Self { client, states, events };
        this.settle().await;
        Ok(this)
    }

    /// Wait for the retained states to arrive: until none has come for 300ms
    /// (2s at most).
    async fn settle(&self) {
        let start = std::time::Instant::now();
        let mut count = usize::MAX;
        let mut quiet_since = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(2) {
            let now = self.states.lock().map(|s| s.len()).unwrap_or(0);
            if now != count {
                count = now;
                quiet_since = std::time::Instant::now();
            } else if quiet_since.elapsed() >= Duration::from_millis(300) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub fn screens(&self) -> Vec<ScreenState> {
        self.states.lock().map(|s| s.values().cloned().collect()).unwrap_or_default()
    }

    /// Send `command` to `screen` and wait (3s) for its answer.
    pub async fn command(&self, screen: &str, mut command: ScreenCommand) -> Result<Value, String> {
        let base = screen_topic_base(screen).ok_or_else(|| format!("no such screen {:?}", screen))?;
        let request = format!("{:x}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
        match &mut command {
            ScreenCommand::Show { request: r, .. } | ScreenCommand::Extend { request: r, .. } | ScreenCommand::Release { request: r, .. } => {
                *r = Some(request.clone())
            }
        }
        let mut events = self.events.subscribe();
        let payload = serde_json::to_vec(&command).map_err(|e| e.to_string())?;
        self.client
            .publish(format!("{}/cmd", base), QoS::AtLeastOnce, false, payload)
            .await
            .map_err(|e| e.to_string())?;
        let wait = async {
            loop {
                match events.recv().await {
                    Ok(event) if event["request"] == json!(request) => return Ok(event),
                    Ok(_) => continue,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(e) => return Err(e.to_string()),
                }
            }
        };
        match tokio::time::timeout(Duration::from_secs(3), wait).await {
            Ok(result) => result,
            Err(_) => Err(format!("{} didn't answer in 3s", screen)),
        }
    }

    /// Show `view` on the least recently used screen under `site` that will
    /// take it (or on `screen`, if given). Answers the screen used.
    pub async fn show(
        &self,
        site: &str,
        screen: Option<&str>,
        view: &str,
        minutes: Option<u64>,
        priority: Priority,
        by: &str,
    ) -> Result<String, String> {
        let now = now_secs();
        let all = self.screens();
        let order: Vec<String> = match screen {
            Some(screen) => vec![screen.to_string()],
            None => candidates(&all, site, priority, now)
                .into_iter()
                .filter(|s| s.views.iter().any(|v| v == view))
                .map(|s| s.screen.clone())
                .collect(),
        };
        if order.is_empty() {
            return Err(format!(
                "no screen under {:?} can show {:?} right now ({} known)",
                if site.is_empty() { "*" } else { site },
                view,
                all.len()
            ));
        }
        let mut refusals = Vec::new();
        for screen in order {
            let command = ScreenCommand::Show {
                view: view.to_string(),
                by: by.to_string(),
                minutes,
                priority,
                request: None,
            };
            match self.command(&screen, command).await {
                Ok(event) if event["accepted"] == true => return Ok(screen),
                Ok(event) => refusals.push(format!("{}: {}", screen, event["reason"].as_str().unwrap_or("refused"))),
                Err(e) => refusals.push(format!("{}: {}", screen, e)),
            }
        }
        Err(format!("every screen refused: {}", refusals.join("; ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> DisplayConfig {
        serde_json::from_value(json!({
            "screen": "boston/freezer-room/wall-1",
            "home": "overview",
            "views": { "overview": "https://example.com/", "freezer/F-12/chart": "https://example.com/f12" }
        }))
        .unwrap()
    }

    fn show(view: &str, by: &str, priority: Priority) -> ScreenCommand {
        ScreenCommand::Show { view: view.into(), by: by.into(), minutes: Some(5), priority, request: None }
    }

    #[test]
    fn a_claim_holds_the_screen_then_expires_home() {
        let config = config();
        let mut screen = ScreenState::new(&config, 1000);
        assert_eq!(screen.apply(&show("freezer/F-12/chart", "agent-a", Priority::Routine), &config, 1000), Outcome::Accepted);
        assert_eq!(screen.showing, "freezer/F-12/chart");
        assert!(matches!(screen.apply(&show("overview", "agent-b", Priority::Routine), &config, 1100), Outcome::Refused(_)));
        assert!(!screen.expire(&config, 1299));
        assert!(screen.expire(&config, 1300), "5 minutes later it's free again");
        assert_eq!((screen.showing.as_str(), screen.owner.as_deref()), ("overview", None));
        assert_eq!(screen.last_used, 1300);
    }

    #[test]
    fn an_alarm_takes_a_routine_screen_but_not_the_reverse() {
        let config = config();
        let mut screen = ScreenState::new(&config, 0);
        screen.apply(&show("overview", "routine-agent", Priority::Routine), &config, 10);
        assert_eq!(screen.apply(&show("freezer/F-12/chart", "alarm-agent", Priority::Alarm), &config, 20), Outcome::Accepted);
        assert_eq!(screen.owner.as_deref(), Some("alarm-agent"));
        assert!(matches!(screen.apply(&show("overview", "routine-agent", Priority::Routine), &config, 30), Outcome::Refused(_)));
    }

    #[test]
    fn only_the_holder_extends_or_releases_and_views_must_be_known() {
        let config = config();
        let mut screen = ScreenState::new(&config, 0);
        assert!(matches!(screen.apply(&show("https://evil.example/", "a", Priority::Routine), &config, 0), Outcome::Refused(_)));
        screen.apply(&show("freezer/F-12/chart", "a", Priority::Routine), &config, 0);
        let release_b = ScreenCommand::Release { by: "b".into(), request: None };
        assert!(matches!(screen.apply(&release_b, &config, 10), Outcome::Refused(_)));
        let extend = ScreenCommand::Extend { by: "a".into(), minutes: 10, request: None };
        assert_eq!(screen.apply(&extend, &config, 10), Outcome::Accepted);
        assert_eq!(screen.until, Some(610));
        let release_a = ScreenCommand::Release { by: "a".into(), request: None };
        assert_eq!(screen.apply(&release_a, &config, 20), Outcome::Accepted);
        assert!(screen.owner.is_none());
    }

    #[test]
    fn candidates_are_free_screens_least_recently_used_first() {
        let config = config();
        let screen = |name: &str, last_used: u64, owner: Option<&str>, seen: u64| {
            let mut s = ScreenState::new(&config, seen);
            s.screen = name.into();
            s.last_used = last_used;
            if let Some(owner) = owner {
                s.owner = Some(owner.into());
                s.until = Some(10_000);
            }
            s
        };
        let states = vec![
            screen("boston/lab/a", 500, None, 1000),
            screen("boston/lab/b", 100, None, 1000),
            screen("boston/lab/c", 50, Some("busy"), 1000),
            screen("boston/lab/d", 10, None, 800), // stale: last heartbeat 200s ago
            screen("denver/lab/a", 1, None, 1000),
        ];
        let names: Vec<&str> = candidates(&states, "boston", Priority::Routine, 1000).iter().map(|s| s.screen.as_str()).collect();
        assert_eq!(names, vec!["boston/lab/b", "boston/lab/a"]);
        let alarm: Vec<&str> = candidates(&states, "boston", Priority::Alarm, 1000).iter().map(|s| s.screen.as_str()).collect();
        assert_eq!(alarm, vec!["boston/lab/b", "boston/lab/a", "boston/lab/c"], "an alarm can take the busy one, last");
    }

    #[test]
    fn screen_ids_and_brokers_parse() {
        assert_eq!(screen_topic_base("boston/freezer-room/wall-1").as_deref(), Some("tinker/display/boston/freezer-room/wall-1"));
        for bad in ["boston/wall", "a/b/c/d", "a/+/c", "a/#/c", "a//c"] {
            assert!(screen_topic_base(bad).is_none(), "{}", bad);
        }
        assert_eq!(parse_broker("mqtt://10.0.0.5:4140").unwrap(), ("10.0.0.5".to_string(), 4140));
        assert_eq!(parse_broker("broker.local").unwrap(), ("broker.local".to_string(), 1883));
        assert!(parse_broker("mqtt://:4140").is_err());
    }

    #[test]
    fn broker_errors_and_labels_show_no_user_or_password() {
        let why = parse_broker("mqtt://user:s3cret@broker.local").unwrap_err();
        assert!(why.contains("broker.local") && !why.contains("s3cret") && !why.contains("user"), "{why}");
        let why = parse_broker("mqtt://user:s3cret@").unwrap_err();
        assert!(!why.contains("s3cret"), "{why}");
        assert_eq!(broker_label("mqtt://u:p@h:1883/x?t=1"), "h:1883");
        assert_eq!(broker_label("u:p@h:1883"), "h:1883");
        assert_eq!(broker_label("tcp://h:1"), "h:1");
        assert_eq!(broker_label("broker.local"), "broker.local");
        // A password with a raw `/`, `?` or `#` in it.
        assert_eq!(broker_label("mqtt://u:p#w@h:1883"), "h:1883");
        assert_eq!(broker_label("mqtt://u:p/w@h:1"), "h:1");
        assert_eq!(broker_label("mqtt://u:p?w@h"), "h");
        for url in ["mqtt://dan:hunter2#x@127.0.0.1:1", "mqtt://dan:hunter2?x@h", "mqtt://dan:hunter2/x@h:1883"] {
            if let Err(why) = parse_broker(url) {
                assert!(!why.contains("hunter2") && !why.contains("dan"), "{why}");
            }
        }
        let why = parse_broker("mqtt://dan:hunter2?x@h").unwrap_err();
        assert!(why.contains("broker URL h:"), "{why}");
    }

    #[test]
    fn a_command_logs_as_its_op() {
        let command = show("https://x.test/?token=s3cret", "agent-a", Priority::Routine);
        assert_eq!(command.op(), "show");
        assert_eq!(ScreenCommand::Extend { by: "a".into(), minutes: 5, request: None }.op(), "extend");
        assert_eq!(ScreenCommand::Release { by: "a".into(), request: None }.op(), "release");
    }

    #[test]
    fn config_needs_a_known_home_view() {
        let mut bad = config();
        bad.home = "missing".into();
        assert!(bad.validate().is_err());
        assert!(config().validate().is_ok());
    }
}
