//! Model Context Protocol (MCP) server for browser control
//!
//! Tinker's tools for AI agents. The protocol itself is rmcp's (the official
//! Rust SDK): the running app serves it over streamable HTTP at `/mcp` on the
//! API port, and `tinker --mcp` serves it over stdio.

use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{broadcast, oneshot};
use tracing::{debug, error, info};

use crate::browser::{
    performance_view, ConsoleLevel, ConsoleMonitor, EventPlayer, NetworkMonitor, PerformanceMonitor,
    PerformanceView,
};
use crate::event::BrowserCommand;
use crate::api::{JsPending, VISUAL_WAIT};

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

/// A failed tool call: -32602 bad arguments, -32601 unknown tool, -32603 the
/// tool ran and failed (page error, timeout).
#[derive(Debug, Serialize)]
struct JsonRpcError {
    code: i32,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
}

/// Tinker's MCP tools, shared by the stdio and HTTP transports. Cheap to clone:
/// every field is a handle.
#[derive(Clone)]
pub struct McpServer {
    command_tx: broadcast::Sender<BrowserCommand>,
    /// Shared with the browser engine to await JavaScript results.
    pending_js: JsPending,
    next_js_id: Arc<AtomicU64>,
    /// The shared-display broker connection, made on first use.
    displays: Arc<tokio::sync::Mutex<Option<crate::display::DisplayClient>>>,
    /// Present when the server shares a process with a running engine. Without
    /// it, reads fall back to the fire-and-forget path.
    state: Option<BrowserState>,
}

impl McpServer {
    /// Create a new MCP server
    pub fn new(
        command_tx: broadcast::Sender<BrowserCommand>,
        pending_js: JsPending,
        next_js_id: Arc<AtomicU64>,
    ) -> Self {
        Self {
            command_tx,
            pending_js,
            next_js_id,
            displays: Arc::default(),
            state: None,
        }
    }

    /// Dispatch a result-bearing command and wait until the browser resolves
    /// the JavaScript result (or a 10s timeout elapses).
    async fn await_js(&self, make_command: impl FnOnce(u64) -> BrowserCommand) -> Result<String, String> {
        self.await_js_within(Duration::from_secs(10), make_command).await
    }

    /// `await_js`, giving the browser `wait` to answer.
    async fn await_js_within(
        &self,
        wait: Duration,
        make_command: impl FnOnce(u64) -> BrowserCommand,
    ) -> Result<String, String> {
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

        match tokio::time::timeout(wait, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("JavaScript result channel closed".to_string()),
            Err(_) => {
                if let Ok(mut pending) = self.pending_js.lock() {
                    pending.remove(&id);
                }
                Err(format!("Timed out after {} s waiting for the browser", wait.as_secs_f64()))
            }
        }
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

    /// The shared-display tools, over a broker connection made on first use.
    async fn display_tool(&self, tool: &str, arguments: &Value) -> Result<String, String> {
        use crate::display::{now_secs, DisplayClient, Priority, ScreenCommand};
        let client = {
            let mut slot = self.displays.lock().await;
            match slot.as_ref() {
                Some(client) => client.clone(),
                None => {
                    let url = crate::display::broker_url(None).ok_or(
                        "no display broker: set \"broker\" in ~/.tinker/settings.json (or TINKER_BROKER / AWSIP)",
                    )?;
                    let client = DisplayClient::connect(&url, &format!("tinker-mcp-{}", std::process::id())).await?;
                    *slot = Some(client.clone());
                    client
                }
            }
        };
        let by = arguments["by"].as_str().unwrap_or("mcp-agent").to_string();
        match tool {
            "displays" => {
                let site = arguments["site"].as_str().unwrap_or("");
                let now = now_secs();
                let lines: Vec<String> = client.screens().iter()
                    .filter(|s| site.is_empty() || s.screen == site || s.screen.starts_with(&format!("{}/", site)))
                    .map(|s| format!("{}  (views: {})", s.summary(now), s.views.join(", ")))
                    .collect();
                Ok(if lines.is_empty() { "no screens".to_string() } else { lines.join("\n") })
            }
            "show_on_display" => {
                let view = arguments["view"].as_str().ok_or("Missing required parameter: view")?;
                let priority = if arguments["priority"].as_str() == Some("alarm") { Priority::Alarm } else { Priority::Routine };
                let screen = client.show(
                    arguments["site"].as_str().unwrap_or(""),
                    arguments["screen"].as_str(),
                    view,
                    arguments["minutes"].as_u64(),
                    priority,
                    &by,
                ).await?;
                Ok(format!("showing {} on {} (held by {}; release_display when done)", view, screen, by))
            }
            _ => {
                let screen = arguments["screen"].as_str().ok_or("Missing required parameter: screen")?;
                let event = client.command(screen, ScreenCommand::Release { by: by.clone(), request: None }).await?;
                if event["accepted"] == true {
                    Ok(format!("released {}", screen))
                } else {
                    Err(format!("{} refused: {}", screen, event["reason"].as_str().unwrap_or("?")))
                }
            }
        }
    }

    /// Attach shared engine state so reads return real values instead of an
    /// acknowledgement. Call this when the server runs in-process with an engine.
    pub fn with_state(mut self, state: BrowserState) -> Self {
        self.state = Some(state);
        self
    }

    /// A read the engine answers from what it has collected (console, network,
    /// playback), for the REST API. None when `tool` isn't one.
    pub fn read_collected(&self, tool: &str, arguments: Value) -> Option<Result<Value, String>> {
        let reply = match self.try_local_read(tool, &arguments) {
            Ok(Some(reply)) => reply,
            Ok(None) => return None,
            Err(e) => return Some(Err(e.message)),
        };
        // try_local_read answers as an MCP tool result; hand back the value in it.
        let text = reply["content"][0]["text"].as_str().unwrap_or("null");
        Some(serde_json::from_str(text).map_err(|e| e.to_string()))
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
                // Uncaught errors and unhandled rejections are kept apart from
                // console calls; an agent checking a page wants both.
                json!({ "count": messages.len(), "messages": messages, "errors": monitor.get_errors() })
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
                    "speed": player.get_speed(),
                    "looping": player.is_looping(),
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
                "Create a new browser tab, optionally in its own cookie jar (macOS 14+). Answers the new tab's id and jar.",
                json!({
                    "type": "object",
                    "properties": {
                        "url": {
                            "type": "string",
                            "description": "The URL to open in the new tab"
                        },
                        "jar": {
                            "type": "string",
                            "description": "Cookie jar to open it in: any name (letters, digits, '-', '_', '.'). Tabs in the same jar share cookies and storage, and a jar is the store `tinker --profile NAME` uses; \"default\" is the default jar; \"temp\" makes a new, empty throwaway jar (temp-N, in the answer) that is deleted when its last tab closes. Omit for the window's own jar. A non-admin profile may use throwaway jars and its own (PROFILE, PROFILE.NAME)."
                        },
                        "seed": {
                            "type": "string",
                            "description": "A cookie fixture (cookies op fixture_save) to load into the jar before the page opens, e.g. a signed-in test user"
                        },
                        "window": {
                            "type": ["string", "number"],
                            "description": "Open it in a new window (\"new\") or window N (list_tabs shows each tab's window); omit for the focused window"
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
                "displays",
                "Shared screens (lab monitors running Tinker): one line each with what it shows, who holds it and when it was last used. Optionally only those under a site (site or site/room).",
                json!({ "type": "object", "properties": { "site": { "type": "string" } } }),
            ),
            self.tool_definition(
                "show_on_display",
                "Show a named view on the least recently used free screen under `site` (or on `screen`), held for `minutes`. Answers which screen. Views are names each screen knows (see `displays`); priority \"alarm\" may take a screen held for routine use. Release it when done.",
                json!({
                    "type": "object",
                    "properties": {
                        "view": { "type": "string" },
                        "site": { "type": "string", "description": "site or site/room; empty for any" },
                        "screen": { "type": "string", "description": "site/room/name, to pick the screen yourself" },
                        "minutes": { "type": "number", "description": "how long to hold it (60 at most)" },
                        "priority": { "type": "string", "enum": ["routine", "alarm"] },
                        "by": { "type": "string", "description": "your name as the holder; release with the same" }
                    },
                    "required": ["view"]
                }),
            ),
            self.tool_definition(
                "release_display",
                "Give a screen back; it returns to its home view.",
                json!({
                    "type": "object",
                    "properties": { "screen": { "type": "string" }, "by": { "type": "string" } },
                    "required": ["screen"]
                }),
            ),
            self.tool_definition(
                "cookies",
                "Tinker's cookie jar and site data. `op`: list (filter by domain/name/search; hide_values to leave values out), set (cookie {name, value, domain, path, expires unix secs, secure, http_only, same_site}), delete (by domain/exact_domain/name/path), clear (all, or one domain), sign_out (a domain's cookies plus its local storage, IndexedDB, caches), wipe (everything), export (snapshot; format tinker|playwright; full adds local storage), import (snapshot, replace), sites, rules (scope: effective rules for that scope), set_rule (domain, policy keep|session|block, scope), remove_rule (domain, scope), set_default (policy or null, scope), set_admin (profile, admin), sweep, fixture_save (name, full), fixture_load (name, replace), fixture_list, fixture_delete (name), diff (a, b: \"live\", a fixture name or a snapshot), events (since: cookie changes, no values). Domains cover their subdomains. Scopes: global (the default when omitted), default, ephemeral, this, profile:NAME; only admin profiles may change scopes other than their own. `jar` points a cookie op at a tab jar's store instead of the window's (a jar NAME, default, or a throwaway temp-N); a jar's cookies follow scope profile:NAME (throwaway: ephemeral). jars lists the jars; rename_jar (jar, to) renames one, keeping its sign-ins, rules and open tabs; delete_jar (jar) deletes a named jar's store and everything in it (no tabs may be open in it).",
                json!({
                    "type": "object",
                    "properties": {
                        "op": { "type": "string", "enum": ["list", "set", "delete", "clear", "sign_out", "wipe", "export", "import", "sites", "rules", "set_rule", "remove_rule", "set_default", "set_admin", "sweep", "fixture_save", "fixture_load", "fixture_list", "fixture_delete", "diff", "events", "jars", "rename_jar", "delete_jar"] },
                        "to": { "type": "string", "description": "rename_jar: the jar's new name" },
                        "jar": { "type": "string", "description": "the tab jar whose store the op works on; omit for the window's" },
                        "scope": { "type": "string" },
                        "full": { "type": "boolean" },
                        "a": { "description": "diff side: \"live\", a fixture name, or a snapshot" },
                        "b": { "description": "diff side: \"live\", a fixture name, or a snapshot" },
                        "since": { "type": "number" },
                        "profile": { "type": "string" },
                        "admin": { "type": "boolean" },
                        "domain": { "type": "string" },
                        "exact_domain": { "type": "string" },
                        "name": { "type": "string" },
                        "path": { "type": "string" },
                        "search": { "type": "string" },
                        "hide_values": { "type": "boolean" },
                        "cookie": { "type": "object" },
                        "format": { "type": "string", "enum": ["tinker", "playwright"] },
                        "snapshot": { "description": "a Tinker snapshot, a Playwright storageState, or an array of cookies" },
                        "replace": { "type": "boolean" },
                        "policy": { "type": ["string", "null"], "enum": ["keep", "session", "block", null] }
                    },
                    "required": ["op"]
                }),
            ),
            self.tool_definition(
                "compare",
                "Compare runs, for multi-user and regression testing. In a mirroring split, every pane is snapshotted after each action (the controls on the page by role and name, API calls, console errors, named values, a screenshot) and compared with the pane that led, then optionally with the same step of an earlier run. `op`: start (on the split on screen, `users` naming its panes in order; or with `users` (2-3 cookie fixture names) and `url`, a pane per user opened at `url` in a throwaway jar signed in from that fixture, then split; `spec`: masks, regions, allowances, ignore_requests, visual, settle; `name`; `baseline`: an earlier run's id), checkpoint (`label`: snapshot now as a step of its own), stop (ends the run and writes its report), status, list (`limit`), report (`id`, default the latest: each step's verdict and what differed unexpectedly), open (`id`: the report in a new tab), replay (`id`: a saved run's steps replayed into new panes, the same users from their fixtures or `users` at `url`, each step compared with the saved run's; hands off the panes until status says it's done). Runs are kept in ~/.tinker/runs, owner-only: screenshots are masked first; request bodies, query values and secret fields are never kept.",
                json!({
                    "type": "object",
                    "properties": {
                        "op": { "type": "string", "enum": ["start", "checkpoint", "stop", "status", "list", "report", "open", "replay"] },
                        "users": { "type": "array", "items": { "type": "string" }, "description": "start: cookie fixture names, one pane each (2 or 3)" },
                        "url": { "type": "string", "description": "start: the page the users' panes open at" },
                        "spec": { "type": "object", "description": "start: {name, url, users: [{name, fixture, role}], masks: [css], regions: [{name, selector, expect: same|differ|any}], allow: [{id, why, role, user, check, lacks, extra, api, status, region, route, key}], ignore_requests, visual: {tolerance, threshold, cross_pane}, settle: {quiet_ms, timeout_ms}}" },
                        "name": { "type": "string" },
                        "baseline": { "type": "string", "description": "start: compare each step with this earlier run's same step" },
                        "window": { "type": "number" },
                        "label": { "type": "string", "description": "checkpoint: the step's name" },
                        "limit": { "type": "number" },
                        "id": { "type": "string", "description": "report/open: a run id from list" }
                    },
                    "required": ["op"]
                }),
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
                "Run JavaScript in the active tab's page and return its value (the last expression's). A returned Promise is awaited, so use `fetch(...).then(...)` or `(async () => { ...; return value })()` to wait for async work (10s limit).",
                json!({
                    "type": "object",
                    "properties": {
                        "script": {
                            "type": "string",
                            "description": "JavaScript to run; its completion value (or what its Promise resolves to) is returned as JSON"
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
                "Save the page as the named baseline for run_visual_test; answers {name, path, width, height} once it is written",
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
                "Compare the page with the named baseline; answers {name, passed, percent, tolerance, max, differing_pixels, total_pixels, diff}, diff being the path of an image with the changed pixels in red (null when none changed)",
                json!({
                    "type": "object",
                    "properties": {
                        "test_name": {
                            "type": "string",
                            "description": "Name of the visual test"
                        },
                        "tolerance": {
                            "type": "number",
                            "description": "How different one pixel must be to count as changed (0.0 to 1.0, default 0.1)"
                        },
                        "max": {
                            "type": "number",
                            "description": "Percent of pixels allowed to change before the test fails (default 0.5)"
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
                "Get memory usage for the current page: DOM node count; JS heap where the engine reports it (Chromium), else null; the event listener count is always null (no page API counts listeners)",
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
                "Get the current playback state: state, position and duration (ms), event index and count, speed, looping",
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
    async fn handle_tool_call(&self, params: Option<Value>) -> Result<Value, JsonRpcError> {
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

        // Argument names, not values: those carry typed text, scripts, cookie values and
        // compare specs.
        let names: Vec<&str> = arguments.as_object().map(|args| args.keys().map(String::as_str).collect()).unwrap_or_default();
        debug!("Tool call: {} ({})", tool_name, names.join(", "));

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
                let jar = match arguments["jar"].as_str() {
                    Some(jar) => Some(crate::browser::cookies::check_jar(jar).map_err(|e| JsonRpcError {
                        code: -32602,
                        message: e,
                        data: None,
                    })?),
                    None => None,
                };
                let url = url.to_string();
                let seed = arguments["seed"].as_str().map(str::to_string);
                let window = match &arguments["window"] {
                    Value::String(w) => Some(w.clone()),
                    Value::Number(n) => Some(n.to_string()),
                    _ => None,
                };
                return self.js_tool_response(
                    self.await_js(move |id| BrowserCommand::CreateTab { url, jar, seed, window, reply: Some(id) }).await
                );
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
            // Measured in the page when asked, not read from a store.
            "get_core_web_vitals" | "get_memory_metrics" | "get_performance_summary" => {
                let view = match tool_name {
                    "get_core_web_vitals" => PerformanceView::CoreWebVitals,
                    "get_memory_metrics" => PerformanceView::Memory,
                    _ => PerformanceView::Summary,
                };
                let report = self.await_js(|id| BrowserCommand::CollectPerformanceMetrics { id }).await
                    .and_then(|raw| serde_json::from_str::<Value>(&raw).map_err(|e| e.to_string()));
                return self.js_tool_response(report.map(|metrics| performance_view(&metrics, view).to_string()));
            }
            "displays" | "show_on_display" | "release_display" => {
                return self.js_tool_response(self.display_tool(tool_name, &arguments).await);
            }
            "list_tabs" => {
                return self.js_tool_response(
                    self.await_js(|id| BrowserCommand::ListTabs { id }).await
                );
            }
            "cookies" => {
                let request = arguments.clone();
                return self.js_tool_response(
                    self.await_js(|id| BrowserCommand::Cookies { id, request }).await
                );
            }
            "compare" => {
                let request = arguments.clone();
                return self.js_tool_response(
                    self.await_js(|id| BrowserCommand::Compare { id, request }).await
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
                let shot = self.await_js(|id| BrowserCommand::TakeScreenshot { id, options }).await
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
                    self.await_js(|id| BrowserCommand::FindElement { id, selector }).await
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
                    self.await_js(|id| BrowserCommand::InteractElement { id, selector, interaction }).await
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
                    self.await_js(|id| BrowserCommand::InteractElement { id, selector, interaction }).await
                );
            }
            "get_page_info" => {
                return self.js_tool_response(
                    self.await_js(|id| BrowserCommand::GetPageInfo { id }).await
                );
            }
            "execute_javascript" => {
                let script = arguments["script"].as_str().ok_or_else(|| JsonRpcError {
                    code: -32602,
                    message: "Missing required parameter: script".to_string(),
                    data: None,
                })?.to_string();
                return self.js_tool_response(
                    self.await_js(|id| BrowserCommand::ExecuteJavaScript { id, script }).await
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
                BrowserCommand::SaveRecording { path: path.to_string(), id: None }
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
                    })?
                    .to_string();
                return self.js_tool_response(
                    self.await_js_within(VISUAL_WAIT, |id| BrowserCommand::CreateBaseline { test_name, options: None, id: Some(id) }).await
                );
            }
            // A failed comparison is a verdict (`passed: false`), not an error.
            "run_visual_test" => {
                let test_name = arguments["test_name"]
                    .as_str()
                    .ok_or_else(|| JsonRpcError {
                        code: -32602,
                        message: "Missing required parameter: test_name".to_string(),
                        data: None,
                    })?
                    .to_string();
                let tolerance = arguments["tolerance"].as_f64().unwrap_or(0.1);
                let max = arguments["max"].as_f64();
                return self.js_tool_response(
                    self.await_js_within(VISUAL_WAIT, |id| BrowserCommand::RunVisualTest { test_name, tolerance, options: None, max, id: Some(id) }).await
                );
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

    /// Create a tool definition
    fn tool_definition(&self, name: &str, description: &str, input_schema: Value) -> Value {
        json!({
            "name": name,
            "description": description,
            "inputSchema": input_schema
        })
    }
}

// ---- The protocol, by rmcp ------------------------------------------------

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ErrorCode, ErrorData, Implementation,
    InitializeResult, ListToolsResult, PaginatedRequestParams, ProtocolVersion, ServerCapabilities,
};
use std::borrow::Cow;

/// The newest MCP revision Tinker speaks. rmcp 3.13 also accepts 2026-07-28
/// (no `initialize`; the version rides on each request), but its results
/// lack the `resultType` that revision requires, so Claude Code rejected
/// tools/list ("missing required resultType", 2026-12-13). Capped here, a
/// 2026 client is told the versions Tinker supports and falls back to the
/// `initialize` handshake. Raise it when rmcp sends `resultType`.
const MAX_PROTOCOL: ProtocolVersion = ProtocolVersion::V_2025_11_25;
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::{
    session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
};
use rmcp::RoleServer;

const INSTRUCTIONS: &str = "Tinker is a browser you can drive: navigate, read the page \
(get_page_info, execute_javascript, find_element), act on it (click_element, type_text), and \
manage tabs (list_tabs, create_tab, switch_tab, go_back). Page tools act on the active tab and \
return the page's answer; tool calls that only queue an action say so.";

impl rmcp::ServerHandler for McpServer {
    fn get_info(&self) -> InitializeResult {
        InitializeResult::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("tinker", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(ProtocolVersion::known_up_to(&MAX_PROTOCOL))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let tools = self.handle_tools_list().map_err(protocol_error)?;
        serde_json::from_value(tools).map_err(|e| ErrorData::internal_error(e.to_string(), None))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let arguments = request.arguments.map(Value::Object).unwrap_or_else(|| json!({}));
        let params = json!({ "name": request.name, "arguments": arguments });
        let value = match self.handle_tool_call(Some(params)).await {
            Ok(value) => value,
            // A bad call is the caller's mistake: answer with a protocol error.
            Err(e) if e.code == -32602 || e.code == -32601 => return Err(protocol_error(e)),
            // A tool that ran and failed (the page threw, timed out) is a result
            // the agent should read and act on.
            Err(e) => json!({ "content": [{ "type": "text", "text": e.message }], "isError": true }),
        };
        serde_json::from_value::<CallToolResult>(value)
            .map(Into::into)
            .map_err(|e| ErrorData::internal_error(format!("Bad tool result: {}", e), None))
    }
}

fn protocol_error(e: JsonRpcError) -> ErrorData {
    ErrorData::new(ErrorCode(e.code), e.message, e.data)
}

impl McpServer {
    /// Serve MCP over stdin/stdout until the client closes stdin.
    pub async fn serve_stdio(self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use rmcp::service::ServerInitializeError;
        use rmcp::ServiceExt;
        // The caller logs these, and two would carry a client's words: this one's text is the
        // client's whole message (a response or error sent where initialize belonged), and a
        // panic's is its payload.
        let running = self.serve(rmcp::transport::stdio()).await.map_err(|e| match e {
            ServerInitializeError::ExpectedInitializeRequest(_) => "the client sent a response where initialize belonged".into(),
            e => Box::<dyn std::error::Error + Send + Sync>::from(e),
        })?;
        running.waiting().await.map_err(|e| {
            if e.is_panic() {
                "the MCP session's task panicked".into()
            } else {
                Box::<dyn std::error::Error + Send + Sync>::from(e)
            }
        })?;
        Ok(())
    }

    /// The streamable HTTP endpoint the API server mounts at `/mcp`. rmcp only
    /// accepts loopback Host headers (DNS rebinding), and any request carrying
    /// an Origin header is refused: MCP clients don't send one, browser pages
    /// always do, and no web page should drive the signed-in browser.
    pub fn http_service(self) -> StreamableHttpService<McpServer, LocalSessionManager> {
        StreamableHttpService::new(
            move || Ok(self.clone()),
            Arc::new(LocalSessionManager::default()),
            StreamableHttpServerConfig::default().enforce_origin_validation(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::broadcast;

    fn setup_test_server() -> (McpServer, broadcast::Receiver<BrowserCommand>) {
        let (command_tx, command_rx) = broadcast::channel(100);
        let pending_js = Arc::new(Mutex::new(HashMap::new()));
        let next_js_id = Arc::new(AtomicU64::new(1));
        (McpServer::new(command_tx, pending_js, next_js_id), command_rx)
    }

    #[test]
    fn speaks_up_to_2025_11_25_not_2026() {
        let (server, _rx) = setup_test_server();
        let versions = rmcp::ServerHandler::supported_protocol_versions(&server);
        assert!(versions.contains(&ProtocolVersion::V_2025_11_25));
        assert!(versions.contains(&ProtocolVersion::V_2025_06_18));
        assert!(!versions.contains(&ProtocolVersion::V_2026_07_28));
    }

    /// Run a tool call to completion, as a transport would.
    fn call(server: &McpServer, params: Value) -> Result<Value, JsonRpcError> {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(server.handle_tool_call(Some(params)))
    }

    /// Stand in for the browser once: answer the next pending request with
    /// `value`, then stop. Unlike spawn_resolver, it can't answer a later
    /// call in the same test with this call's value.
    fn spawn_resolver_once(server: &McpServer, value: &str) {
        let pending = server.pending_js.clone();
        let value = value.to_string();
        std::thread::spawn(move || {
            for _ in 0..1000 {
                if let Ok(mut guard) = pending.lock() {
                    if let Some(id) = guard.keys().next().copied() {
                        if let Some(tx) = guard.remove(&id) {
                            let _ = tx.send(Ok(value));
                        }
                        return;
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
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
        assert!(tool_names.contains(&"cookies"));
        assert!(tool_names.contains(&"compare"));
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

        let result = call(&server, params);
        assert!(result.is_ok());

        let response = result.unwrap();
        assert!(response["content"].is_array());
        let content = &response["content"][0];
        assert_eq!(content["type"], "text");
        assert!(content["text"].as_str().unwrap().contains("navigate"));
    }

    #[test]
    fn a_tool_call_is_logged_by_its_argument_names() {
        let (server, mut rx) = setup_test_server();
        let params = json!({ "name": "navigate", "arguments": { "url": "https://x.test/start?token=s3cret" } });
        let mut result = None;
        let out = crate::logging::capture_logs(Some("trace"), || result = Some(call(&server, params)));
        assert!(result.unwrap().is_ok());
        assert!(matches!(rx.try_recv(), Ok(BrowserCommand::Navigate { .. })));
        assert!(out.contains("Tool call: navigate (url)"), "{out}");
        assert!(!out.contains("s3cret") && !out.contains("x.test"), "{out}");
    }

    #[test]
    fn test_missing_tool_name() {
        let (mut server, _rx) = setup_test_server();
        let params = json!({
            "arguments": {
                "url": "https://example.com"
            }
        });

        let result = call(&server, params);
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

        let result = call(&server, params);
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

        let result = call(&server, params);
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

        let result = call(&server, params);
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

        let result = call(&server, params);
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

        let result = call(&server, params);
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

        let result = call(&server, params).unwrap();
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
            McpServer::new(command_tx, pending_js, next_js_id).with_state(state.clone()),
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
        let result = call(&server, params).unwrap();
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
        let result = call(&server, params).unwrap();
        let text = result["content"][0]["text"].as_str().unwrap();

        assert!(text.contains("boom"), "error message missing: {}", text);
        assert!(!text.contains("chatter"), "filter did not exclude lower level: {}", text);
    }

    #[test]
    fn test_playback_state_read_returns_position_not_ack() {
        let (mut server, _state, _rx) = setup_server_with_state();

        let params = json!({ "name": "get_playback_state", "arguments": {} });
        let result = call(&server, params).unwrap();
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
        let result = call(&server, params).unwrap();
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("sent successfully"), "expected an ack, got: {}", text);
    }

    /// Without state the server must still work, just without real reads.
    #[test]
    fn test_reads_fall_back_to_ack_without_state() {
        let (mut server, _rx) = setup_test_server();

        let params = json!({ "name": "get_console_logs", "arguments": {} });
        let result = call(&server, params).unwrap();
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
            assert!(call(&server, params).is_ok(), "{} failed", tool);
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
        assert!(call(&server, params).is_ok());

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
        assert!(call(&server, params).is_err());
    }

    #[test]
    fn test_step_playback_direction() {
        let (mut server, mut rx) = setup_test_server();

        // Explicit backward
        let params = json!({
            "name": "step_playback",
            "arguments": { "direction": "backward" }
        });
        assert!(call(&server, params).is_ok());
        assert_eq!(
            std::mem::discriminant(&rx.try_recv().unwrap()),
            std::mem::discriminant(&BrowserCommand::StepBackward)
        );

        // Omitted direction defaults to forward
        let params = json!({ "name": "step_playback", "arguments": {} });
        assert!(call(&server, params).is_ok());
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
        assert!(call(&server, params).is_err());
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
            assert!(call(&server, params).is_ok(), "{} failed", tool);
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
        assert!(call(&server, params).is_ok());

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
        assert!(call(&server, params).is_ok());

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
        ] {
            let params = json!({ "name": tool, "arguments": {} });
            assert!(call(&server, params).is_ok(), "{} failed", tool);
            let sent = rx.try_recv().expect("no command was broadcast");
            assert_eq!(
                std::mem::discriminant(&sent),
                std::mem::discriminant(&expected),
                "{} dispatched the wrong command",
                tool
            );
        }
    }

    /// Performance reads run the collection script in the page and answer with
    /// the part asked for.
    #[test]
    fn test_performance_reads_measure_the_page() {
        let (server, mut rx) = setup_test_server();
        spawn_resolver(&server, r#"{"coreWebVitals":{"lcp":812.5},"memory":{"used_js_heap_size":1024},"resourceTimings":[{},{}]}"#);

        let vitals = call(&server, json!({ "name": "get_core_web_vitals", "arguments": {} })).unwrap();
        assert!(matches!(rx.try_recv(), Ok(BrowserCommand::CollectPerformanceMetrics { .. })));
        let text = vitals["content"][0]["text"].as_str().unwrap();
        assert_eq!(serde_json::from_str::<Value>(text).unwrap()["lcp"], 812.5);

        let summary = call(&server, json!({ "name": "get_performance_summary", "arguments": {} })).unwrap();
        let text = summary["content"][0]["text"].as_str().unwrap();
        assert_eq!(serde_json::from_str::<Value>(text).unwrap()["resourceCount"], 2);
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
        let result = call(&server, params);
        assert!(result.is_ok());

        // Get stats
        let params = json!({
            "name": "get_network_stats",
            "arguments": {}
        });
        let result = call(&server, params);
        assert!(result.is_ok());

        // Stop monitoring
        let params = json!({
            "name": "stop_network_monitoring",
            "arguments": {}
        });
        let result = call(&server, params);
        assert!(result.is_ok());
    }

    /// The visual tools wait for the browser and return what it answered; a
    /// failed comparison comes back as a result (`passed: false`), not an error.
    #[test]
    fn visual_tools_return_the_baseline_and_the_verdict() {
        let (server, mut rx) = setup_test_server();

        spawn_resolver_once(&server, r#"{"name":"homepage","path":"/shots/baseline_homepage.png","width":800,"height":600}"#);
        let params = json!({ "name": "create_visual_baseline", "arguments": { "test_name": "homepage" } });
        let baseline = call(&server, params).expect("create_visual_baseline answers");
        assert!(baseline["content"][0]["text"].as_str().unwrap().contains("baseline_homepage.png"));
        assert!(matches!(rx.try_recv(), Ok(BrowserCommand::CreateBaseline { id: Some(_), .. })));

        spawn_resolver_once(&server, r#"{"name":"homepage","passed":false,"percent":2.0,"diff":"/shots/diff_homepage.png"}"#);
        let params = json!({
            "name": "run_visual_test",
            "arguments": { "test_name": "homepage", "tolerance": 0.05, "max": 1.0 }
        });
        let verdict = call(&server, params).expect("a failed comparison is still an answer");
        let verdict: Value = serde_json::from_str(verdict["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(verdict["passed"], false);
        assert_eq!(verdict["diff"], "/shots/diff_homepage.png");
        match rx.try_recv() {
            Ok(BrowserCommand::RunVisualTest { test_name, tolerance, max, id, .. }) => {
                assert_eq!(test_name, "homepage");
                assert_eq!(tolerance, 0.05);
                assert_eq!(max, Some(1.0));
                assert!(id.is_some());
            }
            other => panic!("expected RunVisualTest, got {:?}", other),
        }

        // No name: refused before anything is asked of the browser.
        let params = json!({ "name": "run_visual_test", "arguments": {} });
        assert_eq!(call(&server, params).unwrap_err().code, -32602);
        assert!(rx.try_recv().is_err());
    }

    /// A browser that doesn't answer in time: the tool says how long it
    /// waited, and the slot it waited on is freed.
    #[test]
    fn an_unanswered_tool_times_out_saying_how_long_it_waited() {
        let (server, _rx) = setup_test_server();
        let asked = |id| BrowserCommand::CreateBaseline { test_name: "home".to_string(), options: None, id: Some(id) };
        let err = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(server.await_js_within(Duration::from_millis(50), asked))
            .unwrap_err();
        assert_eq!(err, "Timed out after 0.05 s waiting for the browser");
        assert!(server.pending_js.lock().unwrap().is_empty());
    }

    #[test]
    fn test_tab_management_tools() {
        let (mut server, mut rx) = setup_test_server();

        // Create tab: answered with the tab the browser made. Where there are
        // no jars the call is refused before anything is asked of the browser.
        let jars = crate::browser::cookies::profiles_supported();
        if jars {
            spawn_resolver_once(&server, r#"{"id":1,"url":"https://example.com","jar":"temp-1"}"#);
        }
        let params = json!({
            "name": "create_tab",
            "arguments": {
                "url": "https://example.com",
                "jar": "temp",
                "seed": "signed-in"
            }
        });
        let result = call(&server, params);
        if jars {
            let result = result.expect("create_tab answers");
            assert!(result["content"][0]["text"].as_str().unwrap().contains(r#""jar":"temp-1""#));
            match rx.try_recv() {
                Ok(BrowserCommand::CreateTab { url, jar, seed, reply, .. }) => {
                    assert_eq!(url, "https://example.com");
                    assert_eq!(jar.as_deref(), Some("temp"));
                    assert_eq!(seed.as_deref(), Some("signed-in"));
                    assert!(reply.is_some());
                }
                other => panic!("expected CreateTab, got {:?}", other),
            }
        } else {
            // No per-tab jars here (before macOS 14, Windows, Linux): refused
            // up front, nothing sent to the browser.
            let err = result.expect_err("jars aren't available here");
            assert!(err.message.contains("cookie jars need macOS 14"), "{}", err.message);
            assert!(rx.try_recv().is_err());
        }

        // A plain tab works everywhere.
        spawn_resolver_once(&server, r#"{"id":2,"url":"https://example.org","jar":null}"#);
        let params = json!({ "name": "create_tab", "arguments": { "url": "https://example.org" } });
        let result = call(&server, params).expect("create_tab answers");
        assert!(result["content"][0]["text"].as_str().unwrap().contains(r#""id":2"#));

        // Switch tab
        let params = json!({
            "name": "switch_tab",
            "arguments": {
                "id": 1
            }
        });
        let result = call(&server, params);
        assert!(result.is_ok());

        // Close tab
        let params = json!({
            "name": "close_tab",
            "arguments": {
                "id": 1
            }
        });
        let result = call(&server, params);
        assert!(result.is_ok());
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
        assert!(call(&server, params).is_ok());

        // XPath selector
        let params = json!({
            "name": "find_element",
            "arguments": {
                "selector_type": "xpath",
                "selector": "//div[@class='my-class']"
            }
        });
        assert!(call(&server, params).is_ok());

        // Text selector
        let params = json!({
            "name": "find_element",
            "arguments": {
                "selector_type": "text",
                "selector": "Click me"
            }
        });
        assert!(call(&server, params).is_ok());
    }
}
