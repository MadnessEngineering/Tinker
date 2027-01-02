# MCP Server Documentation

## Overview

Tinker's MCP server lets AI agents like Claude drive the browser. The protocol
is handled by [rmcp](https://github.com/modelcontextprotocol/rust-sdk), the
official Rust SDK; Tinker supplies the tools.

## Connecting

**Streamable HTTP, from the running app** (the usual way). Whenever the API is
on (the installed app always has it), MCP is served at `/mcp` on the API port:

```bash
claude mcp add --transport http tinker http://127.0.0.1:3003/mcp
```

The agent drives the window you have open, signed in as you.

**Stdio, a Tinker of its own.** For clients that launch their server:

```bash
cargo run -- --mcp --url https://example.com
```

Logs go to stderr so they never corrupt the stream (filtered, redacted and
capped as any run's: [Logs](getting-started.md#logs)), and it serves until the
client closes stdin. `--mcp` starts its own browser window. With `--headless`
you get the protocol without a page: `initialize` and `tools/list` work, but
page tools time out after 10s because no webview is running to answer them.

**Who may connect.** The API, `/mcp` included, answers local tools only: it
refuses a Host that isn't loopback (DNS rebinding) and any request carrying an
`Origin` header (every web page's cross-origin request and WebSocket has one;
MCP clients, `tinker ctl` and curl send none).

## Protocol

Standard MCP over JSON-RPC 2.0: `initialize`, then `notifications/initialized`,
then `tools/list` and `tools/call`. Over HTTP, send
`Accept: application/json, text/event-stream` and echo the `Mcp-Session-Id`
header from the initialize response.

### Request Format

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "tools/call",
  "params": {
    "name": "navigate",
    "arguments": {
      "url": "https://example.com"
    }
  }
}
```

### Response Format

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "result": {
    "content": [{
      "type": "text",
      "text": "Command 'navigate' sent successfully"
    }]
  }
}
```

Actions reply with that acknowledgement; it confirms the command was queued, not
that it succeeded. Reads return data instead:

| Tools | Answered by | Returns |
|---|---|---|
| `get_page_info`, `execute_javascript`, `find_element`, `click_element`, `type_text` | The page, via the JS bridge (10s timeout) | The value as JSON text, or an `isError` result with the page's error |
| `take_screenshot` | WKWebView snapshot (macOS) or WebView2 DevTools (Windows) | An MCP `image` block the agent can look at |
| `get_core_web_vitals`, `get_memory_metrics`, `get_performance_summary` | The page, measured on request (10s timeout) | JSON text |
| `create_visual_baseline`, `run_visual_test` | The engine's snapshot and pixel comparison (30s timeout) | JSON text: the baseline's path and size; the verdict, percent changed and diff image path |
| `get_console_logs` (messages and `errors`), `get_network_stats`, `export_network_har`, `get_playback_state` | What the engine has collected from the pages | JSON text |
| `list_tabs` | The engine, on its UI thread (10s timeout) | JSON text |
| `displays`, `show_on_display`, `release_display` | The shared-display screens over MQTT ([displays](displays.md)) | A line per screen, or which screen took the view |

Every page reports its console (calls, uncaught errors, unhandled rejections)
from its first line, and its fetch/XHR traffic (method, URL, status, size and
type, never headers or bodies) while network monitoring is on. Performance
reads run in the page when asked. A metric the engine doesn't report is null:
CLS and JS heap size in WebKit on macOS; FID and INP come only from real input,
never from scripted clicks.

## Available Methods

### initialize

Initialize the MCP connection.

**Request:**
```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "initialize",
  "params": {
    "protocolVersion": "2024-11-05",
    "capabilities": {},
    "clientInfo": {
      "name": "my-client",
      "version": "1.0.0"
    }
  }
}
```

### tools/list

List all available browser control tools.

**Request:**
```json
{
  "jsonrpc": "2.0",
  "id": 2,
  "method": "tools/list"
}
```

**Response:**
```json
{
  "jsonrpc": "2.0",
  "id": 2,
  "result": {
    "tools": [
      {
        "name": "navigate",
        "description": "Navigate the browser to a URL",
        "inputSchema": { ... }
      },
      ...
    ]
  }
}
```

### tools/call

Execute a browser control tool.

**Request:**
```json
{
  "jsonrpc": "2.0",
  "id": 3,
  "method": "tools/call",
  "params": {
    "name": "navigate",
    "arguments": {
      "url": "https://rust-lang.org"
    }
  }
}
```

## Available Tools

### Navigation & Tab Management

#### navigate
Navigate the browser to a URL.

**Arguments:**
- `url` (string, required): The URL to navigate to

#### create_tab
Create a new browser tab.

**Arguments:**
- `url` (string, required): The URL to open in the new tab

#### close_tab
Close a browser tab.

**Arguments:**
- `id` (number, required): The tab ID to close

#### list_tabs
Open tabs in order: `[{id, url, title, active}]`.

#### go_back / go_forward / reload
Step through, or reload, the active tab's own history. Actions: they
acknowledge, and the tab's URL follows once the page lands.

#### switch_tab
Switch to a different tab.

**Arguments:**
- `id` (number, required): The tab ID to switch to

### Visual Testing

#### take_screenshot
Capture a screenshot of the current page.

**Arguments:**
- `format` (string, optional): Image format (png, jpeg, webp)
- `quality` (number, optional): Image quality for JPEG (0-100)

#### create_visual_baseline
Save the page as the named baseline. Answers `{name, path, width, height}` once it is written.

**Arguments:**
- `test_name` (string, required): Name of the visual test

#### run_visual_test
Compare the page with the named baseline. Answers `{name, passed, percent, tolerance, max,
differing_pixels, total_pixels, diff}`; `diff` is the path of an image with the changed pixels in
red, null when none changed. A failed comparison is still an answer, not an error.

**Arguments:**
- `test_name` (string, required): Name of the visual test
- `tolerance` (number, optional): How different one pixel must be to count as changed (0.0 to 1.0, default 0.1)
- `max` (number, optional): Percent of pixels allowed to change before the test fails (default 0.5)

### DOM Inspection & Interaction

#### find_element
Find DOM elements using CSS selector, XPath, or text content.

**Arguments:**
- `selector_type` (string, required): Type of selector (css, xpath, text)
- `selector` (string, required): The selector string

#### click_element
Click on a DOM element.

**Arguments:**
- `selector_type` (string, required): Type of selector (css, xpath, text)
- `selector` (string, required): The selector string

#### type_text
Type text into an input element.

**Arguments:**
- `selector_type` (string, required): Type of selector (css, xpath, text)
- `selector` (string, required): The selector string
- `text` (string, required): The text to type

#### get_page_info
Get information about the current page (title, URL, HTML).

**Arguments:** None

#### execute_javascript
Execute JavaScript code in the page context.

**Arguments:**
- `script` (string, required): JavaScript code to execute

### Recording & Replay

#### start_recording
Start recording browser events. Requires `name` and `start_url`.

#### stop_recording
Stop the active recording. No arguments.

#### save_recording / load_recording
Persist a recording to disk or read one back. Each requires `path`.

#### start_playback / stop_playback
Begin or halt replay of the loaded recording. No arguments.

#### get_playback_state
State, position and duration (ms), event index and count, speed and looping. No arguments.

#### step_playback
Step one event through the recording. Optional `direction` (`forward` or `backward`,
default `forward`). An unrecognised direction is rejected rather than defaulted, so a
typo can't silently step the wrong way during a bisect.

### Console Monitoring

#### start_console_monitoring
Start capturing console output (log, info, warn, error) from the page. No arguments.

#### stop_console_monitoring
Stop capturing console output. No arguments.

#### get_console_logs
Retrieve captured console messages. Optional `level` (`log`, `info`, `warn`, `error`, `debug`);
omit it to get everything. Use this after an interaction to check whether the page reported errors.

#### clear_console_logs
Clear the captured message buffer. No arguments.

### Performance

#### start_performance_monitoring
Start collecting performance metrics. No arguments.

#### stop_performance_monitoring
Stop collecting performance metrics. No arguments.

#### get_core_web_vitals
Get Core Web Vitals for the current page (LCP, FID, CLS, INP, TTFB, FCP), null where the engine
doesn't report one. No arguments.

#### get_memory_metrics
DOM node count, and JS heap sizes where the engine reports them (null in WebKit); the event
listener count is null (not yet). No arguments.

#### get_performance_summary
Get an aggregate performance summary. No arguments.

### Network Monitoring

#### start_network_monitoring
Start monitoring network requests and responses.

**Arguments:** None

#### stop_network_monitoring
Stop monitoring network requests.

**Arguments:** None

#### get_network_stats
Get network monitoring statistics.

**Arguments:** None

#### export_network_har
Export captured fetch/XHR traffic as a HAR 1.2 document (JSON text).

**Arguments:** None

## Example Usage

### Python Client

```python
import json
import subprocess

# Start the MCP server
process = subprocess.Popen(
    ["cargo", "run", "--", "--mcp", "--url", "https://example.com"],
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
    text=True
)

# Send a request
request = {
    "jsonrpc": "2.0",
    "id": 1,
    "method": "tools/call",
    "params": {
        "name": "navigate",
        "arguments": {"url": "https://rust-lang.org"}
    }
}

process.stdin.write(json.dumps(request) + "\n")
process.stdin.flush()

# Read response
response = json.loads(process.stdout.readline())
print(response)
```

### Node.js Client

```javascript
const { spawn } = require('child_process');
const readline = require('readline');

// Start the MCP server
const server = spawn('cargo', ['run', '--', '--mcp', '--url', 'https://example.com']);

const rl = readline.createInterface({
  input: server.stdout,
  output: server.stdin
});

// Send a request
const request = {
  jsonrpc: "2.0",
  id: 1,
  method: "tools/call",
  params: {
    name: "navigate",
    arguments: { url: "https://rust-lang.org" }
  }
};

server.stdin.write(JSON.stringify(request) + '\n');

// Read response
rl.on('line', (line) => {
  const response = JSON.parse(line);
  console.log(response);
});
```

## Integration with Claude Desktop

To use the MCP server with Claude Desktop, add this configuration to your Claude Desktop config file:

**Location:**
- macOS: `~/Library/Application Support/Claude/claude_desktop_config.json`
- Windows: `%APPDATA%\Claude\claude_desktop_config.json`

**Configuration:**
```json
{
  "mcpServers": {
    "tinker-browser": {
      "command": "cargo",
      "args": ["run", "--", "--mcp", "--url", "https://example.com"],
      "cwd": "/path/to/tinker"
    }
  }
}
```

Then restart Claude Desktop. You can then ask Claude to control the browser:

```
"Can you navigate to rust-lang.org and take a screenshot?"
```

## Testing

Run the included test script to verify the MCP server:

```bash
# Build first
cargo build

# Run tests
python test_mcp_server.py
```

## Combining with API Server

You can run both the MCP server and the REST API server simultaneously:

```bash
cargo run -- --mcp --api --url https://example.com
```

This allows both AI agent control (via MCP) and HTTP API access at the same time.

## Troubleshooting

### Server not responding

Make sure the server started successfully. Check stderr for any error messages:

```python
import subprocess

process = subprocess.Popen(
    ["cargo", "run", "--", "--mcp"],
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,  # Capture errors
    text=True
)

# Check for errors
errors = process.stderr.readline()
if errors:
    print(f"Error: {errors}")
```

### Invalid JSON-RPC format

Ensure your requests follow the JSON-RPC 2.0 specification:
- Must include `jsonrpc: "2.0"`
- Must include `id` (can be number or string)
- Must include `method`
- Optional `params` object

### Tool execution errors

Tool calls return success/error status. Check the response for error details:

```python
response = json.loads(process.stdout.readline())
if "error" in response:
    print(f"Error: {response['error']['message']}")
```

## Architecture

```
┌──────────────────┐
│   AI Agent       │
│   (Claude)       │
└────────┬─────────┘
         │ JSON-RPC 2.0
         │ over stdio
┌────────▼─────────┐
│   MCP Server     │
│   (This module)  │
└────────┬─────────┘
         │ BrowserCommand
         │ (tokio broadcast)
┌────────▼─────────┐
│ Browser Engine   │
│   (WebView)      │
└──────────────────┘
```

The MCP server:
1. Listens on stdin for JSON-RPC requests
2. Converts tool calls to `BrowserCommand` messages
3. Sends commands via tokio broadcast channel
4. Returns responses on stdout

This architecture allows the MCP server to run in parallel with the REST API server, both controlling the same browser instance.
