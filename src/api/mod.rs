//! HTTP and WebSocket API server for browser control

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use axum::{
    extract::{ws::{WebSocket, WebSocketUpgrade}, Path, Query, Request, State},
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Router,
    Json,
};
use axum::extract::ws::Message;
use futures_util::{sink::SinkExt, stream::StreamExt};
use serde::{Deserialize, Serialize};
use tracing::{info, debug, error};
use tokio::sync::{broadcast, oneshot};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::browser::{performance_view, DOMInspector, PerformanceView, WaitCondition};
use crate::event::{BrowserEvent, BrowserCommand};

/// Map of in-flight JavaScript execution requests, keyed by request id and
/// shared with the browser engine, which resolves them when the page replies.
pub type JsPending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<String, String>>>>>;

#[derive(Clone)]
pub struct ApiState {
    command_tx: broadcast::Sender<BrowserCommand>,
    event_rx: Arc<Mutex<broadcast::Receiver<BrowserEvent>>>,
    pending_js: JsPending,
    next_js_id: Arc<AtomicU64>,
    /// Console, network and playback reads come from what the engine has
    /// collected; the MCP tools already know how to read it.
    mcp: crate::mcp::McpServer,
}

#[derive(Serialize, Deserialize)]
pub struct NavigateRequest {
    url: String,
}

#[derive(Serialize, Deserialize)]
pub struct CreateTabRequest {
    url: String,
    /// The cookie jar to open it in (a `--profile` name, or "temp" for a new
    /// throwaway one); none, the window's.
    #[serde(default)]
    jar: Option<String>,
    /// A cookie fixture to load into the jar before the page opens.
    #[serde(default)]
    seed: Option<String>,
    /// "new", or a window's number; none, the focused window.
    #[serde(default)]
    window: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct TabActionRequest {
    id: usize,
}

#[derive(Serialize, Deserialize)]
pub struct ScreenshotRequest {
    options: Option<serde_json::Value>,
}

#[derive(Serialize, Deserialize)]
pub struct BaselineRequest {
    test_name: String,
    options: Option<serde_json::Value>,
}

#[derive(Serialize, Deserialize)]
pub struct VisualTestRequest {
    test_name: String,
    /// How different one pixel must be to count as changed (0-1); none, 0.1.
    tolerance: Option<f64>,
    options: Option<serde_json::Value>,
    /// Percent of pixels allowed to change before the test fails; none, 0.5.
    #[serde(default)]
    max: Option<f64>,
}

#[derive(Serialize, Deserialize)]
pub struct ElementSelectorRequest {
    selector: serde_json::Value,
}

#[derive(Serialize, Deserialize)]
pub struct InteractionRequest {
    selector: serde_json::Value,
    interaction: serde_json::Value,
}

#[derive(Serialize, Deserialize)]
pub struct HighlightRequest {
    selector: serde_json::Value,
    color: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct WaitConditionRequest {
    condition: serde_json::Value,
}

#[derive(Serialize, Deserialize)]
pub struct JavaScriptRequest {
    script: String,
    /// Run in Tinker's chrome (toolbar, tab strip) instead of the page.
    #[serde(default)]
    chrome: bool,
}

#[derive(Serialize, Deserialize)]
pub struct NetworkFilterRequest {
    filter: serde_json::Value,
}

#[derive(Serialize, Deserialize)]
pub struct JSProfilingRequest {
    script_url: String,
}

#[derive(Serialize, Deserialize)]
pub struct PerformanceMarkerRequest {
    name: String,
    metadata: Option<HashMap<String, String>>,
}

#[derive(Serialize, Deserialize)]
pub struct PerformanceMeasureRequest {
    name: String,
    start_mark: String,
    end_mark: String,
}

// Console monitoring request types
#[derive(Serialize, Deserialize)]
pub struct GetConsoleLogsRequest {
    level: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct SetConsoleFilterRequest {
    level: Option<String>,
}

// Recording/Replay request types
#[derive(Serialize, Deserialize)]
pub struct StartRecordingRequest {
    name: String,
    start_url: String,
}

#[derive(Serialize, Deserialize)]
pub struct SaveRecordingRequest {
    path: String,
}

#[derive(Serialize, Deserialize)]
pub struct LoadRecordingRequest {
    path: String,
}

#[derive(Serialize, Deserialize)]
pub struct AddAssertionRequest {
    expected_state: serde_json::Value,
    description: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct EnableSnapshotsRequest {
    interval_ms: u64,
}

#[derive(Serialize, Deserialize)]
pub struct SeekPlaybackRequest {
    timestamp_ms: u64,
}

#[derive(Serialize, Deserialize)]
pub struct SetPlaybackSpeedRequest {
    speed: f32,
}

#[derive(Serialize, Deserialize)]
pub struct SetPlaybackLoopRequest {
    enable: bool,
}

#[derive(Serialize, Deserialize)]
pub struct ApiResponse<T> {
    success: bool,
    data: Option<T>,
    error: Option<String>,
}

impl<T> ApiResponse<T> {
    fn success(data: T) -> Self {
        Self {
            success: true,
            data: Some(data),
            error: None,
        }
    }

    fn error(error: String) -> Self {
        Self {
            success: false,
            data: None,
            error: Some(error),
        }
    }
}

/// Only local tools may drive the browser, which is signed in to Dan's
/// accounts. Refuse a Host that isn't loopback (a DNS-rebinding page sends its
/// own domain) and any request carrying an Origin header: browsers attach one
/// to every cross-origin request and WebSocket, while `tinker ctl`, MCP clients
/// and curl send none.
async fn local_callers_only(request: Request, next: Next) -> Response {
    let host = request.headers().get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("");
    let loopback = is_loopback_host(host);
    if !loopback || request.headers().contains_key(header::ORIGIN) {
        // Which check refused it, not the headers: they name the page that tried (its origin,
        // or under DNS rebinding its own domain).
        debug!("Refused API request: {}", if loopback { "it carries an Origin header" } else { "its Host isn't loopback" });
        return (StatusCode::FORBIDDEN, "Tinker's API only answers local tools\n").into_response();
    }
    next.run(request).await
}

fn is_loopback_host(host: &str) -> bool {
    let name = match host.rsplit_once(':') {
        Some((name, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => host,
    };
    matches!(name, "127.0.0.1" | "localhost" | "[::1]")
}

/// Every route, MCP included, behind the local-callers guard. Built apart
/// from serving so a test can construct it: axum rejects a bad path or a
/// duplicate route only when the router is built.
fn router(state: ApiState) -> Router {
    Router::new()
        // MCP over streamable HTTP (rmcp): `claude mcp add --transport http
        // tinker http://127.0.0.1:3003/mcp`.
        .nest_service("/mcp", state.mcp.clone().http_service())
        // Health check
        .route("/health", get(health_check))
        
        // Browser control endpoints
        .route("/api/navigate", post(navigate))
        .route("/api/back", post(go_back))
        .route("/api/forward", post(go_forward))
        .route("/api/reload", post(reload))
        .route("/api/tabs", get(list_tabs).post(create_tab))
        .route("/api/windows", get(list_windows))
        // Split view: {count: 2|3, rows}, {tabs: [ids], rows} or {off: true}.
        .route("/api/split", post(split_view))
        // Mirror mode: GET reports, POST {on: true|false} sets.
        .route("/api/mirror", get(mirror_status).post(mirror_set))
        .route("/api/compare", get(compare_status).post(compare_post))
        .route("/api/compare/runs", get(compare_runs))
        .route("/api/tabs/{id}", axum::routing::delete(close_tab))
        .route("/api/tabs/{id}/activate", post(activate_tab))
        .route("/api/tabs/{id}/move", post(move_tab))
        .route("/api/keys", get(list_keys))
        // Cookies and site data: GET lists (?domain=, ?search=), POST runs
        // any operation ({"op": "sign_out", "domain": "google.com"}).
        .route("/api/cookies", get(list_cookies).post(cookie_operation))
        // Quit the way Cmd+Q does (tabs saved, cookie rules swept).
        .route("/api/quit", post(quit))
        
        // Visual testing endpoints
        .route("/api/screenshot", post(take_screenshot))
        .route("/api/visual/baseline", post(create_baseline))
        .route("/api/visual/test", post(run_visual_test))
        
        // DOM inspection endpoints
        .route("/api/element/find", post(find_element))
        .route("/api/element/interact", post(interact_element))
        .route("/api/element/highlight", post(highlight_element))
        .route("/api/element/wait", post(wait_for_condition))
        .route("/api/page/info", get(get_page_info))
        .route("/api/javascript/execute", post(execute_javascript))
        
        // Network monitoring endpoints
        .route("/api/network/start", post(start_network_monitoring))
        .route("/api/network/stop", post(stop_network_monitoring))
        .route("/api/network/stats", get(get_network_stats))
        .route("/api/network/export", get(export_network_har))
        .route("/api/network/filter", post(add_network_filter))
        .route("/api/network/clear-filters", post(clear_network_filters))

        // Performance monitoring endpoints
        .route("/api/performance/start", post(start_performance_monitoring))
        .route("/api/performance/stop", post(stop_performance_monitoring))
        .route("/api/performance/metrics", get(collect_performance_metrics))
        .route("/api/performance/core-web-vitals", get(get_core_web_vitals))
        .route("/api/performance/memory", get(get_memory_metrics))
        .route("/api/performance/summary", get(get_performance_summary))
        .route("/api/performance/profiling/start", post(start_js_profiling))
        .route("/api/performance/profiling/stop", post(stop_js_profiling))
        .route("/api/performance/marker", post(add_performance_marker))
        .route("/api/performance/measure", post(add_performance_measure))

        // Console monitoring endpoints
        .route("/api/console/start", post(start_console_monitoring))
        .route("/api/console/stop", post(stop_console_monitoring))
        .route("/api/console/logs", get(get_console_logs))
        .route("/api/console/clear", post(clear_console_logs))
        .route("/api/console/filter", post(set_console_filter))

        // Recording/Replay endpoints
        .route("/api/recording/start", post(start_recording))
        .route("/api/recording/stop", post(stop_recording))
        .route("/api/recording/pause", post(pause_recording))
        .route("/api/recording/resume", post(resume_recording))
        .route("/api/recording/save", post(save_recording))
        .route("/api/recording/load", post(load_recording))
        .route("/api/recording/assertion", post(add_recording_assertion))
        .route("/api/recording/snapshots", post(enable_recording_snapshots))
        .route("/api/playback/start", post(start_playback))
        .route("/api/playback/stop", post(stop_playback))
        .route("/api/playback/pause", post(pause_playback))
        .route("/api/playback/resume", post(resume_playback))
        .route("/api/playback/seek", post(seek_playback))
        .route("/api/playback/step/forward", post(step_forward))
        .route("/api/playback/step/backward", post(step_backward))
        .route("/api/playback/speed", post(set_playback_speed))
        .route("/api/playback/loop", post(set_playback_loop))
        .route("/api/playback/state", get(get_playback_state))

        // WebSocket endpoint for real-time control
        .route("/ws", get(websocket_handler))

        // Static info endpoints
        .route("/api/info", get(browser_info))

        .with_state(state)
        .layer(middleware::from_fn(local_callers_only))
}

pub async fn start_api_server(
    command_tx: broadcast::Sender<BrowserCommand>,
    event_rx: broadcast::Receiver<BrowserEvent>,
    pending_js: JsPending,
    next_js_id: Arc<AtomicU64>,
    mcp: crate::mcp::McpServer,
    port: u16,
) -> Result<(), Box<dyn std::error::Error>> {
    let state = ApiState {
        command_tx,
        event_rx: Arc::new(Mutex::new(event_rx)),
        pending_js,
        next_js_id,
        mcp,
    };

    let app = router(state);

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    info!("🚀 Tinker API server listening on http://{}", addr);
    info!("🔌 WebSocket endpoint: ws://{}/ws", addr);

    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;

    Ok(())
}

/// Which Tinker this is, for /health: its profile (`--profile NAME`,
/// "default" or "ephemeral"). Set once at startup.
static PROFILE_LABEL: std::sync::OnceLock<String> = std::sync::OnceLock::new();

pub fn set_profile_label(label: String) {
    let _ = PROFILE_LABEL.set(label);
}

async fn health_check() -> Json<ApiResponse<serde_json::Value>> {
    Json(ApiResponse::success(serde_json::json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "name": "Tinker Browser API",
        // `tinker ctl start` and `restart` report and reuse these.
        "pid": std::process::id(),
        "profile": PROFILE_LABEL.get().map(String::as_str).unwrap_or("default"),
    })))
}

async fn browser_info() -> Json<ApiResponse<serde_json::Value>> {
    Json(ApiResponse::success(serde_json::json!({
        "name": "Tinker",
        "version": env!("CARGO_PKG_VERSION"),
        "engine": "WebView",
        "capabilities": [
            "navigation",
            "tab_management", 
            "event_streaming",
            "mqtt_integration",
            "recording_replay",
            "screenshot_capture",
            "visual_testing",
            "baseline_comparison",
            "dom_inspection",
            "element_interaction",
            "javascript_injection",
            "wait_conditions",
            "network_monitoring",
            "network_analysis",
            "har_export",
            "performance_monitoring",
            "core_web_vitals",
            "memory_profiling",
            "javascript_profiling",
            "performance_markers",
            "resource_timing"
        ],
        "endpoints": {
            "navigate": "POST /api/navigate",
            "back": "POST /api/back",
            "forward": "POST /api/forward",
            "reload": "POST /api/reload",
            "list_tabs": "GET /api/tabs",
            "list_keys": "GET /api/keys",
            "list_cookies": "GET /api/cookies?domain=",
            "quit": "POST /api/quit",
            "cookies": "POST /api/cookies {op: list|set|delete|clear|sign_out|wipe|export|import|sites|rules|set_rule|remove_rule|set_default|sweep}",
            "create_tab": "POST /api/tabs",
            "close_tab": "DELETE /api/tabs/{id}",
            "activate_tab": "POST /api/tabs/{id}/activate",
            "move_tab": "POST /api/tabs/{id}/move",
            "list_windows": "GET /api/windows",
            "export_har": "GET /api/network/export (?raw=1: the HAR document itself)",
            "split": "POST /api/split {count: 2|3, rows} | {tabs: [ids]} | {off: true}",
            "mirror": "GET /api/mirror | POST /api/mirror {on: true|false}",
            "compare": "GET /api/compare | POST /api/compare {op: start|checkpoint|stop|status|list|report|open|replay}",
            "compare_runs": "GET /api/compare/runs?limit=",
            "screenshot": "POST /api/screenshot",
            "create_baseline": "POST /api/visual/baseline",
            "run_visual_test": "POST /api/visual/test",
            "find_element": "POST /api/element/find",
            "interact_element": "POST /api/element/interact",
            "highlight_element": "POST /api/element/highlight",
            "wait_condition": "POST /api/element/wait",
            "page_info": "GET /api/page/info",
            "execute_javascript": "POST /api/javascript/execute",
            "start_network_monitoring": "POST /api/network/start",
            "stop_network_monitoring": "POST /api/network/stop",
            "get_network_stats": "GET /api/network/stats",
            "export_network_har": "GET /api/network/export",
            "add_network_filter": "POST /api/network/filter",
            "clear_network_filters": "POST /api/network/clear-filters",
            "start_performance_monitoring": "POST /api/performance/start",
            "stop_performance_monitoring": "POST /api/performance/stop",
            "collect_performance_metrics": "GET /api/performance/metrics",
            "get_core_web_vitals": "GET /api/performance/core-web-vitals",
            "get_memory_metrics": "GET /api/performance/memory",
            "get_performance_summary": "GET /api/performance/summary",
            "start_js_profiling": "POST /api/performance/profiling/start",
            "stop_js_profiling": "POST /api/performance/profiling/stop",
            "add_performance_marker": "POST /api/performance/marker",
            "add_performance_measure": "POST /api/performance/measure",
            "websocket": "WS /ws"
        }
    })))
}

async fn navigate(
    State(state): State<ApiState>,
    Json(request): Json<NavigateRequest>,
) -> Json<ApiResponse<String>> {
    debug!("API: Navigate to {}", request.url);
    
    let command = BrowserCommand::Navigate { url: request.url.clone() };
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success(format!("Navigating to {}", request.url))),
        Err(e) => Json(ApiResponse::error(format!("Failed to send navigate command: {}", e))),
    }
}

/// Queue a command that has no result to wait for.
fn queue(state: &ApiState, command: BrowserCommand, done: &str) -> Json<ApiResponse<String>> {
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success(done.to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to send command: {}", e))),
    }
}

/// The active tab's own history: these step through the pages it has shown.
async fn go_back(State(state): State<ApiState>) -> Json<ApiResponse<String>> {
    queue(&state, BrowserCommand::GoBack, "Going back")
}

async fn go_forward(State(state): State<ApiState>) -> Json<ApiResponse<String>> {
    queue(&state, BrowserCommand::GoForward, "Going forward")
}

async fn reload(State(state): State<ApiState>) -> Json<ApiResponse<String>> {
    queue(&state, BrowserCommand::Reload, "Reloading")
}

/// Open tabs in display order: `[{id, url, title, active}]` as a JSON string.
async fn list_tabs(
    State(state): State<ApiState>,
) -> Json<ApiResponse<String>> {
    debug!("API: List tabs");
    await_js_result(&state, |id| BrowserCommand::ListTabs { id }).await
}

async fn list_windows(
    State(state): State<ApiState>,
) -> Json<ApiResponse<String>> {
    await_js_result(&state, |id| BrowserCommand::ListWindows { id }).await
}

/// Split the focused window's view (or end its split); answers the split.
async fn split_view(
    State(state): State<ApiState>,
    Json(request): Json<serde_json::Value>,
) -> Json<ApiResponse<String>> {
    debug!("API: split {}", request);
    match js_value(&state, |id| BrowserCommand::Split { id, request }).await {
        Ok(result) => Json(ApiResponse::success(result)),
        Err(e) => Json(ApiResponse::error(e.trim_start_matches("JavaScript error: ").to_string())),
    }
}

async fn mirror_status(State(state): State<ApiState>) -> Json<ApiResponse<String>> {
    mirror(&state, serde_json::json!({})).await
}

async fn mirror_set(
    State(state): State<ApiState>,
    Json(request): Json<serde_json::Value>,
) -> Json<ApiResponse<String>> {
    debug!("API: mirror {}", request);
    mirror(&state, request).await
}

async fn mirror(state: &ApiState, request: serde_json::Value) -> Json<ApiResponse<String>> {
    match js_value(state, |id| BrowserCommand::Mirror { id, request }).await {
        Ok(result) => Json(ApiResponse::success(result)),
        Err(e) => Json(ApiResponse::error(e.trim_start_matches("JavaScript error: ").to_string())),
    }
}

async fn compare_status(State(state): State<ApiState>) -> Json<ApiResponse<String>> {
    compare(&state, serde_json::json!({ "op": "status" })).await
}

async fn compare_post(
    State(state): State<ApiState>,
    Json(request): Json<serde_json::Value>,
) -> Json<ApiResponse<String>> {
    // The op only: a spec names pages and users.
    debug!("API: compare {}", request["op"].as_str().unwrap_or("status"));
    compare(&state, request).await
}

#[derive(Debug, Deserialize)]
struct CompareRunsQuery {
    limit: Option<u64>,
}

async fn compare_runs(
    State(state): State<ApiState>,
    Query(query): Query<CompareRunsQuery>,
) -> Json<ApiResponse<String>> {
    compare(&state, serde_json::json!({ "op": "list", "limit": query.limit.unwrap_or(10) })).await
}

async fn compare(state: &ApiState, request: serde_json::Value) -> Json<ApiResponse<String>> {
    match js_value(state, |id| BrowserCommand::Compare { id, request }).await {
        Ok(result) => Json(ApiResponse::success(result)),
        Err(e) => Json(ApiResponse::error(e.trim_start_matches("JavaScript error: ").to_string())),
    }
}

async fn list_keys(
    State(state): State<ApiState>,
) -> Json<ApiResponse<String>> {
    debug!("API: List keys");
    await_js_result(&state, |id| BrowserCommand::ListKeys { id }).await
}

#[derive(Debug, Deserialize)]
struct CookieListQuery {
    domain: Option<String>,
    search: Option<String>,
    name: Option<String>,
}

async fn quit(State(state): State<ApiState>) -> Json<ApiResponse<String>> {
    queue(&state, BrowserCommand::Quit, "Quitting")
}

async fn list_cookies(
    State(state): State<ApiState>,
    Query(query): Query<CookieListQuery>,
) -> Json<ApiResponse<String>> {
    let request = serde_json::json!({ "op": "list", "domain": query.domain, "search": query.search, "name": query.name });
    cookies(&state, request).await
}

async fn cookie_operation(
    State(state): State<ApiState>,
    Json(request): Json<serde_json::Value>,
) -> Json<ApiResponse<String>> {
    debug!("API: cookies {}", request["op"]);
    cookies(&state, request).await
}

/// A cookie operation's JSON answer, or why it failed.
async fn cookies(state: &ApiState, request: serde_json::Value) -> Json<ApiResponse<String>> {
    match js_value(state, |id| BrowserCommand::Cookies { id, request }).await {
        Ok(result) => Json(ApiResponse::success(result)),
        Err(e) => Json(ApiResponse::error(e.trim_start_matches("JavaScript error: ").to_string())),
    }
}

async fn create_tab(
    State(state): State<ApiState>,
    Json(request): Json<CreateTabRequest>,
) -> Json<ApiResponse<String>> {
    // The URL last: the log cuts a query, and what follows it, to the end of the line.
    debug!("API: Create tab in jar {:?} with URL {}", request.jar, request.url);

    // Checked here so the caller hears about a bad jar; the tab itself is
    // only queued.
    let jar = match request.jar.as_deref().map(crate::browser::cookies::check_jar).transpose() {
        Ok(jar) => jar,
        Err(e) => return Json(ApiResponse::error(e)),
    };
    if let Some(ref seed) = request.seed {
        if !crate::browser::cookies::valid_fixture_name(seed) {
            return Json(ApiResponse::error(format!("seed {:?}: a fixture name is letters, digits, '-', '_' or '.'", seed)));
        }
    }
    // Answered once the tab exists: its id, and its jar ("temp" comes back
    // as the throwaway jar it made, temp-N).
    let url = request.url.clone();
    let seed = request.seed.clone();
    let window = request.window.clone();
    match js_value(&state, move |id| BrowserCommand::CreateTab { url, jar, seed, window, reply: Some(id) }).await {
        Ok(tab) => Json(ApiResponse::success(tab)),
        Err(e) => Json(ApiResponse::error(e.trim_start_matches("JavaScript error: ").to_string())),
    }
}

async fn close_tab(
    State(state): State<ApiState>,
    Path(id): Path<usize>,
) -> Json<ApiResponse<String>> {
    debug!("API: Close tab {}", id);
    
    let command = BrowserCommand::CloseTab { id };
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success(format!("Closing tab {}", id))),
        Err(e) => Json(ApiResponse::error(format!("Failed to send close tab command: {}", e))),
    }
}

#[derive(Serialize, Deserialize)]
pub struct MoveTabRequest {
    /// "new", or a window's number.
    window: serde_json::Value,
}

/// Move a tab to another window, or a new one; its page moves live.
async fn move_tab(
    State(state): State<ApiState>,
    Path(id): Path<usize>,
    Json(request): Json<MoveTabRequest>,
) -> Json<ApiResponse<String>> {
    let window = match request.window {
        serde_json::Value::String(w) => w,
        serde_json::Value::Number(n) => n.to_string(),
        _ => return Json(ApiResponse::error("window: \"new\" or a window's number".to_string())),
    };
    match js_value(&state, move |reply| BrowserCommand::MoveTab { id, window, reply: Some(reply) }).await {
        Ok(moved) => Json(ApiResponse::success(moved)),
        Err(e) => Json(ApiResponse::error(e.trim_start_matches("JavaScript error: ").to_string())),
    }
}

async fn activate_tab(
    State(state): State<ApiState>,
    Path(id): Path<usize>,
) -> Json<ApiResponse<String>> {
    debug!("API: Activate tab {}", id);
    
    let command = BrowserCommand::SwitchTab { id };
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success(format!("Activating tab {}", id))),
        Err(e) => Json(ApiResponse::error(format!("Failed to send activate tab command: {}", e))),
    }
}

async fn websocket_handler(
    ws: WebSocketUpgrade,
    State(state): State<ApiState>,
) -> Response {
    ws.on_upgrade(|socket| handle_websocket(socket, state))
}

async fn handle_websocket(socket: WebSocket, state: ApiState) {
    info!("🔌 New WebSocket connection established");
    
    let (mut sender, mut receiver) = socket.split();
    let mut event_rx = state.event_rx.lock().unwrap().resubscribe();
    
    // Spawn task to forward browser events to WebSocket
    let sender_task = tokio::spawn(async move {
        loop {
            let event = match event_rx.recv().await {
                Ok(event) => event,
                // A client too slow for the stream misses what it fell behind on, not the
                // rest of the session.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };
            let message = serde_json::json!({
                "type": "event",
                "data": event
            });
            
            if let Err(e) = sender.send(Message::Text(message.to_string().into())).await {
                error!("Failed to send WebSocket message: {}", e);
                break;
            }
        }
    });
    
    // Handle incoming WebSocket commands
    let command_tx = state.command_tx.clone();
    let receiver_task = tokio::spawn(async move {
        while let Some(msg) = receiver.next().await {
            match msg {
                Ok(Message::Text(text)) => forward_ws_command(text.as_str(), &command_tx),
                Ok(Message::Close(_)) => {
                    info!("WebSocket connection closed");
                    break;
                }
                Err(e) => {
                    error!("WebSocket error: {}", e);
                    break;
                }
                _ => {}
            }
        }
    });
    
    // Wait for either task to complete
    tokio::select! {
        _ = sender_task => {},
        _ = receiver_task => {},
    }
    
    info!("🔌 WebSocket connection terminated");
}

/// A /ws client's message, as a command for the browser. Logged by kind and size: the text
/// carries scripts, typed text, cookie values and URLs.
fn forward_ws_command(text: &str, command_tx: &broadcast::Sender<BrowserCommand>) {
    match serde_json::from_str::<BrowserCommand>(text) {
        Ok(command) => {
            debug!("WebSocket command: {} ({} bytes)", command.kind(), text.len());
            if let Err(e) = command_tx.send(command) {
                error!("Failed to send command from WebSocket: {}", e);
            }
        }
        // Where it failed, not serde's message: that quotes the value it choked on.
        Err(e) => error!(
            "Invalid WebSocket command ({} bytes): {:?} error at line {} column {}",
            text.len(),
            e.classify(),
            e.line(),
            e.column()
        ),
    }
}

async fn take_screenshot(
    State(state): State<ApiState>,
    Json(request): Json<ScreenshotRequest>,
) -> Json<ApiResponse<String>> {
    debug!("API: Take screenshot");
    // `data` is a JSON-encoded ScreenshotResult (base64 image + dimensions).
    await_js_result(&state, |id| BrowserCommand::TakeScreenshot { id, options: request.options }).await
}

/// Save the page as the named baseline; answers `{name, path, width, height}`
/// once it is written.
async fn create_baseline(
    State(state): State<ApiState>,
    Json(request): Json<BaselineRequest>,
) -> Json<ApiResponse<String>> {
    debug!("API: Create baseline for test '{}'", request.test_name);
    let BaselineRequest { test_name, options } = request;
    match js_value_within(&state, VISUAL_WAIT, move |id| BrowserCommand::CreateBaseline { test_name, options, id: Some(id) }).await {
        Ok(baseline) => Json(ApiResponse::success(baseline)),
        Err(e) => Json(ApiResponse::error(e.trim_start_matches("JavaScript error: ").to_string())),
    }
}

/// Compare the page with the named baseline; answers the verdict, `{name,
/// passed, percent, tolerance, max, differing_pixels, total_pixels, diff}`
/// (`diff` the diff image's path, or null when nothing changed).
async fn run_visual_test(
    State(state): State<ApiState>,
    Json(request): Json<VisualTestRequest>,
) -> Json<ApiResponse<String>> {
    debug!("API: Run visual test '{}'", request.test_name);
    let VisualTestRequest { test_name, tolerance, options, max } = request;
    let tolerance = tolerance.unwrap_or(0.1);
    match js_value_within(&state, VISUAL_WAIT, move |id| BrowserCommand::RunVisualTest { test_name, tolerance, options, max, id: Some(id) }).await {
        Ok(verdict) => Json(ApiResponse::success(verdict)),
        Err(e) => Json(ApiResponse::error(e.trim_start_matches("JavaScript error: ").to_string())),
    }
}

async fn find_element(
    State(state): State<ApiState>,
    Json(request): Json<ElementSelectorRequest>,
) -> Json<ApiResponse<String>> {
    debug!("API: Find element");
    await_js_result(&state, |id| BrowserCommand::FindElement { id, selector: request.selector }).await
}

async fn interact_element(
    State(state): State<ApiState>,
    Json(request): Json<InteractionRequest>,
) -> Json<ApiResponse<String>> {
    debug!("API: Interact with element");
    await_js_result(&state, |id| BrowserCommand::InteractElement {
        id,
        selector: request.selector,
        interaction: request.interaction,
    }).await
}

async fn highlight_element(
    State(state): State<ApiState>,
    Json(request): Json<HighlightRequest>,
) -> Json<ApiResponse<String>> {
    debug!("API: Highlight element");
    
    let command = BrowserCommand::HighlightElement { 
        selector: request.selector,
        color: request.color 
    };
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("Element highlight command sent".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to send highlight command: {}", e))),
    }
}

/// Poll the page through the JS bridge until the condition holds or its
/// timeout passes, then answer `{"met": bool, "elapsed_ms": n}`. The UI thread
/// is never blocked; each check is one short script.
async fn wait_for_condition(
    State(state): State<ApiState>,
    Json(request): Json<WaitConditionRequest>,
) -> Json<ApiResponse<String>> {
    debug!("API: Wait for condition");
    let condition: WaitCondition = match serde_json::from_value(request.condition) {
        Ok(condition) => condition,
        Err(e) => return Json(ApiResponse::error(format!("Invalid condition: {}", e))),
    };
    let script = DOMInspector::new().check_wait_condition(&condition);
    let started = std::time::Instant::now();
    let timeout = Duration::from_millis(condition.timeout_ms as u64);
    let interval = Duration::from_millis(condition.poll_interval_ms.max(50) as u64);
    loop {
        match js_value(&state, |id| BrowserCommand::ExecuteJavaScript { id, script: script.clone() }).await {
            Ok(value) if value.trim() == "true" => {
                let reply = serde_json::json!({ "met": true, "elapsed_ms": started.elapsed().as_millis() as u64 });
                return Json(ApiResponse::success(reply.to_string()));
            }
            Ok(_) => {}
            Err(e) => return Json(ApiResponse::error(e)),
        }
        if started.elapsed() >= timeout {
            let reply = serde_json::json!({ "met": false, "elapsed_ms": started.elapsed().as_millis() as u64 });
            return Json(ApiResponse::success(reply.to_string()));
        }
        tokio::time::sleep(interval).await;
    }
}

async fn get_page_info(
    State(state): State<ApiState>,
) -> Json<ApiResponse<String>> {
    debug!("API: Get page info");
    await_js_result(&state, |id| BrowserCommand::GetPageInfo { id }).await
}

/// Dispatch a result-bearing browser command and await the JavaScript result it
/// produces. The command must carry the allocated request id (built via
/// `make_command`); the browser engine resolves it through the shared
/// `pending_js` map when the page replies over IPC.
async fn await_js_result(
    state: &ApiState,
    make_command: impl FnOnce(u64) -> BrowserCommand,
) -> Json<ApiResponse<String>> {
    match js_value(state, make_command).await {
        Ok(result) => Json(ApiResponse::success(result)),
        Err(e) => Json(ApiResponse::error(e)),
    }
}

/// The result `await_js_result` reports, for handlers that post-process it.
async fn js_value(
    state: &ApiState,
    make_command: impl FnOnce(u64) -> BrowserCommand,
) -> Result<String, String> {
    js_value_within(state, Duration::from_secs(10), make_command).await
}

/// How long REST and MCP callers wait for a baseline or a visual test: the
/// engine decodes, compares and encodes whole-page images, which takes seconds
/// in a debug build and grows with the screen.
pub(crate) const VISUAL_WAIT: Duration = Duration::from_secs(30);

/// `js_value`, giving the browser `wait` to answer.
async fn js_value_within(
    state: &ApiState,
    wait: Duration,
    make_command: impl FnOnce(u64) -> BrowserCommand,
) -> Result<String, String> {
    // Register the result slot before dispatching, so the reply can never arrive
    // before we're ready to receive it.
    let id = state.next_js_id.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = oneshot::channel();
    if let Ok(mut pending) = state.pending_js.lock() {
        pending.insert(id, tx);
    }

    if let Err(e) = state.command_tx.send(make_command(id)) {
        if let Ok(mut pending) = state.pending_js.lock() {
            pending.remove(&id);
        }
        return Err(format!("Failed to send command: {}", e));
    }

    match tokio::time::timeout(wait, rx).await {
        Ok(Ok(Ok(result))) => Ok(result),
        Ok(Ok(Err(js_err))) => Err(format!("JavaScript error: {}", js_err)),
        Ok(Err(_)) => Err("JavaScript result channel closed".to_string()),
        Err(_) => {
            if let Ok(mut pending) = state.pending_js.lock() {
                pending.remove(&id);
            }
            Err(format!("Timed out after {} s waiting for the browser", wait.as_secs_f64()))
        }
    }
}

/// Collect the page's performance report and answer with one view of it.
async fn performance_reply(state: &ApiState, view: PerformanceView) -> Json<ApiResponse<String>> {
    let report = js_value(state, |id| BrowserCommand::CollectPerformanceMetrics { id })
        .await
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).map_err(|e| e.to_string()));
    match report {
        Ok(metrics) => Json(ApiResponse::success(performance_view(&metrics, view).to_string())),
        Err(e) => Json(ApiResponse::error(e)),
    }
}

async fn execute_javascript(
    State(state): State<ApiState>,
    Json(request): Json<JavaScriptRequest>,
) -> Json<ApiResponse<String>> {
    debug!("API: Execute JavaScript");
    if request.chrome {
        return await_js_result(&state, |id| BrowserCommand::ExecuteChromeJavaScript { id, script: request.script }).await;
    }
    await_js_result(&state, |id| BrowserCommand::ExecuteJavaScript { id, script: request.script }).await
}

async fn start_network_monitoring(
    State(state): State<ApiState>,
) -> Json<ApiResponse<String>> {
    debug!("API: Start network monitoring");
    
    let command = BrowserCommand::StartNetworkMonitoring;
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("Network monitoring started".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to start network monitoring: {}", e))),
    }
}

async fn stop_network_monitoring(
    State(state): State<ApiState>,
) -> Json<ApiResponse<String>> {
    debug!("API: Stop network monitoring");
    
    let command = BrowserCommand::StopNetworkMonitoring;
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("Network monitoring stopped".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to stop network monitoring: {}", e))),
    }
}

async fn get_network_stats(
    State(state): State<ApiState>,
) -> Json<ApiResponse<String>> {
    debug!("API: Get network stats");
    collected(&state, "get_network_stats", serde_json::json!({}))
}

/// The captured traffic as a HAR document (headers and bodies are never captured).
#[derive(Debug, Deserialize)]
struct HarQuery {
    /// The HAR document itself rather than wrapped in the usual reply, so saving the
    /// body gives a .har file: `?raw`, `?raw=1`, `?raw=true`.
    raw: Option<String>,
}

async fn export_network_har(
    State(state): State<ApiState>,
    Query(query): Query<HarQuery>,
) -> Response {
    debug!("API: Export network HAR");
    let har = match state.mcp.read_collected("export_network_har", serde_json::json!({})) {
        Some(Ok(value)) => Ok(value["har"].as_str().unwrap_or("").to_string()),
        Some(Err(e)) => Err(e),
        None => Err("No network monitor attached".to_string()),
    };
    let raw = matches!(query.raw.as_deref(), Some("" | "1" | "true" | "yes"));
    match (raw, har) {
        (true, Ok(har)) => ([(axum::http::header::CONTENT_TYPE, "application/json")], har).into_response(),
        (false, Ok(har)) => Json(ApiResponse::success(har)).into_response(),
        (_, Err(e)) => Json(ApiResponse::<String>::error(e)).into_response(),
    }
}

async fn add_network_filter(
    State(state): State<ApiState>,
    Json(request): Json<NetworkFilterRequest>,
) -> Json<ApiResponse<String>> {
    debug!("API: Add network filter");
    
    let command = BrowserCommand::AddNetworkFilter { filter: request.filter };
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("Network filter added".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to add network filter: {}", e))),
    }
}

async fn clear_network_filters(
    State(state): State<ApiState>,
) -> Json<ApiResponse<String>> {
    debug!("API: Clear network filters");

    let command = BrowserCommand::ClearNetworkFilters;
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("Network filters cleared".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to clear network filters: {}", e))),
    }
}

// Performance monitoring handlers

async fn start_performance_monitoring(
    State(state): State<ApiState>,
) -> Json<ApiResponse<String>> {
    debug!("API: Start performance monitoring");

    let command = BrowserCommand::StartPerformanceMonitoring;
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("Performance monitoring started".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to start performance monitoring: {}", e))),
    }
}

async fn stop_performance_monitoring(
    State(state): State<ApiState>,
) -> Json<ApiResponse<String>> {
    debug!("API: Stop performance monitoring");

    let command = BrowserCommand::StopPerformanceMonitoring;
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("Performance monitoring stopped".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to stop performance monitoring: {}", e))),
    }
}

async fn collect_performance_metrics(
    State(state): State<ApiState>,
) -> Json<ApiResponse<String>> {
    debug!("API: Collect performance metrics");
    await_js_result(&state, |id| BrowserCommand::CollectPerformanceMetrics { id }).await
}

async fn get_core_web_vitals(
    State(state): State<ApiState>,
) -> Json<ApiResponse<String>> {
    debug!("API: get_core_web_vitals");
    performance_reply(&state, PerformanceView::CoreWebVitals).await
}

async fn get_memory_metrics(
    State(state): State<ApiState>,
) -> Json<ApiResponse<String>> {
    debug!("API: get_memory_metrics");
    performance_reply(&state, PerformanceView::Memory).await
}

async fn get_performance_summary(
    State(state): State<ApiState>,
) -> Json<ApiResponse<String>> {
    debug!("API: get_performance_summary");
    performance_reply(&state, PerformanceView::Summary).await
}

async fn start_js_profiling(
    State(state): State<ApiState>,
    Json(request): Json<JSProfilingRequest>,
) -> Json<ApiResponse<String>> {
    debug!("API: Start JS profiling");

    let command = BrowserCommand::StartJSProfiling { script_url: request.script_url };
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("JavaScript profiling started".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to start JS profiling: {}", e))),
    }
}

async fn stop_js_profiling(
    State(state): State<ApiState>,
) -> Json<ApiResponse<String>> {
    debug!("API: Stop JS profiling");

    let command = BrowserCommand::StopJSProfiling;
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("JavaScript profiling stopped".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to stop JS profiling: {}", e))),
    }
}

async fn add_performance_marker(
    State(state): State<ApiState>,
    Json(request): Json<PerformanceMarkerRequest>,
) -> Json<ApiResponse<String>> {
    debug!("API: Add performance marker");

    let metadata = request.metadata.map(|m| serde_json::to_value(m).unwrap());
    let command = BrowserCommand::AddPerformanceMarker {
        name: request.name,
        metadata,
    };
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("Performance marker added".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to add performance marker: {}", e))),
    }
}

/// Measure between two markers; answers `{name, duration_ms}`, or which
/// marker doesn't exist.
async fn add_performance_measure(
    State(state): State<ApiState>,
    Json(request): Json<PerformanceMeasureRequest>,
) -> Json<ApiResponse<String>> {
    debug!("API: Add performance measure");
    let PerformanceMeasureRequest { name, start_mark, end_mark } = request;
    match js_value(&state, move |id| BrowserCommand::AddPerformanceMeasure { name, start_mark, end_mark, id: Some(id) }).await {
        Ok(measure) => Json(ApiResponse::success(measure)),
        Err(e) => Json(ApiResponse::error(e.trim_start_matches("JavaScript error: ").to_string())),
    }
}

// Recording/Replay endpoints

async fn start_recording(
    State(state): State<ApiState>,
    Json(request): Json<StartRecordingRequest>,
) -> Json<ApiResponse<String>> {
    debug!("API: Start recording");

    let command = BrowserCommand::StartRecording {
        name: request.name,
        start_url: request.start_url,
    };
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("Recording started".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to start recording: {}", e))),
    }
}

async fn stop_recording(
    State(state): State<ApiState>,
) -> Json<ApiResponse<String>> {
    debug!("API: Stop recording");

    let command = BrowserCommand::StopRecording;
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("Recording stopped".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to stop recording: {}", e))),
    }
}

async fn pause_recording(
    State(state): State<ApiState>,
) -> Json<ApiResponse<String>> {
    debug!("API: Pause recording");

    let command = BrowserCommand::PauseRecording;
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("Recording paused".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to pause recording: {}", e))),
    }
}

async fn resume_recording(
    State(state): State<ApiState>,
) -> Json<ApiResponse<String>> {
    debug!("API: Resume recording");

    let command = BrowserCommand::ResumeRecording;
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("Recording resumed".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to resume recording: {}", e))),
    }
}

/// Write the recording in progress, or else the one stopped last; answers
/// `{path, events}` with the absolute path written, or why nothing was.
async fn save_recording(
    State(state): State<ApiState>,
    Json(request): Json<SaveRecordingRequest>,
) -> Json<ApiResponse<String>> {
    debug!("API: Save recording");
    let path = request.path;
    match js_value(&state, move |id| BrowserCommand::SaveRecording { path, id: Some(id) }).await {
        Ok(saved) => Json(ApiResponse::success(saved)),
        Err(e) => Json(ApiResponse::error(e.trim_start_matches("JavaScript error: ").to_string())),
    }
}

async fn load_recording(
    State(state): State<ApiState>,
    Json(request): Json<LoadRecordingRequest>,
) -> Json<ApiResponse<String>> {
    debug!("API: Load recording from {}", request.path);

    let command = BrowserCommand::LoadRecording {
        path: request.path,
    };
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("Recording loaded".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to load recording: {}", e))),
    }
}

async fn add_recording_assertion(
    State(state): State<ApiState>,
    Json(request): Json<AddAssertionRequest>,
) -> Json<ApiResponse<String>> {
    debug!("API: Add assertion to recording");

    let command = BrowserCommand::AddRecordingAssertion {
        expected_state: request.expected_state,
        description: request.description,
    };
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("Assertion added to recording".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to add assertion: {}", e))),
    }
}

async fn enable_recording_snapshots(
    State(state): State<ApiState>,
    Json(request): Json<EnableSnapshotsRequest>,
) -> Json<ApiResponse<String>> {
    debug!("API: Enable recording snapshots every {}ms", request.interval_ms);

    let command = BrowserCommand::EnableRecordingSnapshots {
        interval_ms: request.interval_ms,
    };
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("Snapshots enabled".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to enable snapshots: {}", e))),
    }
}

async fn start_playback(
    State(state): State<ApiState>,
) -> Json<ApiResponse<String>> {
    debug!("API: Start playback");

    let command = BrowserCommand::StartPlayback;
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("Playback started".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to start playback: {}", e))),
    }
}

async fn stop_playback(
    State(state): State<ApiState>,
) -> Json<ApiResponse<String>> {
    debug!("API: Stop playback");

    let command = BrowserCommand::StopPlayback;
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("Playback stopped".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to stop playback: {}", e))),
    }
}

async fn pause_playback(
    State(state): State<ApiState>,
) -> Json<ApiResponse<String>> {
    debug!("API: Pause playback");

    let command = BrowserCommand::PausePlayback;
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("Playback paused".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to pause playback: {}", e))),
    }
}

async fn resume_playback(
    State(state): State<ApiState>,
) -> Json<ApiResponse<String>> {
    debug!("API: Resume playback");

    let command = BrowserCommand::ResumePlayback;
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("Playback resumed".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to resume playback: {}", e))),
    }
}

async fn seek_playback(
    State(state): State<ApiState>,
    Json(request): Json<SeekPlaybackRequest>,
) -> Json<ApiResponse<String>> {
    debug!("API: Seek playback to {}ms", request.timestamp_ms);

    let command = BrowserCommand::SeekPlayback {
        timestamp_ms: request.timestamp_ms,
    };
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("Playback seeked".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to seek playback: {}", e))),
    }
}

async fn step_forward(
    State(state): State<ApiState>,
) -> Json<ApiResponse<String>> {
    debug!("API: Step forward");

    let command = BrowserCommand::StepForward;
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("Stepped forward".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to step forward: {}", e))),
    }
}

async fn step_backward(
    State(state): State<ApiState>,
) -> Json<ApiResponse<String>> {
    debug!("API: Step backward");

    let command = BrowserCommand::StepBackward;
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("Stepped backward".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to step backward: {}", e))),
    }
}

async fn set_playback_speed(
    State(state): State<ApiState>,
    Json(request): Json<SetPlaybackSpeedRequest>,
) -> Json<ApiResponse<String>> {
    debug!("API: Set playback speed to {}x", request.speed);

    let command = BrowserCommand::SetPlaybackSpeed {
        speed: request.speed,
    };
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("Playback speed set".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to set playback speed: {}", e))),
    }
}

async fn set_playback_loop(
    State(state): State<ApiState>,
    Json(request): Json<SetPlaybackLoopRequest>,
) -> Json<ApiResponse<String>> {
    debug!("API: Set playback loop to {}", request.enable);

    let command = BrowserCommand::SetPlaybackLoop {
        enable: request.enable,
    };
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("Playback loop set".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to set playback loop: {}", e))),
    }
}

/// The player's state, position and place in its recording, as MCP's get_playback_state reads it.
async fn get_playback_state(
    State(state): State<ApiState>,
) -> Json<ApiResponse<String>> {
    debug!("API: Get playback state");
    collected(&state, "get_playback_state", serde_json::json!({}))
}

// Console monitoring handlers

async fn start_console_monitoring(
    State(state): State<ApiState>,
) -> Json<ApiResponse<String>> {
    debug!("API: Start console monitoring");

    let command = BrowserCommand::StartConsoleMonitoring;
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("Console monitoring started".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to start console monitoring: {}", e))),
    }
}

async fn stop_console_monitoring(
    State(state): State<ApiState>,
) -> Json<ApiResponse<String>> {
    debug!("API: Stop console monitoring");

    let command = BrowserCommand::StopConsoleMonitoring;
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("Console monitoring stopped".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to stop console monitoring: {}", e))),
    }
}

/// Console messages (optionally `?level=error` and above) and uncaught errors.
async fn get_console_logs(
    State(state): State<ApiState>,
    Query(request): Query<GetConsoleLogsRequest>,
) -> Json<ApiResponse<String>> {
    debug!("API: Get console logs");
    collected(&state, "get_console_logs", serde_json::json!({ "level": request.level }))
}

/// Answer with what the engine has collected for `tool` (see `McpServer::read_collected`).
fn collected(state: &ApiState, tool: &str, arguments: serde_json::Value) -> Json<ApiResponse<String>> {
    match state.mcp.read_collected(tool, arguments) {
        Some(Ok(value)) => Json(ApiResponse::success(value.to_string())),
        Some(Err(e)) => Json(ApiResponse::error(e)),
        None => Json(ApiResponse::error(format!("Nothing collected for {}", tool))),
    }
}

async fn clear_console_logs(
    State(state): State<ApiState>,
) -> Json<ApiResponse<String>> {
    debug!("API: Clear console logs");

    let command = BrowserCommand::ClearConsoleLogs;
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("Console logs cleared".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to clear console logs: {}", e))),
    }
}

async fn set_console_filter(
    State(state): State<ApiState>,
    Json(request): Json<SetConsoleFilterRequest>,
) -> Json<ApiResponse<String>> {
    debug!("API: Set console filter");

    let command = BrowserCommand::SetConsoleFilter { level: request.level };
    match state.command_tx.send(command) {
        Ok(_) => Json(ApiResponse::success("Console filter set".to_string())),
        Err(e) => Json(ApiResponse::error(format!("Failed to set console filter: {}", e))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use tower::ServiceExt;

    fn test_router() -> Router {
        let (command_tx, _command_rx) = broadcast::channel(8);
        let (_event_tx, event_rx) = broadcast::channel(8);
        let pending_js: JsPending = Arc::new(Mutex::new(HashMap::new()));
        let next_js_id = Arc::new(AtomicU64::new(1));
        let mcp = crate::mcp::McpServer::new(command_tx.clone(), pending_js.clone(), next_js_id.clone());
        let state = ApiState {
            command_tx,
            event_rx: Arc::new(Mutex::new(event_rx)),
            pending_js,
            next_js_id,
            mcp,
        };
        router(state)
    }

    async fn status(host: &str, origin: Option<&str>) -> StatusCode {
        let mut request = axum::http::Request::builder().uri("/health").header(header::HOST, host);
        if let Some(origin) = origin {
            request = request.header(header::ORIGIN, origin);
        }
        test_router()
            .oneshot(request.body(axum::body::Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn console_logs_come_back_over_rest() {
        use crate::browser::{ConsoleLevel, ConsoleMessage, ConsoleMonitor, EventPlayer, NetworkMonitor, PerformanceMonitor};
        let (command_tx, _command_rx) = broadcast::channel(8);
        let (_event_tx, event_rx) = broadcast::channel(8);
        let pending_js: JsPending = Arc::new(Mutex::new(HashMap::new()));
        let next_js_id = Arc::new(AtomicU64::new(1));
        let console = Arc::new(Mutex::new(ConsoleMonitor::new()));
        console.lock().unwrap().add_message(ConsoleMessage::new(ConsoleLevel::Error, "boom".into(), vec![]));
        let mcp = crate::mcp::McpServer::new(command_tx.clone(), pending_js.clone(), next_js_id.clone())
            .with_state(crate::mcp::BrowserState {
                console,
                performance: Arc::new(Mutex::new(PerformanceMonitor::new())),
                network: Arc::new(Mutex::new(NetworkMonitor::new())),
                player: Arc::new(Mutex::new(EventPlayer::new())),
            });
        let app = router(ApiState { command_tx, event_rx: Arc::new(Mutex::new(event_rx)), pending_js, next_js_id, mcp });
        let request = axum::http::Request::builder()
            .uri("/api/console/logs?level=error")
            .header(header::HOST, "127.0.0.1:3003")
            .body(axum::body::Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let envelope: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let logs: serde_json::Value = serde_json::from_str(envelope["data"].as_str().unwrap()).unwrap();
        assert_eq!(logs["count"], 1);
        assert_eq!(logs["messages"][0]["message"], "boom");
    }

    #[tokio::test]
    async fn playback_state_comes_back_over_rest() {
        use crate::browser::{ConsoleMonitor, EventPlayer, NetworkMonitor, PerformanceMonitor};
        let (command_tx, mut command_rx) = broadcast::channel(8);
        let (_event_tx, event_rx) = broadcast::channel(8);
        let pending_js: JsPending = Arc::new(Mutex::new(HashMap::new()));
        let next_js_id = Arc::new(AtomicU64::new(1));
        let player = Arc::new(Mutex::new(EventPlayer::new()));
        player.lock().unwrap().start();
        let mcp = crate::mcp::McpServer::new(command_tx.clone(), pending_js.clone(), next_js_id.clone())
            .with_state(crate::mcp::BrowserState {
                console: Arc::new(Mutex::new(ConsoleMonitor::new())),
                performance: Arc::new(Mutex::new(PerformanceMonitor::new())),
                network: Arc::new(Mutex::new(NetworkMonitor::new())),
                player,
            });
        let app = router(ApiState { command_tx, event_rx: Arc::new(Mutex::new(event_rx)), pending_js, next_js_id, mcp });
        let request = axum::http::Request::builder()
            .uri("/api/playback/state")
            .header(header::HOST, "127.0.0.1:3003")
            .body(axum::body::Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let envelope: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(envelope["success"], true, "{envelope}");
        let playback: serde_json::Value = serde_json::from_str(envelope["data"].as_str().unwrap()).unwrap();
        // Started with nothing loaded, it has already completed.
        assert_eq!(playback["state"], "Completed");
        for key in ["position_ms", "duration_ms", "current_index", "event_count"] {
            assert!(playback[key].is_u64(), "{key} missing: {playback}");
        }
        assert_eq!(playback["speed"], 1.0);
        assert_eq!(playback["looping"], false);
        // Read from the player the engine shares; nothing waits on the engine.
        assert!(command_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn create_tab_checks_the_jar_before_queueing() {
        let (command_tx, mut command_rx) = broadcast::channel(8);
        let (_event_tx, event_rx) = broadcast::channel(8);
        let pending_js: JsPending = Arc::new(Mutex::new(HashMap::new()));
        let next_js_id = Arc::new(AtomicU64::new(1));
        let mcp = crate::mcp::McpServer::new(command_tx.clone(), pending_js.clone(), next_js_id.clone());
        let pending = pending_js.clone();
        let app = router(ApiState { command_tx, event_rx: Arc::new(Mutex::new(event_rx)), pending_js, next_js_id, mcp });
        let post = |body: &str| axum::http::Request::builder()
            .method("POST")
            .uri("/api/tabs")
            .header(header::HOST, "127.0.0.1:3003")
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        let envelope = |response: axum::response::Response| async move {
            let body = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()
        };

        // Not a name a profile could have: refused, nothing queued.
        let response = app.clone().oneshot(post(r#"{"url":"https://example.com","jar":"../etc"}"#)).await.unwrap();
        let reply = envelope(response).await;
        assert_eq!(reply["success"], false, "{}", reply);
        assert!(command_rx.try_recv().is_err());

        // A good name reaches the engine with the jar, where jars are
        // supported, and the answer is the tab the engine made.
        if crate::browser::cookies::profiles_supported() {
            let engine = tokio::spawn(async move {
                match command_rx.recv().await {
                    Ok(BrowserCommand::CreateTab { url, jar, seed, reply: Some(id), .. }) => {
                        assert_eq!(url, "https://web.playwos.com/");
                        assert_eq!(jar.as_deref(), Some("wos31"));
                        assert_eq!(seed.as_deref(), Some("signed-in"));
                        let tx = pending.lock().unwrap().remove(&id).expect("waiting for the tab");
                        let _ = tx.send(Ok(r#"{"id":7,"url":"https://web.playwos.com/","jar":"wos31"}"#.to_string()));
                    }
                    other => panic!("expected CreateTab with a reply id, got {:?}", other),
                }
            });
            let response = app.oneshot(post(r#"{"url":"https://web.playwos.com/","jar":"wos31","seed":"signed-in"}"#)).await.unwrap();
            let reply = envelope(response).await;
            engine.await.unwrap();
            assert_eq!(reply["success"], true, "{}", reply);
            assert!(reply["data"].as_str().unwrap().contains(r#""id":7"#), "{}", reply);
        } else {
            let response = app.oneshot(post(r#"{"url":"https://web.playwos.com/","jar":"wos31"}"#)).await.unwrap();
            assert_eq!(envelope(response).await["success"], false);
        }
    }

    #[tokio::test]
    async fn cookie_operations_reach_the_engine_and_answer() {
        let (command_tx, mut command_rx) = broadcast::channel(8);
        let (_event_tx, event_rx) = broadcast::channel(8);
        let pending_js: JsPending = Arc::new(Mutex::new(HashMap::new()));
        let next_js_id = Arc::new(AtomicU64::new(1));
        let mcp = crate::mcp::McpServer::new(command_tx.clone(), pending_js.clone(), next_js_id.clone());
        let app = router(ApiState { command_tx, event_rx: Arc::new(Mutex::new(event_rx)), pending_js: pending_js.clone(), next_js_id, mcp });
        // A stand-in engine: answers sign_out, refuses anything else.
        tokio::spawn(async move {
            while let Ok(BrowserCommand::Cookies { id, request }) = command_rx.recv().await {
                let answer = if request["op"] == "sign_out" {
                    Ok(serde_json::json!({ "site": request["domain"], "deleted_cookies": 3 }).to_string())
                } else {
                    Err("JavaScript error: no such op".to_string())
                };
                if let Some(tx) = pending_js.lock().unwrap().remove(&id) {
                    let _ = tx.send(answer);
                }
            }
        });
        let post = |body: &str| {
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/cookies")
                .header(header::HOST, "127.0.0.1:3003")
                .header(header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(body.to_string()))
                .unwrap()
        };
        let read = |response: Response| async move {
            let body = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()
        };
        let ok = read(app.clone().oneshot(post(r#"{"op":"sign_out","domain":"google.com"}"#)).await.unwrap()).await;
        assert_eq!(ok["success"], true);
        let data: serde_json::Value = serde_json::from_str(ok["data"].as_str().unwrap()).unwrap();
        assert_eq!(data["deleted_cookies"], 3);
        let refused = read(app.oneshot(post(r#"{"op":"explode"}"#)).await.unwrap()).await;
        assert_eq!(refused["success"], false);
        assert_eq!(refused["error"], "no such op");
    }

    /// Baselines, visual tests, measures and saves wait for the engine and
    /// answer with its outcome, or with why there is none.
    #[tokio::test]
    async fn visual_tests_measures_and_saves_answer_with_the_outcome() {
        use serde_json::json;
        let (command_tx, mut command_rx) = broadcast::channel(8);
        let (_event_tx, event_rx) = broadcast::channel(8);
        let pending_js: JsPending = Arc::new(Mutex::new(HashMap::new()));
        let next_js_id = Arc::new(AtomicU64::new(1));
        let mcp = crate::mcp::McpServer::new(command_tx.clone(), pending_js.clone(), next_js_id.clone());
        let app = router(ApiState { command_tx, event_rx: Arc::new(Mutex::new(event_rx)), pending_js: pending_js.clone(), next_js_id, mcp });
        // A stand-in engine: answers each command with what it was asked,
        // shaped as the real one answers.
        tokio::spawn(async move {
            while let Ok(command) = command_rx.recv().await {
                let (id, answer) = match command {
                    BrowserCommand::CreateBaseline { test_name, id: Some(id), .. } => {
                        (id, Ok(json!({ "name": test_name, "path": "/shots/baseline_home.png", "width": 800, "height": 600 })))
                    }
                    BrowserCommand::RunVisualTest { test_name, tolerance, max, id: Some(id), .. } => {
                        (id, Ok(json!({ "name": test_name, "passed": false, "percent": 2.0, "tolerance": tolerance, "max": max, "diff": "/shots/diff_home.png" })))
                    }
                    BrowserCommand::AddPerformanceMeasure { end_mark, id: Some(id), .. } if end_mark == "never-marked" => {
                        (id, Err("End marker 'never-marked' not found".to_string()))
                    }
                    BrowserCommand::AddPerformanceMeasure { name, id: Some(id), .. } => {
                        (id, Ok(json!({ "name": name, "duration_ms": 12.5 })))
                    }
                    BrowserCommand::SaveRecording { path, id: Some(id) } if path.is_empty() => {
                        (id, Err("Failed to save recording: No recording to save".to_string()))
                    }
                    BrowserCommand::SaveRecording { path, id: Some(id) } => (id, Ok(json!({ "path": path, "events": 3 }))),
                    other => panic!("expected a command with a reply id, got {:?}", other),
                };
                if let Some(tx) = pending_js.lock().unwrap().remove(&id) {
                    let _ = tx.send(answer.map(|value| value.to_string()));
                }
            }
        });
        let ask = |uri: &str, body: serde_json::Value| {
            let request = axum::http::Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::HOST, "127.0.0.1:3003")
                .header(header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(body.to_string()))
                .unwrap();
            let app = app.clone();
            async move {
                let response = app.oneshot(request).await.unwrap();
                let body = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
                serde_json::from_slice::<serde_json::Value>(&body).unwrap()
            }
        };
        let data = |reply: &serde_json::Value| -> serde_json::Value {
            assert_eq!(reply["success"], true, "{}", reply);
            serde_json::from_str(reply["data"].as_str().unwrap()).unwrap()
        };

        let baseline = data(&ask("/api/visual/baseline", json!({ "test_name": "home" })).await);
        assert_eq!(baseline["path"], "/shots/baseline_home.png");

        let verdict = data(&ask("/api/visual/test", json!({ "test_name": "home", "max": 1.5 })).await);
        assert_eq!(verdict["passed"], false);
        assert_eq!(verdict["tolerance"], 0.1, "the default when none is given");
        assert_eq!(verdict["max"], 1.5);
        assert_eq!(verdict["diff"], "/shots/diff_home.png");

        let measure = data(&ask("/api/performance/measure", json!({ "name": "load", "start_mark": "a", "end_mark": "b" })).await);
        assert_eq!((measure["name"].as_str(), measure["duration_ms"].as_f64()), (Some("load"), Some(12.5)));
        let missing = ask("/api/performance/measure", json!({ "name": "load", "start_mark": "a", "end_mark": "never-marked" })).await;
        assert_eq!(missing["success"], false);
        assert_eq!(missing["error"], "End marker 'never-marked' not found");

        let saved = data(&ask("/api/recording/save", json!({ "path": "/recordings/checkout.json" })).await);
        assert_eq!((saved["path"].as_str(), saved["events"].as_u64()), (Some("/recordings/checkout.json"), Some(3)));
        let unsaved = ask("/api/recording/save", json!({ "path": "" })).await;
        assert_eq!(unsaved["success"], false);
        assert_eq!(unsaved["error"], "Failed to save recording: No recording to save");
    }

    /// A browser that doesn't answer in time: the caller hears how long it
    /// waited, and the slot it waited on is freed.
    #[tokio::test]
    async fn an_unanswered_command_times_out_saying_how_long_it_waited() {
        let (command_tx, _command_rx) = broadcast::channel(8);
        let (_event_tx, event_rx) = broadcast::channel(8);
        let pending_js: JsPending = Arc::new(Mutex::new(HashMap::new()));
        let next_js_id = Arc::new(AtomicU64::new(1));
        let mcp = crate::mcp::McpServer::new(command_tx.clone(), pending_js.clone(), next_js_id.clone());
        let state = ApiState { command_tx, event_rx: Arc::new(Mutex::new(event_rx)), pending_js, next_js_id, mcp };
        let wait = Duration::from_millis(50);
        let asked = |id| BrowserCommand::RunVisualTest { test_name: "home".to_string(), tolerance: 0.1, options: None, max: None, id: Some(id) };
        let err = js_value_within(&state, wait, asked).await.unwrap_err();
        assert_eq!(err, "Timed out after 0.05 s waiting for the browser");
        assert!(state.pending_js.lock().unwrap().is_empty());
    }

    #[test]
    fn router_builds() {
        let _ = test_router();
    }

    #[tokio::test]
    async fn local_tools_get_through() {
        assert_eq!(status("127.0.0.1:3003", None).await, StatusCode::OK);
        assert_eq!(status("localhost:3003", None).await, StatusCode::OK);
        assert_eq!(status("[::1]:3003", None).await, StatusCode::OK);
    }

    #[tokio::test]
    async fn web_pages_are_refused() {
        // DNS rebinding: the page's own domain, resolved to 127.0.0.1.
        assert_eq!(status("evil.example:3003", None).await, StatusCode::FORBIDDEN);
        // A cross-origin fetch or WebSocket from any page.
        assert_eq!(status("127.0.0.1:3003", Some("https://evil.example")).await, StatusCode::FORBIDDEN);
        assert_eq!(status("", None).await, StatusCode::FORBIDDEN);
    }

    #[test]
    fn a_refusal_is_logged_without_the_page_s_host_or_origin() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let out = crate::logging::capture_logs(Some("trace"), || {
            runtime.block_on(async {
                status("evil.example:3003", None).await;
                status("127.0.0.1:3003", Some("https://x.test/?token=s3cret")).await;
            })
        });
        assert!(out.contains("Refused API request: its Host isn't loopback"), "{out}");
        assert!(out.contains("Refused API request: it carries an Origin header"), "{out}");
        assert!(!out.contains("evil.example") && !out.contains("x.test") && !out.contains("s3cret"), "{out}");
    }

    #[test]
    fn websocket_commands_are_logged_by_kind_and_size() {
        let (command_tx, mut command_rx) = broadcast::channel(8);
        let script = r#"{"execute_java_script":{"id":1,"script":"fetch('/x?token=s3cret')"}}"#;
        // reply wants a number: serde's message would quote the string.
        let wrong = r#"{"create_tab":{"url":"https://x.test/?token=s3cret","reply":"s3cret"}}"#;
        let out = crate::logging::capture_logs(Some("trace"), || {
            forward_ws_command(script, &command_tx);
            forward_ws_command(wrong, &command_tx);
        });
        assert!(matches!(command_rx.try_recv(), Ok(BrowserCommand::ExecuteJavaScript { .. })));
        assert!(command_rx.try_recv().is_err(), "the malformed one isn't sent");
        assert!(out.contains(&format!("WebSocket command: execute_java_script ({} bytes)", script.len())), "{out}");
        assert!(out.contains(&format!("Invalid WebSocket command ({} bytes): Data error at line 1", wrong.len())), "{out}");
        assert!(!out.contains("s3cret") && !out.contains("x.test"), "{out}");
    }

    #[test]
    fn loopback_hosts() {
        for host in ["127.0.0.1", "127.0.0.1:3003", "localhost", "localhost:8080", "[::1]", "[::1]:3003"] {
            assert!(is_loopback_host(host), "{}", host);
        }
        for host in ["", "evil.example", "127.0.0.1.evil.example", "localhost.evil:3003", "10.0.0.1:3003"] {
            assert!(!is_loopback_host(host), "{}", host);
        }
    }
}
