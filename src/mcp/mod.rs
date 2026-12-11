//! Model Context Protocol (MCP) server for browser control
//!
//! This module implements an MCP server that exposes browser automation capabilities
//! to AI agents like Claude. It implements the JSON-RPC 2.0 protocol over stdio.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{broadcast, oneshot};
use tracing::{debug, error, info};

use crate::browser::{ConsoleLevel, ConsoleMonitor, EventPlayer, NetworkMonitor, PerformanceMonitor};
use crate::event::{BrowserCommand, BrowserEvent};
use crate::api::JsPending;

/// Shared browser state the MCP server can read directly.
///
/// Tools cannot answer reads by round-tripping the broadcast bus: `BrowserEvent`
/// carries no request id, and some variants (`ConsoleMessage`) are emitted
/// spontaneously by the page, so correlating a reply to a request by time window
/// is racy in both directions. The MCP server runs on its own thread inside the
/// same process as the engine, so it can instead hold the same `Arc<Mutex<..>>`
/// handles the engine holds and read them directly.
///
/// This covers state the engine owns. Reads that need the WebView itself --
/// `get_page_info`, `execute_javascript`, `find_element`, `take_screenshot` --
/// must run on the thread owning the window; they go through `await_js`
/// instead, which correlates by request id over `pending_js`.
#[derive(Clone)]
pub struct BrowserState {
    pub console: Arc<Mutex<ConsoleMonitor>>,
    pub performance: Arc<Mutex<PerformanceMonitor>>,
    pub network: Arc<Mutex<NetworkMonitor>>,
    pub player: Arc<Mutex<EventPlayer>>,
}

/// MCP protocol version
const MCP_VERSION: &str = "2024-11-05";

/// JSON-RPC 2.0 request
#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    jsonrpc: String,
    id: Option<Value>,
    method: String,
    params: Option<Value>,
}

/// JSON-RPC 2.0 response
#[derive(Debug, Serialize)]
struct JsonRpcResponse {
    jsonrpc: String,
    id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

/// JSON-RPC 2.0 error
#[derive(Debug, Serialize)]
struct JsonRpcError {
    code: i32,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
}

/// MCP server state
pub struct McpServer {
    command_tx: broadcast::Sender<BrowserCommand>,
    event_rx: broadcast::Receiver<BrowserEvent>,
    /// Shared with the browser engine to await JavaScript results.
    pending_js: JsPending,
    next_js_id: Arc<AtomicU64>,
    /// Current-thread runtime used to block the (synchronous) stdio loop on
    /// async result channels with a timeout.
    runtime: tokio::runtime::Runtime,
    /// Present when the server shares a process with a running engine. Without
    /// it, reads fall back to the fire-and-forget path.
    state: Option<BrowserState>,
}

impl McpServer {
    /// Create a new MCP server
    pub fn new(
        command_tx: broadcast::Sender<BrowserCommand>,
        event_rx: broadcast::Receiver<BrowserEvent>,
        pending_js: JsPending,
        next_js_id: Arc<AtomicU64>,
    ) -> Self {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("failed to build MCP runtime");
        Self {
            command_tx,
            event_rx,
            pending_js,
            next_js_id,
            runtime,
            state: None,
        }
    }

    /// Dispatch a result-bearing command and block until the browser resolves
    /// the JavaScript result (or a 10s timeout elapses).
    fn await_js(&self, make_command: impl FnOnce(u64) -> BrowserCommand) -> Result<String, String> {
        let id = self.next_js_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        if let Ok(mut pending) = self.pending_js.lock() {
            pending.insert(id, tx);
        }

        if let Err(e) = self.command_tx.send(make_command(id)) {
            if let Ok(mut pending) = self.pending_js.lock() {
                pending.remove(&id);
            }
            return Err(format!("Failed to send command: {}", e));
        }

        self.runtime.block_on(async {
            match tokio::time::timeout(Duration::from_secs(10), rx).await {
                Ok(Ok(result)) => result,
                Ok(Err(_)) => Err("JavaScript result channel closed".to_string()),
                Err(_) => {
                    if let Ok(mut pending) = self.pending_js.lock() {
                        pending.remove(&id);
                    }
                    Err("Timed out waiting for JavaScript result".to_string())
                }
            }
        })
    }

    /// Wrap a JavaScript result as an MCP tool response.
    fn js_tool_response(&self, result: Result<String, String>) -> Result<Value, JsonRpcError> {
        match result {
            Ok(text) => Ok(json!({
                "content": [{ "type": "text", "text": text }]
            })),
            Err(e) => Err(JsonRpcError {
                code: -32603,
                message: e,
                data: None,
            }),
        }
    }

    /// Attach shared engine state so reads return real values instead of an
    /// acknowledgement. Call this when the server runs in-process with an engine.
    pub fn with_state(mut self, state: BrowserState) -> Self {
        self.state = Some(state);
        self
    }

    /// Answer a read from shared state, if this tool is one that can be.
    ///
    /// Returns `Ok(None)` when the tool isn't a local read or no state is
    /// attached, in which case the caller falls back to broadcasting a command.
    fn try_local_read(
        &self,
        tool_name: &str,
        arguments: &Value,
    ) -> Result<Option<Value>, JsonRpcError> {
        let Some(state) = &self.state else {
            return Ok(None);
        };

        // A poisoned lock means another thread panicked holding it. Surface that
        // as an error rather than panicking the MCP server too.
        fn lock_err(what: &str) -> JsonRpcError {
            JsonRpcError {
                code: -32603,
                message: format!("Failed to lock {}", what),
                data: None,
            }
        }

        let value = match tool_name {
            "get_console_logs" => {
                let level = arguments
                    .get("level")
                    .and_then(|v| v.as_str())
                    .and_then(ConsoleLevel::from_str);
                let monitor = state.console.lock().map_err(|_| lock_err("console monitor"))?;
                let messages = monitor.get_messages(level);
                json!({ "count": messages.len(), "messages": messages })
            }
            "get_core_web_vitals" => {
                let monitor = state
                    .performance
                    .lock()
                    .map_err(|_| lock_err("performance monitor"))?;
                json!(monitor.get_core_web_vitals())
            }
            "get_memory_metrics" => {
                let monitor = state
                    .performance
                    .lock()
                    .map_err(|_| lock_err("performance monitor"))?;
                match monitor.get_latest_memory() {
                    Some(metrics) => json!(metrics),
                    // No snapshot yet is a legitimate state, not an error.
                    None => json!(null),
                }
            }
            "get_performance_summary" => {
                let monitor = state
                    .performance
                    .lock()
                    .map_err(|_| lock_err("performance monitor"))?;
                json!(monitor.get_summary())
            }
            "get_network_stats" => {
                let monitor = state.network.lock().map_err(|_| lock_err("network monitor"))?;
                json!(monitor.get_stats())
            }
            "export_network_har" => {
                let monitor = state.network.lock().map_err(|_| lock_err("network monitor"))?;
                let har = monitor.export_har().map_err(|e| JsonRpcError {
                    code: -32603,
                    message: format!("Failed to export HAR: {}", e),
                    data: None,
                })?;
                json!({ "har": har })
            }
            "get_playback_state" => {
                let player = state.player.lock().map_err(|_| lock_err("player"))?;
                // PlaybackState alone isn't much use to an agent deciding what to
                // do next; position and counts are what it actually needs.
                json!({
                    "state": format!("{:?}", player.get_state()),
                    "position_ms": player.get_position(),
                    "duration_ms": player.get_duration(),
                    "current_index": player.get_current_index(),
                    "event_count": player.get_event_count(),
                })
            }
            _ => return Ok(None),
        };

        Ok(Some(json!({
            "content": [{
                "type": "text",
                "text": serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string())
            }]
        })))
    }

    /// Run the MCP server (blocking)
    pub fn run(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        info!("🚀 Starting MCP server on stdio");
        info!("📡 Ready to receive MCP protocol commands");

        let stdin = io::stdin();
        let mut stdout = io::stdout();
        let reader = stdin.lock();

        for line in reader.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }

            debug!("Received MCP request: {}", line);

            // Parse JSON-RPC request
            let response = match serde_json::from_str::<JsonRpcRequest>(&line) {
                Ok(request) => self.handle_request(request),
                Err(e) => JsonRpcResponse {
                    jsonrpc: "2.0".to_string(),
                    id: None,
                    result: None,
                    error: Some(JsonRpcError {
                        code: -32700,
                        message: format!("Parse error: {}", e),
                        data: None,
                    }),
                },
            };

            // Send response
            let response_json = serde_json::to_string(&response)?;
            writeln!(stdout, "{}", response_json)?;
            stdout.flush()?;
        }

        Ok(())
    }

    /// Handle a JSON-RPC request
    fn handle_request(&mut self, request: JsonRpcRequest) -> JsonRpcResponse {
        let id = request.id.clone();

        let result = match request.method.as_str() {
            "initialize" => self.handle_initialize(request.params),
            "tools/list" => self.handle_tools_list(),
            "tools/call" => self.handle_tool_call(request.params),
            "resources/list" => self.handle_resources_list(),
            "prompts/list" => self.handle_prompts_list(),
            _ => Err(JsonRpcError {
                code: -32601,
                message: format!("Method not found: {}", request.method),
                data: None,
            }),
        };

        match result {
            Ok(result) => JsonRpcResponse {
                jsonrpc: "2.0".to_string(),
                id,
                result: Some(result),
                error: None,
            },
            Err(error) => JsonRpcResponse {
                jsonrpc: "2.0".to_string(),
                id,
                result: None,
                error: Some(error),
            },
        }
    }

    /// Handle initialize request
    fn handle_initialize(&self, params: Option<Value>) -> Result<Value, JsonRpcError> {
        debug!("Handling initialize request: {:?}", params);

        Ok(json!({
            "protocolVersion": MCP_VERSION,
            "capabilities": {
                "tools": {
                    "listChanged": false
                },
                "resources": {
                    "subscribe": false,
                    "listChanged": false
                },
                "prompts": {
                    "listChanged": false
                }
            },
            "serverInfo": {
                "name": "tinker-browser-mcp",
                "version": env!("CARGO_PKG_VERSION")
            }
        }))
    }

    /// Handle tools/list request
    fn handle_tools_list(&self) -> Result<Value, JsonRpcError> {
        debug!("Handling tools/list request");

        let tools = vec![
            self.tool_definition(
                "navigate",
                "Navigate the browser to a URL",
                json!({
                    "type": "object",
                    "properties": {
                        "url": {
                            "type": "string",
                            "description": "The URL to navigate to"
                        }
                    },
                    "required": ["url"]
                }),
            ),
            self.tool_definition(
                "create_tab",
                "Create a new browser tab",
                json!({
                    "type": "object",
                    "properties": {
                        "url": {
                            "type": "string",
                            "description": "The URL to open in the new tab"
                        }
                    },
                    "required": ["url"]
                }),
            ),
            self.tool_definition(
                "close_tab",
                "Close a browser tab",
                json!({
                    "type": "object",
                    "properties": {
                        "id": {
                            "type": "number",
                            "description": "The tab ID to close"
                        }
                    },
                    "required": ["id"]
                }),
            ),
            self.tool_definition(
                "go_back",
                "Go back one page in the active tab's history",
                json!({ "type": "object", "properties": {} }),
            ),
            self.tool_definition(
                "go_forward",
                "Go forward one page in the active tab's history",
                json!({ "type": "object", "properties": {} }),
            ),
            self.tool_definition(
                "reload",
                "Reload the active tab",
                json!({ "type": "object", "properties": {} }),
            ),
            self.tool_definition(
                "list_tabs",
                "List open tabs in order, with each tab's id, URL, title and whether it is active",
                json!({ "type": "object", "properties": {} }),
            ),
            self.tool_definition(
                "switch_tab",
                "Switch to a different tab",
                json!({
                    "type": "object",
                    "properties": {
                        "id": {
                            "type": "number",
                            "description": "The tab ID to switch to"
                        }
                    },
                    "required": ["id"]
                }),
            ),
            self.tool_definition(
                "take_screenshot",
                "Capture a screenshot of the current page",
                json!({
                    "type": "object",
                    "properties": {
                        "format": {
                            "type": "string",
                            "description": "Image format (png, jpeg, webp)",
                            "enum": ["png", "jpeg", "webp"]
                        },
                        "quality": {
                            "type": "number",
                            "description": "Image quality for JPEG (0-100)"
                        }
                    }
                }),
            ),
            self.tool_definition(
                "find_element",
                "Find DOM elements using CSS selector, XPath, or text content",
                json!({
                    "type": "object",
                    "properties": {
                        "selector_type": {
                            "type": "string",
                            "description": "Type of selector (css, xpath, text)",
                            "enum": ["css", "xpath", "text"]
                        },
                        "selector": {
                            "type": "string",
                            "description": "The selector string"
                        }
                    },
                    "required": ["selector_type", "selector"]
                }),
            ),
            self.tool_definition(
                "click_element",
                "Click on a DOM element",
                json!({
                    "type": "object",
                    "properties": {
                        "selector_type": {
                            "type": "string",
                            "description": "Type of selector (css, xpath, text)",
                            "enum": ["css", "xpath", "text"]
                        },
                        "selector": {
                            "type": "string",
                            "description": "The selector string"
                        }
                    },
                    "required": ["selector_type", "selector"]
                }),
            ),
            self.tool_definition(
                "type_text",
                "Type text into an input element",
                json!({
                    "type": "object",
                    "properties": {
                        "selector_type": {
                            "type": "string",
                            "description": "Type of selector (css, xpath, text)",
                            "enum": ["css", "xpath", "text"]
                        },
                        "selector": {
                            "type": "string",
                            "description": "The selector string"
                        },
                        "text": {
                            "type": "string",
                            "description": "The text to type"
                        }
                    },
                    "required": ["selector_type", "selector", "text"]
                }),
            ),
            self.tool_definition(
                "get_page_info",
                "Get information about the current page (title, URL, HTML)",
                json!({
                    "type": "object",
                    "properties": {}
                }),
            ),
            self.tool_definition(
                "execute_javascript",
                "Execute JavaScript code in the page context",
                json!({
                    "type": "object",
                    "properties": {
                        "script": {
                            "type": "string",
                            "description": "JavaScript code to execute"
                        }
                    },
                    "required": ["script"]
                }),
            ),
            self.tool_definition(
                "start_network_monitoring",
                "Start monitoring network requests and responses",
                json!({
                    "type": "object",
                    "properties": {}
                }),
            ),
            self.tool_definition(
                "stop_network_monitoring",
                "Stop monitoring network requests",
                json!({
                    "type": "object",
                    "properties": {}
                }),
            ),
            self.tool_definition(
                "get_network_stats",
                "Get network monitoring statistics",
                json!({
                    "type": "object",
                    "properties": {}
                }),
            ),
            self.tool_definition(
                "export_network_har",
                "Export network traffic as HAR file",
                json!({
                    "type": "object",
                    "properties": {}
                }),
            ),
            self.tool_definition(
                "create_visual_baseline",
                "Create a visual baseline for regression testing",
                json!({
                    "type": "object",
                    "properties": {
                        "test_name": {
                            "type": "string",
                            "description": "Name of the visual test"
                        }
                    },
                    "required": ["test_name"]
                }),
            ),
            self.tool_definition(
                "run_visual_test",
                "Run a visual regression test against baseline",
                json!({
                    "type": "object",
                    "properties": {
                        "test_name": {
                            "type": "string",
                            "description": "Name of the visual test"
                        },
                        "tolerance": {
                            "type": "number",
                            "description": "Tolerance for differences (0.0 to 1.0, default 0.1)"
                        }
                    },
                    "required": ["test_name"]
                }),
            ),
            // Console monitoring. Without these an agent can act on a page but
            // cannot see whether the page complained, which is usually the first
            // thing worth knowing after an interaction.
            self.tool_definition(
                "start_console_monitoring",
                "Start capturing console output (log, info, warn, error) from the page",
                json!({ "type": "object", "properties": {} }),
            ),
            self.tool_definition(
                "stop_console_monitoring",
                "Stop capturing console output",
                json!({ "type": "object", "properties": {} }),
            ),
            self.tool_definition(
                "get_console_logs",
                "Retrieve captured console messages, optionally filtered by level.                  Use after an interaction to check whether the page reported errors.",
                json!({
                    "type": "object",
                    "properties": {
                        "level": {
                            "type": "string",
                            "description": "Only return messages at this level",
                            "enum": ["log", "info", "warn", "error", "debug"]
                        }
                    }
                }),
            ),
            self.tool_definition(
                "clear_console_logs",
                "Clear the captured console message buffer",
                json!({ "type": "object", "properties": {} }),
            ),
            // Performance. The REST API has exposed these for a while; agents
            // could not reach them.
            self.tool_definition(
                "start_performance_monitoring",
                "Start collecting performance metrics for the current page",
                json!({ "type": "object", "properties": {} }),
            ),
            self.tool_definition(
                "stop_performance_monitoring",
                "Stop collecting performance metrics",
                json!({ "type": "object", "properties": {} }),
            ),
            self.tool_definition(
                "get_core_web_vitals",
                "Get Core Web Vitals for the current page (LCP, FID, CLS, INP, TTFB, FCP)",
                json!({ "type": "object", "properties": {} }),
            ),
            self.tool_definition(
                "get_memory_metrics",
                "Get memory usage for the current page (JS heap, DOM nodes, event listeners)",
                json!({ "type": "object", "properties": {} }),
            ),
            // Recording and replay. Lets an agent capture what it did and replay
            // it deterministically — the difference between "it worked once" and
            // a reproducible case.
            self.tool_definition(
                "start_recording",
                "Start recording browser events into a named session",
                json!({
                    "type": "object",
                    "properties": {
                        "name": { "type": "string", "description": "Name for the recording" },
                        "start_url": { "type": "string", "description": "URL to begin the recording at" }
                    },
                    "required": ["name", "start_url"]
                }),
            ),
            self.tool_definition(
                "stop_recording",
                "Stop the active recording",
                json!({ "type": "object", "properties": {} }),
            ),
            self.tool_definition(
                "save_recording",
                "Save the current recording to a file",
                json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "File path to write the recording to" }
                    },
                    "required": ["path"]
                }),
            ),
            self.tool_definition(
                "load_recording",
                "Load a previously saved recording from a file",
                json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "File path to read the recording from" }
                    },
                    "required": ["path"]
                }),
            ),
            self.tool_definition(
                "start_playback",
                "Begin replaying the loaded recording",
                json!({ "type": "object", "properties": {} }),
            ),
            self.tool_definition(
                "stop_playback",
                "Stop replaying",
                json!({ "type": "object", "properties": {} }),
            ),
            self.tool_definition(
                "get_playback_state",
                "Get the current playback state (position, speed, whether running)",
                json!({ "type": "object", "properties": {} }),
            ),
            self.tool_definition(
                "step_playback",
                "Step one event forward or backward through the recording. Use this to \
                 narrow down which event in a reproduction causes a failure.",
                json!({
                    "type": "object",
                    "properties": {
                        "direction": {
                            "type": "string",
                            "description": "Which way to step (default \"forward\")",
                            "enum": ["forward", "backward"]
                        }
                    }
                }),
            ),
            self.tool_definition(
                "get_performance_summary",
                "Get an aggregate performance summary for the current page",
                json!({ "type": "object", "properties": {} }),
            ),
        ];

        Ok(json!({
            "tools": tools
        }))
    }

    /// Handle tools/call request
    fn handle_tool_call(&mut self, params: Option<Value>) -> Result<Value, JsonRpcError> {
        let params = params.ok_or_else(|| JsonRpcError {
            code: -32602,
            message: "Invalid params: missing params".to_string(),
            data: None,
        })?;

        let tool_name = params["name"].as_str().ok_or_else(|| JsonRpcError {
            code: -32602,
            message: "Invalid params: missing tool name".to_string(),
            data: None,
        })?;

        let arguments = params["arguments"].clone();

        debug!("Tool call: {} with args: {:?}", tool_name, arguments);

        // Reads answerable from shared state return the value itself. Everything
        // else falls through to the broadcast path below, which can only
        // acknowledge that the command was sent.
        if let Some(result) = self.try_local_read(tool_name, &arguments)? {
            return Ok(result);
        }

        let command = match tool_name {
            "navigate" => {
                let url = arguments["url"].as_str().ok_or_else(|| JsonRpcError {
                    code: -32602,
                    message: "Missing required parameter: url".to_string(),
                    data: None,
                })?;
                BrowserCommand::Navigate {
                    url: url.to_string(),
                }
            }
            "create_tab" => {
                let url = arguments["url"].as_str().ok_or_else(|| JsonRpcError {
                    code: -32602,
                    message: "Missing required parameter: url".to_string(),
                    data: None,
                })?;
                BrowserCommand::CreateTab {
                    url: url.to_string(),
                }
            }
            "close_tab" => {
                let id = arguments["id"].as_u64().ok_or_else(|| JsonRpcError {
                    code: -32602,
                    message: "Missing required parameter: id".to_string(),
                    data: None,
                })? as usize;
                BrowserCommand::CloseTab { id }
            }
            "go_back" => BrowserCommand::GoBack,
            "go_forward" => BrowserCommand::GoForward,
            "reload" => BrowserCommand::Reload,
            "list_tabs" => {
                return self.js_tool_response(
                    self.await_js(|id| BrowserCommand::ListTabs { id })
                );
            }
            "switch_tab" => {
                let id = arguments["id"].as_u64().ok_or_else(|| JsonRpcError {
                    code: -32602,
                    message: "Missing required parameter: id".to_string(),
                    data: None,
                })? as usize;
                BrowserCommand::SwitchTab { id }
            }
            "take_screenshot" => {
                let options = Some(arguments.clone());
                let shot = self.await_js(|id| BrowserCommand::TakeScreenshot { id, options })
                    .and_then(|json| serde_json::from_str::<Value>(&json).map_err(|e| e.to_string()));
                return match shot {
                    // Return an MCP image block so the agent can see the page.
                    Ok(shot) => {
                        let mime = match shot["format"].as_str() {
                            Some("JPEG") => "image/jpeg",
                            Some("WebP") => "image/webp",
                            _ => "image/png",
                        };
                        Ok(json!({
                            "content": [{
                                "type": "image",
                                "data": shot["data"],
                                "mimeType": mime,
                            }]
                        }))
                    }
                    Err(e) => self.js_tool_response(Err(e)),
                };
            }
            "find_element" => {
                let selector_type = arguments["selector_type"]
                    .as_str()
                    .ok_or_else(|| JsonRpcError {
                        code: -32602,
                        message: "Missing required parameter: selector_type".to_string(),
                        data: None,
                    })?;
                let selector = arguments["selector"].as_str().ok_or_else(|| JsonRpcError {
                    code: -32602,
                    message: "Missing required parameter: selector".to_string(),
                    data: None,
                })?;

                let selector = json!({ "type": selector_type, "value": selector });
                return self.js_tool_response(
                    self.await_js(|id| BrowserCommand::FindElement { id, selector })
                );
            }
            "click_element" => {
                let selector_type = arguments["selector_type"]
                    .as_str()
                    .ok_or_else(|| JsonRpcError {
                        code: -32602,
                        message: "Missing required parameter: selector_type".to_string(),
                        data: None,
                    })?;
                let selector = arguments["selector"].as_str().ok_or_else(|| JsonRpcError {
                    code: -32602,
                    message: "Missing required parameter: selector".to_string(),
                    data: None,
                })?;

                let selector = json!({ "type": selector_type, "value": selector });
                let interaction = json!({ "type": "click" });
                return self.js_tool_response(
                    self.await_js(|id| BrowserCommand::InteractElement { id, selector, interaction })
                );
            }
            "type_text" => {
                let selector_type = arguments["selector_type"]
                    .as_str()
                    .ok_or_else(|| JsonRpcError {
                        code: -32602,
                        message: "Missing required parameter: selector_type".to_string(),
                        data: None,
                    })?;
                let selector = arguments["selector"].as_str().ok_or_else(|| JsonRpcError {
                    code: -32602,
                    message: "Missing required parameter: selector".to_string(),
                    data: None,
                })?;
                let text = arguments["text"].as_str().ok_or_else(|| JsonRpcError {
                    code: -32602,
                    message: "Missing required parameter: text".to_string(),
                    data: None,
                })?;

                let selector = json!({ "type": selector_type, "value": selector });
                let interaction = json!({ "type": "type", "text": text });
                return self.js_tool_response(
                    self.await_js(|id| BrowserCommand::InteractElement { id, selector, interaction })
                );
            }
            "get_page_info" => {
                return self.js_tool_response(
                    self.await_js(|id| BrowserCommand::GetPageInfo { id })
                );
            }
            "execute_javascript" => {
                let script = arguments["script"].as_str().ok_or_else(|| JsonRpcError {
                    code: -32602,
                    message: "Missing required parameter: script".to_string(),
                    data: None,
                })?.to_string();
                return self.js_tool_response(
                    self.await_js(|id| BrowserCommand::ExecuteJavaScript { id, script })
                );
            }
            "start_recording" => {
                let name = arguments["name"].as_str().ok_or_else(|| JsonRpcError {
                    code: -32602,
                    message: "Missing required parameter: name".to_string(),
                    data: None,
                })?;
                let start_url = arguments["start_url"].as_str().ok_or_else(|| JsonRpcError {
                    code: -32602,
                    message: "Missing required parameter: start_url".to_string(),
                    data: None,
                })?;
                BrowserCommand::StartRecording {
                    name: name.to_string(),
                    start_url: start_url.to_string(),
                }
            }
            "stop_recording" => BrowserCommand::StopRecording,
            "save_recording" => {
                let path = arguments["path"].as_str().ok_or_else(|| JsonRpcError {
                    code: -32602,
                    message: "Missing required parameter: path".to_string(),
                    data: None,
                })?;
                BrowserCommand::SaveRecording { path: path.to_string() }
            }
            "load_recording" => {
                let path = arguments["path"].as_str().ok_or_else(|| JsonRpcError {
                    code: -32602,
                    message: "Missing required parameter: path".to_string(),
                    data: None,
                })?;
                BrowserCommand::LoadRecording { path: path.to_string() }
            }
            "start_playback" => BrowserCommand::StartPlayback,
            "stop_playback" => BrowserCommand::StopPlayback,
            "get_playback_state" => BrowserCommand::GetPlaybackState,
            "step_playback" => {
                // Two directions behind one tool: an agent bisecting a failure
                // thinks in terms of "step", not two separate verbs.
                match arguments.get("direction").and_then(|v| v.as_str()).unwrap_or("forward") {
                    "backward" => BrowserCommand::StepBackward,
                    "forward" => BrowserCommand::StepForward,
                    other => {
                        return Err(JsonRpcError {
                            code: -32602,
                            message: format!(
                                "Invalid direction {:?}: expected \"forward\" or \"backward\"",
                                other
                            ),
                            data: None,
                        })
                    }
                }
            }
            "start_console_monitoring" => BrowserCommand::StartConsoleMonitoring,
            "stop_console_monitoring" => BrowserCommand::StopConsoleMonitoring,
            "get_console_logs" => BrowserCommand::GetConsoleLogs {
                // Absent means "all levels", which is why this is not a required
                // argument and a missing value is not an error.
                level: arguments
                    .get("level")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
            },
            "clear_console_logs" => BrowserCommand::ClearConsoleLogs,
            "start_performance_monitoring" => BrowserCommand::StartPerformanceMonitoring,
            "stop_performance_monitoring" => BrowserCommand::StopPerformanceMonitoring,
            "get_core_web_vitals" => BrowserCommand::GetCoreWebVitals,
            "get_memory_metrics" => BrowserCommand::GetMemoryMetrics,
            "get_performance_summary" => BrowserCommand::GetPerformanceSummary,
            "start_network_monitoring" => BrowserCommand::StartNetworkMonitoring,
            "stop_network_monitoring" => BrowserCommand::StopNetworkMonitoring,
            "get_network_stats" => BrowserCommand::GetNetworkStats,
            "export_network_har" => BrowserCommand::ExportNetworkHAR,
            "create_visual_baseline" => {
                let test_name = arguments["test_name"]
                    .as_str()
                    .ok_or_else(|| JsonRpcError {
                        code: -32602,
                        message: "Missing required parameter: test_name".to_string(),
                        data: None,
                    })?;
                BrowserCommand::CreateBaseline {
                    test_name: test_name.to_string(),
                    options: None,
                }
            }
            "run_visual_test" => {
                let test_name = arguments["test_name"]
                    .as_str()
                    .ok_or_else(|| JsonRpcError {
                        code: -32602,
                        message: "Missing required parameter: test_name".to_string(),
                        data: None,
                    })?;
                let tolerance = arguments["tolerance"].as_f64().unwrap_or(0.1);
                BrowserCommand::RunVisualTest {
                    test_name: test_name.to_string(),
                    tolerance,
                    options: None,
                }
            }
            _ => {
                return Err(JsonRpcError {
                    code: -32601,
                    message: format!("Unknown tool: {}", tool_name),
                    data: None,
                });
            }
        };

        // Send command to browser
        self.command_tx.send(command).map_err(|e| JsonRpcError {
            code: -32603,
            message: format!("Failed to send command: {}", e),
            data: None,
        })?;

        // Return success - in a real implementation, we'd wait for the response
        Ok(json!({
            "content": [{
                "type": "text",
                "text": format!("Command '{}' sent successfully", tool_name)
            }]
        }))
    }

    /// Handle resources/list request
    fn handle_resources_list(&self) -> Result<Value, JsonRpcError> {
        debug!("Handling resources/list request");
        Ok(json!({
            "resources": []
        }))
    }

    /// Handle prompts/list request
    fn handle_prompts_list(&self) -> Result<Value, JsonRpcError> {
        debug!("Handling prompts/list request");
        Ok(json!({
            "prompts": []
        }))
    }

    /// Create a tool definition
    fn tool_definition(&self, name: &str, description: &str, input_schema: Value) -> Value {
        json!({
            "name": name,
            "description": description,
            "inputSchema": input_schema
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::broadcast;

    fn setup_test_server() -> (McpServer, broadcast::Receiver<BrowserCommand>) {
        let (command_tx, command_rx) = broadcast::channel(100);
        let (_event_tx, event_rx) = broadcast::channel(100);
        let pending_js = Arc::new(Mutex::new(HashMap::new()));
        let next_js_id = Arc::new(AtomicU64::new(1));
        (McpServer::new(command_tx, event_rx, pending_js, next_js_id), command_rx)
    }

    /// Stand in for the browser: resolve any pending JS requests with `value` so
    /// the blocking `await_js()` in result-bearing tool handlers returns promptly.
    fn spawn_resolver(server: &McpServer, value: &str) {
        let pending = server.pending_js.clone();
        let value = value.to_string();
        std::thread::spawn(move || {
            for _ in 0..1000 {
                if let Ok(mut guard) = pending.lock() {
                    let ids: Vec<u64> = guard.keys().copied().collect();
                    for id in ids {
                        if let Some(tx) = guard.remove(&id) {
                            let _ = tx.send(Ok(value.clone()));
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
    }

    #[test]
    fn test_initialize_request() {
        let (server, _rx) = setup_test_server();
        let params = json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {
                "name": "test-client",
                "version": "1.0.0"
            }
        });

        let result = server.handle_initialize(Some(params));
        assert!(result.is_ok());

        let response = result.unwrap();
        assert_eq!(response["protocolVersion"], "2024-11-05");
        assert_eq!(response["serverInfo"]["name"], "tinker-browser-mcp");
        assert!(response["capabilities"]["tools"].is_object());
    }

    #[test]
    fn test_tools_list() {
        let (server, _rx) = setup_test_server();
        let result = server.handle_tools_list();
        assert!(result.is_ok());

        let response = result.unwrap();
        let tools = response["tools"].as_array().unwrap();

        // Should have all 16 tools
        assert!(tools.len() >= 16);

        // Check for specific tools
        let tool_names: Vec<&str> = tools
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();

        assert!(tool_names.contains(&"navigate"));
        assert!(tool_names.contains(&"create_tab"));
        assert!(tool_names.contains(&"click_element"));
        assert!(tool_names.contains(&"execute_javascript"));
        assert!(tool_names.contains(&"take_screenshot"));
    }

    #[test]
    fn test_navigate_tool_call() {
        let (mut server, _rx) = setup_test_server();
        let params = json!({
            "name": "navigate",
            "arguments": {
                "url": "https://example.com"
            }
        });

        let result = server.handle_tool_call(Some(params));
        assert!(result.is_ok());

        let response = result.unwrap();
        assert!(response["content"].is_array());
        let content = &response["content"][0];
        assert_eq!(content["type"], "text");
        assert!(content["text"].as_str().unwrap().contains("navigate"));
    }

    #[test]
    fn test_missing_tool_name() {
        let (mut server, _rx) = setup_test_server();
        let params = json!({
            "arguments": {
                "url": "https://example.com"
            }
        });

        let result = server.handle_tool_call(Some(params));
        assert!(result.is_err());

        let error = result.unwrap_err();
        assert_eq!(error.code, -32602);
        assert!(error.message.contains("missing tool name"));
    }

    #[test]
    fn test_unknown_tool() {
        let (mut server, _rx) = setup_test_server();
        let params = json!({
            "name": "nonexistent_tool",
            "arguments": {}
        });

        let result = server.handle_tool_call(Some(params));
        assert!(result.is_err());

        let error = result.unwrap_err();
        assert_eq!(error.code, -32601);
        assert!(error.message.contains("Unknown tool"));
    }

    #[test]
    fn test_missing_required_parameter() {
        let (mut server, _rx) = setup_test_server();
        let params = json!({
            "name": "navigate",
            "arguments": {}
        });

        let result = server.handle_tool_call(Some(params));
        assert!(result.is_err());

        let error = result.unwrap_err();
        assert_eq!(error.code, -32602);
        assert!(error.message.contains("Missing required parameter"));
    }

    #[test]
    fn test_click_element_tool() {
        let (mut server, _rx) = setup_test_server();
        spawn_resolver(&server, "{\"success\":true}");
        let params = json!({
            "name": "click_element",
            "arguments": {
                "selector_type": "css",
                "selector": ".button"
            }
        });

        let result = server.handle_tool_call(Some(params));
        assert!(result.is_ok());

        let response = result.unwrap();
        assert_eq!(response["content"][0]["text"].as_str().unwrap(), "{\"success\":true}");
    }

    #[test]
    fn test_type_text_tool() {
        let (mut server, _rx) = setup_test_server();
        spawn_resolver(&server, "{\"success\":true}");
        let params = json!({
            "name": "type_text",
            "arguments": {
                "selector_type": "css",
                "selector": "input[name='search']",
                "text": "Hello World"
            }
        });

        let result = server.handle_tool_call(Some(params));
        assert!(result.is_ok());
    }

    #[test]
    fn test_execute_javascript_tool() {
        let (mut server, _rx) = setup_test_server();
        spawn_resolver(&server, "\"Example Domain\"");
        let params = json!({
            "name": "execute_javascript",
            "arguments": {
                "script": "document.title"
            }
        });

        let result = server.handle_tool_call(Some(params));
        assert!(result.is_ok());
        assert_eq!(result.unwrap()["content"][0]["text"].as_str().unwrap(), "\"Example Domain\"");
    }

    #[test]
    fn test_screenshot_tool() {
        let (mut server, _rx) = setup_test_server();
        spawn_resolver(&server, r#"{"data":"iVBORw0KGgo=","width":1,"height":1,"format":"PNG","size":8,"timestamp":"2026-01-01T00:00:00Z"}"#);
        let params = json!({
            "name": "take_screenshot",
            "arguments": {
                "format": "png"
            }
        });

        let result = server.handle_tool_call(Some(params)).unwrap();
        assert_eq!(result["content"][0]["type"], "image");
        assert_eq!(result["content"][0]["mimeType"], "image/png");
        assert_eq!(result["content"][0]["data"], "iVBORw0KGgo=");
    }

    /// A server with shared state, plus the state so a test can populate it.
    fn setup_server_with_state(
    ) -> (McpServer, BrowserState, broadcast::Receiver<BrowserCommand>) {
        use crate::browser::{ConsoleMessage, NetworkMonitor, PerformanceMonitor};
        // The receiver is returned rather than dropped: with no subscribers,
        // broadcast::send fails and every action tool would error.
        let (command_tx, command_rx) = broadcast::channel(100);
        let (_event_tx, event_rx) = broadcast::channel(100);
        let pending_js = Arc::new(Mutex::new(HashMap::new()));
        let next_js_id = Arc::new(AtomicU64::new(1));
        let state = BrowserState {
            console: Arc::new(Mutex::new(ConsoleMonitor::new())),
            performance: Arc::new(Mutex::new(PerformanceMonitor::new())),
            network: Arc::new(Mutex::new(NetworkMonitor::new())),
            player: Arc::new(Mutex::new(EventPlayer::new())),
        };
        let _ = ConsoleMessage::new(ConsoleLevel::Log, String::new(), vec![]);
        (
            McpServer::new(command_tx, event_rx, pending_js, next_js_id).with_state(state.clone()),
            state,
            command_rx,
        )
    }

    /// The point of the whole local-read path: a read must come back with the
    /// data, not with "Command 'x' sent successfully".
    #[test]
    fn test_get_console_logs_returns_actual_messages() {
        use crate::browser::ConsoleMessage;
        let (mut server, state, _rx) = setup_server_with_state();

        {
            let mut monitor = state.console.lock().unwrap();
            monitor.add_message(ConsoleMessage::new(
                ConsoleLevel::Error,
                "TypeError: undefined is not a function".to_string(),
                vec![],
            ));
            monitor.add_message(ConsoleMessage::new(
                ConsoleLevel::Log,
                "hello".to_string(),
                vec![],
            ));
        }

        let params = json!({ "name": "get_console_logs", "arguments": {} });
        let result = server.handle_tool_call(Some(params)).unwrap();
        let text = result["content"][0]["text"].as_str().unwrap();

        assert!(
            !text.contains("sent successfully"),
            "read returned an acknowledgement instead of data: {}",
            text
        );
        let payload: Value = serde_json::from_str(text).expect("read should return JSON");
        assert_eq!(payload["count"], 2);
        assert!(text.contains("TypeError: undefined is not a function"));
    }

    #[test]
    fn test_get_console_logs_level_filter_applies_to_real_data() {
        use crate::browser::ConsoleMessage;
        let (mut server, state, _rx) = setup_server_with_state();

        {
            let mut monitor = state.console.lock().unwrap();
            monitor.add_message(ConsoleMessage::new(
                ConsoleLevel::Error,
                "boom".to_string(),
                vec![],
            ));
            monitor.add_message(ConsoleMessage::new(
                ConsoleLevel::Log,
                "chatter".to_string(),
                vec![],
            ));
        }

        let params = json!({
            "name": "get_console_logs",
            "arguments": { "level": "error" }
        });
        let result = server.handle_tool_call(Some(params)).unwrap();
        let text = result["content"][0]["text"].as_str().unwrap();

        assert!(text.contains("boom"), "error message missing: {}", text);
        assert!(!text.contains("chatter"), "filter did not exclude lower level: {}", text);
    }

    #[test]
    fn test_playback_state_read_returns_position_not_ack() {
        let (mut server, _state, _rx) = setup_server_with_state();

        let params = json!({ "name": "get_playback_state", "arguments": {} });
        let result = server.handle_tool_call(Some(params)).unwrap();
        let text = result["content"][0]["text"].as_str().unwrap();

        let payload: Value = serde_json::from_str(text).expect("read should return JSON");
        // The bare enum isn't enough for an agent to decide what to do next.
        for key in ["state", "position_ms", "duration_ms", "current_index", "event_count"] {
            assert!(!payload[key].is_null(), "{} missing from playback state", key);
        }
    }

    /// Actions still broadcast; only reads are answered locally.
    #[test]
    fn test_actions_still_broadcast_with_state_attached() {
        let (mut server, _state, _rx) = setup_server_with_state();

        let params = json!({
            "name": "navigate",
            "arguments": { "url": "https://example.com" }
        });
        let result = server.handle_tool_call(Some(params)).unwrap();
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("sent successfully"), "expected an ack, got: {}", text);
    }

    /// Without state the server must still work, just without real reads.
    #[test]
    fn test_reads_fall_back_to_ack_without_state() {
        let (mut server, _rx) = setup_test_server();

        let params = json!({ "name": "get_console_logs", "arguments": {} });
        let result = server.handle_tool_call(Some(params)).unwrap();
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("sent successfully"));
    }

    #[test]
    fn test_recording_tools_dispatch_expected_commands() {
        let (mut server, mut rx) = setup_test_server();

        for (tool, expected) in [
            ("stop_recording", BrowserCommand::StopRecording),
            ("start_playback", BrowserCommand::StartPlayback),
            ("stop_playback", BrowserCommand::StopPlayback),
            ("get_playback_state", BrowserCommand::GetPlaybackState),
        ] {
            let params = json!({ "name": tool, "arguments": {} });
            assert!(server.handle_tool_call(Some(params)).is_ok(), "{} failed", tool);
            let sent = rx.try_recv().expect("no command was broadcast");
            assert_eq!(
                std::mem::discriminant(&sent),
                std::mem::discriminant(&expected),
                "{} dispatched the wrong command",
                tool
            );
        }
    }

    #[test]
    fn test_start_recording_passes_arguments_through() {
        let (mut server, mut rx) = setup_test_server();

        let params = json!({
            "name": "start_recording",
            "arguments": { "name": "checkout-flow", "start_url": "https://example.com/cart" }
        });
        assert!(server.handle_tool_call(Some(params)).is_ok());

        match rx.try_recv().expect("no command was broadcast") {
            BrowserCommand::StartRecording { name, start_url } => {
                assert_eq!(name, "checkout-flow");
                assert_eq!(start_url, "https://example.com/cart");
            }
            other => panic!("expected StartRecording, got {:?}", other),
        }
    }

    #[test]
    fn test_start_recording_requires_both_arguments() {
        let (mut server, _rx) = setup_test_server();

        // start_url missing
        let params = json!({
            "name": "start_recording",
            "arguments": { "name": "only-a-name" }
        });
        assert!(server.handle_tool_call(Some(params)).is_err());
    }

    #[test]
    fn test_step_playback_direction() {
        let (mut server, mut rx) = setup_test_server();

        // Explicit backward
        let params = json!({
            "name": "step_playback",
            "arguments": { "direction": "backward" }
        });
        assert!(server.handle_tool_call(Some(params)).is_ok());
        assert_eq!(
            std::mem::discriminant(&rx.try_recv().unwrap()),
            std::mem::discriminant(&BrowserCommand::StepBackward)
        );

        // Omitted direction defaults to forward
        let params = json!({ "name": "step_playback", "arguments": {} });
        assert!(server.handle_tool_call(Some(params)).is_ok());
        assert_eq!(
            std::mem::discriminant(&rx.try_recv().unwrap()),
            std::mem::discriminant(&BrowserCommand::StepForward)
        );
    }

    #[test]
    fn test_step_playback_rejects_unknown_direction() {
        let (mut server, mut rx) = setup_test_server();

        // A typo must be an error, not a silent step in the default direction --
        // an agent bisecting a failure would be misled by the wrong way.
        let params = json!({
            "name": "step_playback",
            "arguments": { "direction": "backwards" }
        });
        assert!(server.handle_tool_call(Some(params)).is_err());
        assert!(rx.try_recv().is_err(), "no command should have been broadcast");
    }

    #[test]
    fn test_console_tools_dispatch_expected_commands() {
        let (mut server, mut rx) = setup_test_server();

        for (tool, expected) in [
            ("start_console_monitoring", BrowserCommand::StartConsoleMonitoring),
            ("stop_console_monitoring", BrowserCommand::StopConsoleMonitoring),
            ("clear_console_logs", BrowserCommand::ClearConsoleLogs),
        ] {
            let params = json!({ "name": tool, "arguments": {} });
            assert!(server.handle_tool_call(Some(params)).is_ok(), "{} failed", tool);
            let sent = rx.try_recv().expect("no command was broadcast");
            assert_eq!(
                std::mem::discriminant(&sent),
                std::mem::discriminant(&expected),
                "{} dispatched the wrong command",
                tool
            );
        }
    }

    #[test]
    fn test_get_console_logs_passes_level_through() {
        let (mut server, mut rx) = setup_test_server();

        let params = json!({
            "name": "get_console_logs",
            "arguments": { "level": "error" }
        });
        assert!(server.handle_tool_call(Some(params)).is_ok());

        match rx.try_recv().expect("no command was broadcast") {
            BrowserCommand::GetConsoleLogs { level } => {
                assert_eq!(level.as_deref(), Some("error"));
            }
            other => panic!("expected GetConsoleLogs, got {:?}", other),
        }
    }

    #[test]
    fn test_get_console_logs_without_level_means_all() {
        let (mut server, mut rx) = setup_test_server();

        // `level` is optional; omitting it must not be an error, and must not
        // silently become a filter.
        let params = json!({ "name": "get_console_logs", "arguments": {} });
        assert!(server.handle_tool_call(Some(params)).is_ok());

        match rx.try_recv().expect("no command was broadcast") {
            BrowserCommand::GetConsoleLogs { level } => assert_eq!(level, None),
            other => panic!("expected GetConsoleLogs, got {:?}", other),
        }
    }

    #[test]
    fn test_performance_tools_dispatch_expected_commands() {
        let (mut server, mut rx) = setup_test_server();

        for (tool, expected) in [
            ("start_performance_monitoring", BrowserCommand::StartPerformanceMonitoring),
            ("stop_performance_monitoring", BrowserCommand::StopPerformanceMonitoring),
            ("get_core_web_vitals", BrowserCommand::GetCoreWebVitals),
            ("get_memory_metrics", BrowserCommand::GetMemoryMetrics),
            ("get_performance_summary", BrowserCommand::GetPerformanceSummary),
        ] {
            let params = json!({ "name": tool, "arguments": {} });
            assert!(server.handle_tool_call(Some(params)).is_ok(), "{} failed", tool);
            let sent = rx.try_recv().expect("no command was broadcast");
            assert_eq!(
                std::mem::discriminant(&sent),
                std::mem::discriminant(&expected),
                "{} dispatched the wrong command",
                tool
            );
        }
    }

    #[test]
    fn test_observability_tools_are_advertised() {
        let (server, _rx) = setup_test_server();
        let result = server.handle_tools_list().unwrap();
        let names: Vec<&str> = result["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();

        // A tool that dispatches but isn't advertised is invisible to an agent,
        // so listing and dispatch have to be checked together.
        for expected in [
            "start_console_monitoring",
            "stop_console_monitoring",
            "get_console_logs",
            "clear_console_logs",
            "start_performance_monitoring",
            "stop_performance_monitoring",
            "get_core_web_vitals",
            "get_memory_metrics",
            "get_performance_summary",
            "start_recording",
            "stop_recording",
            "save_recording",
            "load_recording",
            "start_playback",
            "stop_playback",
            "get_playback_state",
            "step_playback",
        ] {
            assert!(names.contains(&expected), "{} missing from tools/list", expected);
        }
    }

    #[test]
    fn test_network_monitoring_tools() {
        let (mut server, _rx) = setup_test_server();

        // Start monitoring
        let params = json!({
            "name": "start_network_monitoring",
            "arguments": {}
        });
        let result = server.handle_tool_call(Some(params));
        assert!(result.is_ok());

        // Get stats
        let params = json!({
            "name": "get_network_stats",
            "arguments": {}
        });
        let result = server.handle_tool_call(Some(params));
        assert!(result.is_ok());

        // Stop monitoring
        let params = json!({
            "name": "stop_network_monitoring",
            "arguments": {}
        });
        let result = server.handle_tool_call(Some(params));
        assert!(result.is_ok());
    }

    #[test]
    fn test_visual_testing_tools() {
        let (mut server, _rx) = setup_test_server();

        // Create baseline
        let params = json!({
            "name": "create_visual_baseline",
            "arguments": {
                "test_name": "homepage"
            }
        });
        let result = server.handle_tool_call(Some(params));
        assert!(result.is_ok());

        // Run visual test
        let params = json!({
            "name": "run_visual_test",
            "arguments": {
                "test_name": "homepage",
                "tolerance": 0.05
            }
        });
        let result = server.handle_tool_call(Some(params));
        assert!(result.is_ok());
    }

    #[test]
    fn test_tab_management_tools() {
        let (mut server, _rx) = setup_test_server();

        // Create tab
        let params = json!({
            "name": "create_tab",
            "arguments": {
                "url": "https://example.com"
            }
        });
        let result = server.handle_tool_call(Some(params));
        assert!(result.is_ok());

        // Switch tab
        let params = json!({
            "name": "switch_tab",
            "arguments": {
                "id": 1
            }
        });
        let result = server.handle_tool_call(Some(params));
        assert!(result.is_ok());

        // Close tab
        let params = json!({
            "name": "close_tab",
            "arguments": {
                "id": 1
            }
        });
        let result = server.handle_tool_call(Some(params));
        assert!(result.is_ok());
    }

    #[test]
    fn test_resources_list() {
        let (server, _rx) = setup_test_server();
        let result = server.handle_resources_list();
        assert!(result.is_ok());

        let response = result.unwrap();
        assert!(response["resources"].is_array());
    }

    #[test]
    fn test_prompts_list() {
        let (server, _rx) = setup_test_server();
        let result = server.handle_prompts_list();
        assert!(result.is_ok());

        let response = result.unwrap();
        assert!(response["prompts"].is_array());
    }

    #[test]
    fn test_jsonrpc_request_deserialization() {
        let json = r#"{
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {}
        }"#;

        let request: Result<JsonRpcRequest, _> = serde_json::from_str(json);
        assert!(request.is_ok());

        let request = request.unwrap();
        assert_eq!(request.jsonrpc, "2.0");
        assert_eq!(request.method, "initialize");
        assert!(request.params.is_some());
    }

    #[test]
    fn test_jsonrpc_response_serialization() {
        let response = JsonRpcResponse {
            jsonrpc: "2.0".to_string(),
            id: Some(json!(1)),
            result: Some(json!({"status": "ok"})),
            error: None,
        };

        let json = serde_json::to_string(&response);
        assert!(json.is_ok());

        let json_str = json.unwrap();
        assert!(json_str.contains("\"jsonrpc\":\"2.0\""));
        assert!(json_str.contains("\"status\":\"ok\""));
    }

    #[test]
    fn test_jsonrpc_error_serialization() {
        let response = JsonRpcResponse {
            jsonrpc: "2.0".to_string(),
            id: Some(json!(1)),
            result: None,
            error: Some(JsonRpcError {
                code: -32600,
                message: "Invalid request".to_string(),
                data: None,
            }),
        };

        let json = serde_json::to_string(&response);
        assert!(json.is_ok());

        let json_str = json.unwrap();
        assert!(json_str.contains("\"code\":-32600"));
        assert!(json_str.contains("Invalid request"));
    }

    #[test]
    fn test_handle_request_method_not_found() {
        let (mut server, _rx) = setup_test_server();
        let request = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(json!(1)),
            method: "nonexistent_method".to_string(),
            params: None,
        };

        let response = server.handle_request(request);
        assert!(response.error.is_some());

        let error = response.error.unwrap();
        assert_eq!(error.code, -32601);
        assert!(error.message.contains("Method not found"));
    }

    #[test]
    fn test_tool_definition() {
        let (server, _rx) = setup_test_server();
        let definition = server.tool_definition(
            "test_tool",
            "A test tool",
            json!({
                "type": "object",
                "properties": {
                    "param": {"type": "string"}
                }
            }),
        );

        assert_eq!(definition["name"], "test_tool");
        assert_eq!(definition["description"], "A test tool");
        assert!(definition["inputSchema"].is_object());
        assert_eq!(definition["inputSchema"]["type"], "object");
    }

    #[test]
    fn test_find_element_different_selectors() {
        let (mut server, _rx) = setup_test_server();
        spawn_resolver(&server, "null");

        // CSS selector
        let params = json!({
            "name": "find_element",
            "arguments": {
                "selector_type": "css",
                "selector": ".my-class"
            }
        });
        assert!(server.handle_tool_call(Some(params)).is_ok());

        // XPath selector
        let params = json!({
            "name": "find_element",
            "arguments": {
                "selector_type": "xpath",
                "selector": "//div[@class='my-class']"
            }
        });
        assert!(server.handle_tool_call(Some(params)).is_ok());

        // Text selector
        let params = json!({
            "name": "find_element",
            "arguments": {
                "selector_type": "text",
                "selector": "Click me"
            }
        });
        assert!(server.handle_tool_call(Some(params)).is_ok());
    }
}
