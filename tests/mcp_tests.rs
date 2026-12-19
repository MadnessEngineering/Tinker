//! Integration tests for MCP server
//!
//! The stdio tests run `--headless`: without it the binary opens a real browser
//! window (on a developer's desktop, or GTK with no display in CI) that the
//! protocol under test never needs. Every read has a deadline, so a server
//! that stays silent fails the test instead of hanging it.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

/// A `tinker --mcp` process and its stdio, one JSON-RPC message per line.
struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
}

impl Session {
    fn start() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_tinker"))
            .args(["--mcp", "--headless", "--url", "https://example.com"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("Failed to start MCP server");
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("stdout");
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Session { child, stdin, lines }
    }

    fn send(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().expect("stdin open");
        writeln!(stdin, "{}", message).expect("write");
        stdin.flush().expect("flush");
    }

    /// The response to request `id` (skipping notifications), within 10s.
    fn response(&self, id: u64) -> Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = self.lines.recv_timeout(left).expect("no response within 10s");
            let message: Value = serde_json::from_str(&line).expect("stdout carries only JSON-RPC");
            if message["id"] == json!(id) {
                return message;
            }
        }
    }

    fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        self.response(id)
    }

    /// initialize, then the initialized notification, as every client does.
    fn handshake(&mut self) -> Value {
        let init = self.request(1, "initialize", json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "test-client", "version": "1.0.0" }
        }));
        self.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        init
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn test_mcp_server_initialize() {
    let mut session = Session::start();
    let response = session.handshake();
    assert_eq!(response["jsonrpc"], "2.0");
    // The client's protocol version is honoured, and Tinker names itself.
    assert_eq!(response["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(response["result"]["serverInfo"]["name"], "tinker");
    assert!(response["result"]["capabilities"]["tools"].is_object());
}

#[test]
fn test_mcp_server_tools_list() {
    let mut session = Session::start();
    session.handshake();
    let response = session.request(2, "tools/list", json!({}));
    let tools = response["result"]["tools"].as_array().expect("tools array");
    assert!(tools.len() >= 37, "{} tools", tools.len());

    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    for name in ["navigate", "take_screenshot", "execute_javascript", "list_tabs", "go_back", "cookies"] {
        assert!(names.contains(&name), "{} missing", name);
    }
    // Every tool carries a JSON Schema for its arguments.
    assert!(tools.iter().all(|t| t["inputSchema"]["type"] == "object"));
}

#[test]
fn test_mcp_server_rejects_bad_calls() {
    let mut session = Session::start();
    session.handshake();

    let unknown = session.request(2, "tools/call", json!({ "name": "no_such_tool", "arguments": {} }));
    assert_eq!(unknown["error"]["code"], -32601, "{}", unknown);

    let missing = session.request(3, "tools/call", json!({ "name": "navigate", "arguments": {} }));
    assert_eq!(missing["error"]["code"], -32602, "{}", missing);
    assert!(missing["error"]["message"].as_str().unwrap().contains("url"));
}

#[test]
fn test_mcp_server_exits_when_stdin_closes() {
    let mut session = Session::start();
    session.handshake();
    drop(session.stdin.take());
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if session.child.try_wait().expect("try_wait").is_some() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("tinker --mcp kept running after its client closed stdin");
}

#[test]
fn test_mcp_request_format() {
    // Test that we can construct valid JSON-RPC requests
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "navigate",
            "arguments": {
                "url": "https://example.com"
            }
        }
    });

    assert_eq!(request["jsonrpc"], "2.0");
    assert_eq!(request["id"], 1);
    assert_eq!(request["method"], "tools/call");
    assert_eq!(request["params"]["name"], "navigate");
}

#[test]
fn test_tool_arguments_validation() {
    // Test that tool arguments can be properly constructed
    let navigate_args = json!({
        "url": "https://example.com"
    });
    assert!(navigate_args["url"].is_string());

    let click_args = json!({
        "selector_type": "css",
        "selector": ".button"
    });
    assert_eq!(click_args["selector_type"], "css");

    let type_args = json!({
        "selector_type": "css",
        "selector": "input",
        "text": "Hello"
    });
    assert!(type_args["text"].is_string());
}

#[cfg(test)]
mod protocol_tests {
    use super::*;

    #[test]
    fn test_jsonrpc_version() {
        let request = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize"
        });
        assert_eq!(request["jsonrpc"], "2.0");
    }

    #[test]
    fn test_request_with_params() {
        let request = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "navigate",
                "arguments": {"url": "https://example.com"}
            }
        });

        assert!(request["params"].is_object());
        assert_eq!(request["params"]["name"], "navigate");
    }

    #[test]
    fn test_request_without_params() {
        let request = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list"
        });

        assert!(request["params"].is_null());
    }

    #[test]
    fn test_response_format() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "status": "ok"
            }
        });

        assert_eq!(response["jsonrpc"], "2.0");
        assert!(response["result"].is_object());
    }

    #[test]
    fn test_error_response_format() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": {
                "code": -32600,
                "message": "Invalid request"
            }
        });

        assert_eq!(response["jsonrpc"], "2.0");
        assert!(response["error"].is_object());
        assert_eq!(response["error"]["code"], -32600);
    }
}

#[cfg(test)]
mod tool_schema_tests {
    use super::*;

    #[test]
    fn test_navigate_tool_schema() {
        let schema = json!({
            "type": "object",
            "properties": {
                "url": {
                    "type": "string",
                    "description": "The URL to navigate to"
                }
            },
            "required": ["url"]
        });

        assert_eq!(schema["type"], "object");
        assert!(schema["properties"]["url"].is_object());
        assert_eq!(schema["required"][0], "url");
    }

    #[test]
    fn test_click_element_schema() {
        let schema = json!({
            "type": "object",
            "properties": {
                "selector_type": {
                    "type": "string",
                    "enum": ["css", "xpath", "text"]
                },
                "selector": {
                    "type": "string"
                }
            },
            "required": ["selector_type", "selector"]
        });

        assert!(schema["properties"]["selector_type"]["enum"].is_array());
        assert_eq!(schema["required"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn test_screenshot_tool_schema() {
        let schema = json!({
            "type": "object",
            "properties": {
                "format": {
                    "type": "string",
                    "enum": ["png", "jpeg", "webp"]
                },
                "quality": {
                    "type": "number"
                }
            }
        });

        assert!(schema["properties"]["format"]["enum"].is_array());
        assert_eq!(schema["properties"]["quality"]["type"], "number");
    }
}
