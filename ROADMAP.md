# Tinker Roadmap

> **Re-planned:** December 10, 2026. Supersedes the January 2025 roadmap (in git history) and
> folds in the August 22, 2026 rewrite from `claude/ci-workflow`, whose code landed in M1.
> **Rule:** every "built" claim names the file that implements it; "verified" means it was run,
> on the date given. A claim that can't name a file is a plan, not a status.

## What Tinker is now

Tinker is the workshop's own browser: an installed macOS app (`Tinker.app`) that Dan uses
day to day and that agents drive. It stays signed in to madnessinteractive.cc, wears the
site's color scheme, and can be driven from a shell (`tinker ctl`), REST, and MCP. The goal
is for agents to stop borrowing Dan's Chrome, and for Tinker to report into the rest of the
ecosystem (Omnispindle, MadQTT, titancall).

Three tracks, two of them from the August plan:

- **Track A, agent surface.** A browser an agent can drive *and* observe.
- **Track B, testing workbench.** Record, replay, diff, and turn sessions into tests.
- **Track C, daily driver and workshop citizen** (new). The app Dan actually opens, wired into
  the ecosystem.

---

## Where it stands (December 10, 2026)

`cargo test`: 167 passed, 0 failed on macOS, each test run once (M1 stopped the crate compiling
twice). About 12.5k lines of Rust.

### Built and verified live on macOS, December 7–10

| Capability | Code | Notes |
|---|---|---|
| Installable app: icon, bundle, `tinker` on PATH, API on by default | `scripts/bundle-macos.sh`, `src/browser/app_icon.rs` | Login carries over to the bundle id |
| `tinker ctl` control CLI | `src/ctl.rs` | Every subcommand except `type` run live; exit codes 0/1/2/3 |
| Session save on close and Cmd+Q, restore on launch | `src/browser/session.rs`, `LoopDestroyed` in `browser/mod.rs` | |
| Event-driven loop, no UI-thread deadlock | `LoopEvent` in `browser/mod.rs` | The old `Poll` loop spun a core |
| HiDPI layout (points vs pixels per platform) | `tab_ui::chrome_and_content_bounds` | Live resize, and moving between displays (Dan, Dec 10); Windows not yet |
| Madness chrome plus live theme sync (13 schemes) | `templates/tab_bar.*`, `src/browser/theme.rs` | Forged reports from other sites rejected |
| Unified title bar, a live setting | `src/browser/titlebar.rs`, `settings.rs` | Lights measured and centred; dragging confirmed by hand (Dec 10); double-click zoom to confirm |
| New-tab control center (`tinker://newtab/`) | `src/browser/newtab.rs`, `templates/newtab.html` | Settings changes only accepted from this page |
| Real JS results for REST/MCP reads | `dispatch_js` / `pending_js` in `browser/mod.rs` | Find, click, info, JS return page data |
| MCP on rmcp: streamable HTTP at `/mcp` from the running app, and stdio; 40 tools then (42 as of December 31, with `cookies` and `compare`), page and monitor reads return data, failures as `isError` | `src/mcp/mod.rs`, `api/mod.rs`, `main.rs` | Dev build, Dec 10: initialize, tools/list, get_page_info, execute_javascript (value and throw), list_tabs over HTTP; `tests/mcp_tests.rs` stdio handshake end to end |
| Shared displays: `--display`, `--kiosk`, claims over MQTT, ctl + MCP display tools | `src/display/mod.rs`, `ctl.rs`, `mcp/mod.rs` | eaws broker, Dec 12: claim, refusal, alarm preemption, release, expiry, offline via last will, MCP over HTTP |
| API answers local tools only (loopback Host, no Origin) | `local_callers_only` in `api/mod.rs` | Live: Origin or foreign Host refused (403) on REST, `/mcp` and `/ws`; ctl and local WebSocket unaffected |
| Native Edit menu, real shortcut modifiers | `src/browser/menu.rs`, `handle_window_event` | Built; Cmd+V checked by hand; bare-key checks pending |
| Real tabs: a webview per tab, native back/forward, window.open → tab, ordered ids | `ensure_view`/`build_tab_view` in `browser/mod.rs`, `browser/tabs.rs` | Dev build, Dec 10: switching keeps the page (JS state, scroll 400), pushState and back/forward tracked, window.open opened a tab, closing the active tab picked its neighbour, `GET /api/tabs` |

### Built December 11–29 (from the commits; how each was checked is in its readme section)

| Capability | Code | Notes |
|---|---|---|
| Release workflow: Tinker.app (Homebrew cask) and tinker.exe on GitHub releases, v0.2.0 to v0.3.0 | `.github/workflows/release.yml`, `scripts/bundle-macos.sh`, `docs/releasing.md` | Dec 12–28 |
| Shortcuts from the madness-sdk spec: `~/.tinker/keybindings.json` over the shared `~/.madness/keybindings.json`, reloaded on change; `GET /api/keys`, `tinker ctl keys` | `src/browser/keymap.rs`, `menu.rs` | Dec 13–29 |
| Chrome pinned to a MadnessThemes palette; `ctl shot --chrome`; `ctl js --chrome` | `src/browser/theme.rs`, `ctl.rs` | Dec 14–15 |
| Cookies and site data: jar view, sign out of a site, per-domain rules with scopes and admin profiles, snapshots, fixtures, diffs, a change log; `/api/cookies`, `tinker ctl cookies`, MCP `cookies` | `src/browser/cookies.rs`, `templates/cookies.html` | Dec 19–20; macOS only (wry's cookie calls block the UI thread elsewhere) |
| Profiles: `--profile NAME` and `--ephemeral` on WebKit data stores by id | `main.rs`, `src/browser/cookies.rs` | Dec 19; macOS 14+ |
| Popups as tabs that keep `window.opener` | `build_tab_view` in `src/browser/mod.rs` | Dec 27; macOS |
| Cookie jars per tab, throwaway jars seeded from fixtures, rename and delete | `src/browser/jars.rs`, `cookies.rs` | Dec 28–29; macOS 14+ |
| `tinker ctl start`, `restart`, `quit`, `autostart`; commands start Tinker when they need it | `src/launch.rs`, `ctl.rs` | Dec 20–28 |
| Multiple windows: ⌘N, tabs moved between windows with their pages running, sessions per window | `src/browser/mod.rs`, `tabs.rs`, `tab_ui.rs` | Dec 29–30; macOS |

### Built December 30 (checked on a dev build through `tinker ctl`; hand checks pending)

Guide: [docs/split-and-mirror.md](docs/split-and-mirror.md).

| Capability | Code | Notes |
|---|---|---|
| Split view: 2 or 3 tabs side by side or stacked; ⌥⌘1/2/3, tab menu, toolbar button, `ctl split`, `POST /api/split` | `Split` in `browser/tabs.rs`, `tab_ui::split_bounds`, `update_tab_visibility` / `layout_tab_views` in `browser/mod.rs` | Pane sizes (265 px thirds of 800 pt), rows, off, closing a member. Not yet by hand: click into a pane to focus it, tab menu, shortcuts |
| Mirror mode: the pane you're in leads; real NSEvents into followers on macOS; element matching with miss notices; scroll from any pane; address bar with origin mapping; `ctl mirror`, `/api/mirror` | `templates/mirror.js`, `browser/mirror.rs`, `browser/native_mouse.rs`, mirror methods in `browser/mod.rs` | Follower got trusted click, dblclick, moves with `:hover`, a native drag, values, scroll, mapped navigation, Back/Reload; a miss reported and not clicked; `ctl click`/`type` followed. Dan's real-mouse test on the dev build arrived as trusted events. Not yet by hand: leading from another pane, Enter-submit, Windows/Linux |
| Mirror settings: clicks only, wheel over canvases, stagger between panes, seeded spread for hit-area testing | `mirror_*` in `browser/settings.rs`, `native_mouse::wheel`, `mirror::stagger`, `Mirror::nudge` | Wheel deltas and points exact and trusted on a canvas; 400 ms stagger landed at +402/+803 ms; the same seed gave identical landings |

### Built December 31 (checked on a dev build through `tinker ctl`; not yet by hand or on a real app)

Guide: [docs/compare-runs.md](docs/compare-runs.md).

| Capability | Code | Notes |
|---|---|---|
| Compare runs: steps from mirrored actions, per-pane settle (requests, DOM quiet, masks) polled by the engine, snapshots of controls / API calls / console errors / regions / masked screenshots | `browser/compare/machine.rs`, `engine.rs`, `templates/compare.js` | Two users from cookie fixtures on a local page: typing and a click became steps, landed 2/2 in the follower; a hidden window stalled the page's own timers until the engine polled it |
| Checks against the leading pane and a baseline run; specs with masks, regions and allowances; verdicts | `browser/compare/checks.rs`, `spec.rs`, `pixels.rs` | Viewer lacking Delete allowed, lacking Settings unexpected; a different endpoint, a 404 and its console error caught; a planted 1234 → 1299 change caught against the baseline in every step |
| Run folders, HTML report, `junit.xml`, `tinker://runs/` serving per profile, control-center card; `ctl compare`, `/api/compare`, MCP `compare` | `browser/compare/store.rs`, `report.rs`, `serve_run` in `browser/newtab.rs` | Folder 0700, files 0600; report served with its images under a script-free CSP; `compare report` exited 1 |
| Replays: a saved run's steps into new panes (its users from fixtures), every pane a follower, each step compared with the saved run | `Replay`, `plan_step`, `compare_dispatch` in `browser/compare/engine.rs` | A four-step run replayed: typing and a click landed 2/2 in both panes, steps matched the saved run. Recorded spacing, per-site navigation and waiting for new pages came after a review, checked by unit tests |

### Built January 1, 2027 (the readme audit's cheap fixes; checked live on a dev build)

| Capability | Code | Notes |
|---|---|---|
| In-app playback: a loaded recording replays its navigations and tab changes; seek moves the clock, step forward runs the event, speed and loop apply; `GET /api/playback/state` answers state, position, index, speed and looping | `command_pump` / `drive_replay` in `browser/mod.rs`, `EventPlayer` in `browser/replay.rs` | A three-page recording replayed in order; 2× finished early; loop restarted; a paused position held across 1 s; step 3 ran the recorded navigation; seek held 2000 ms |
| MQTT control, opt-in: with `--mqtt-control` (or `TINKER_MQTT_CONTROL=1`), commands on `browser/command` drive the browser | `broker_command` in `event/mod.rs`, `browser/mod.rs` | Local Mosquitto: refused with an error event without the flag; navigate and create_tab ran once each with it |
| `/ws` carries events without a broker | `api_events` in `browser/mod.rs`, the `/ws` handler in `api/mod.rs` | Seven events for one navigation; a command frame navigated; a lagging client skips what it missed |
| Web vitals from the page's own observers: LCP, FCP, TTFB; FID and INP from real input; null where the engine lacks a metric | `templates/content_init.js`, `templates/performance_collection.js`, `browser/performance.rs` | macOS: LCP 3–246 ms, TTFB 2–9 ms, CLS and heap null; FID and INP not yet checked with real input |
| HAR 1.2 export (`?raw` for the file itself); filters by URL, method, type, status range and failures | `export_har`, `NetworkFilter` in `browser/network.rs`, `api/mod.rs` | A live export's entry had its query string, timings and startedDateTime |
| Answers instead of acknowledgements: visual baseline and test (verdict, percent changed, diff path), measure (duration or the missing marker), recording save after stop | `browser/mod.rs`, `js_value_within` in `api/mod.rs`, `await_js_within` in `mcp/mod.rs` | REST and MCP: baseline 1600×1048, a test passed at 0.07 %; measure 448 ms; 15 events saved after stop |

### Built January 2, 2027 (checked live on a dev build)

| Capability | Code | Notes |
|---|---|---|
| Logs that keep customer data out: Tinker at info and the rest at warn, or `RUST_LOG` alone when set (`ctl start` and `restart` pass it and `TINKER_LOG_MAX_MB` to Tinker.app); tab and window ids instead of page URLs at info and above; no console text, titles, typed values, cookie names or payloads at any level; every URL in every sink, panics included, without user:password, fragment or query values (a query runs to the quote or bracket around it, else to the end of the line; a short key stays even when it's a value), `data:` / `javascript:` / `blob:` cut to the scheme; past 50 MB a run logs only warnings and errors, past 100 MB nothing | `src/logging.rs`, `src/launch.rs`, call sites in `browser/`, `api/`, `mcp/`, `event/`, `display/` | Live, with a page planting 12 markers (title, console, page error, URL query and `#access_token`, a fetch query, typed and mirrored values): main leaked 23 lines; now 0 at the default (20 info lines all run), 0 with `RUST_LOG=warn,tinker=trace` (the page URL only as `?session`) and 0 with every crate at trace; a 1 MB cap stopped the file at 1,048,857 bytes with one notice; `open --env` checked passing `RUST_LOG=warn,tinker=debug` to an app. Not live: `ctl start` launching Tinker.app itself. Tests: a redaction table with a review's attack inputs, idempotence over 50,000 random strings in-tree (3 million in a one-off run), the filter, the cap, the panic line, and capture tests that drive the console, JS-error, title, IPC, replay, MQTT, `/ws`, MCP and cookie-fixture paths with a marker that never reaches the output |
| Pages reach Tinker's own side only as data: every value in the toolbar's scripts a JSON literal (`js::literal` / `js::call`), the toolbar's own message set and a navigation lock; an answer counts only from the tab or toolbar asked (route and a per-script token); cookie, new-tab and settings requests only from Tinker's pages, by WebKit's URLs and a per-page token; frames don't speak for their tab (macOS; Linux reports only the tab's URL); nonce CSP and frame-ancestors on tinker:// pages, no popups onto them; mirror keeps Tinker's pages out; a lone surrogate can't crash Tinker | `src/browser/js.rs`, `page_text.rs`, `tab_ui.rs`, `newtab.rs`, `mirror.rs`, `browser/mod.rs` | Live, 13 checks on a dev build, each failing before: a hostile title and forged URLs stayed data (`__pwned` undefined; before 1 and 3, with `javascript:` in the address bar); a spraying tab's answers refused (before, an API call got its FORGED answer); a cross-origin iframe ignored (before, one postMessage crashed Tinker: SIGSEGV in wry's IPC handler); web pages' openTab, cookies, setSetting and popups onto tinker:// refused; the control center, its settings and jar tabs, mirror and a compare run still work; ctl prints control characters as escapes. Not yet: the mirror leader's input checked against real input; console and network records tagged by tab; IPC size caps |

### Built earlier (compiles; mostly verified in August, on Linux)

MQTT event tower (`event/mod.rs`); 58 REST (65 as of December 31)
routes and `/ws` (`api/mod.rs`); DOM inspector (`browser/inspector.rs`); visual baselines and
pixel diff (`browser/visual.rs`); recording and replay with seek and step (`browser/replay.rs`).
The network, console, and performance monitors (`browser/network.rs`, `console.rs`,
`performance.rs`) have their models, filters, HAR export, and API, but see the gap below.

### Known gaps

- **WebKit reports less than Chromium:** no CLS or JS heap on macOS (they read null); FID and INP
  come only from real input, unchecked so far; network capture is fetch and XHR only.
- **Single-tab recordings hold browser events, not input;** JS profiles and recording snapshots
  are stubs; recording assertions are stored but never checked.

---

## What changed since the last plan

1. **wry caught up with our workarounds.** Since 0.35 it added: init scripts for the main frame
   only (0.47; WebView2 still injects into subframes, so our `window.top` guard stays), `Rect` built from DPI-aware position/size
   (0.39; we hand-rolled points vs pixels), per-webview data stores on macOS (0.39.4) and WebView2
   profiles (0.52), a cookies API (0.47/0.53), native back/forward (0.56), a new-window handler
   (0.53), zoom (0.47), and `WebViewExtDarwin` access to the WKWebView (0.50.4).
   `evaluate_script_with_callback` was already in 0.35 and is unused.
2. **MCP grew a real HTTP transport, and an official Rust SDK.** `rmcp` 3.13
   (modelcontextprotocol/rust-sdk) has `transport-streamable-http-server`. The running app can
   serve MCP at `http://127.0.0.1:3003/mcp`, and agents attach to the browser Dan already has
   open and signed in. That replaces the hand-rolled stdio JSON-RPC, and with it the stdout
   corruption and the display race.
3. **WebKit capabilities are one handle away:** `takeSnapshot` (macOS screenshots),
   `callAsyncJavaScript` (await promises; `ctl js` can't today), `inspectable` (Safari Web
   Inspector: breakpoints and DOM inspection for free), and `createPDF`.
4. **The workshop around Tinker exists now:** Claude skills, MadQTT reading the eaws broker
   (port 4140), titancall, Omnispindle quests, and the Inventorium Activity Log. Claude in
   Chrome also exists. Tinker's niche is the agent-owned browser that keeps its own sign-ins and
   reports back to the workshop.

---

## Milestones, in order

Each milestone unblocks the next. Tracks are tagged A/B/C.

### M0. Close out the December work *(Dan's hands)*

- [ ] Cmd+V/C/A/Z in pages and the address bar; bare `t`/`w` do nothing, Cmd+T opens a tab.
- [x] Drag the empty toolbar to move the window (Dan, Dec 10). [ ] Second click zooms.
- [x] Move the window between displays (Dan, Dec 10). [ ] Windows at 125/150%.

### M1. Land the August truth series *(all tracks)*

- [x] Rebase `claude/ci-workflow` onto main in a branch (`land-august-truth`). Main's JS bridge
      kept for page reads; the branch's direct engine reads added beside it. Its roadmap-only
      commits and the now-false "MCP tools don't return results" docs were skipped.
- [x] Gets us: MCP logs to stderr, dead modules gone, the module tree compiled once, CI on all
      three OSes, console/performance/recording over MCP, and an honest readme.
- [x] Found on the way: `--mcp --headless` exited before answering (the "display race" August
      recorded); it now serves until stdin closes.
- [x] Delete `src/platform/` and the dead `handle_event`. Commit `Cargo.lock`; CI builds `--locked`.
- **Done when:** CI is green on three OSes, and the readme claims nothing this file can't cite.

### M2. Modernize the stack *(all tracks)*

- [x] wry 0.35 → 0.58 and tao 0.25 → 0.38 (Rust 1.92, pinned in `rust-toolchain.toml`).
      `WebView` is main-thread only now: the new-tab page reads a `PageState`, and `Tab` lost its
      never-used webview field.
- [x] Workarounds: the points/pixels layout is gone (logical `Rect`s, wry converts per
      platform), and so is the `catch_unwind` around `url()`. Kept, with reasons in the code:
      the `window.top` guard (WebView2 injects into subframes regardless), and the IPC JS bridge
      (`evaluate_script_with_callback` on macOS discards exceptions and unwraps the JSON
      serialization, so a script returning a DOM node would panic the UI thread).
- [x] Web Inspector on for both webviews, release builds included: right-click > Inspect
      Element, or Safari's Develop menu.
- **Done when:** the December features still pass live on macOS and CI is green. *Met
  December 10:* CI green on all three OSes (166 tests each); live on a dev build, ctl, layout,
  title bar, theme and title IPC, and the control center checked by script, and paste,
  double-click zoom, and the Inspector by Dan. The installed app is rebuilt from it on the next
  `scripts/bundle-macos.sh --install`.

### M3. Real tabs *(A, C)*

- [x] One child webview per tab (`build_as_child`), shown and hidden instead of reloaded: tabs
      keep their state, scroll position and history. Built when first shown, so restored
      background tabs don't load until opened.
- [x] Native back/forward per tab (`/api/back`, `/api/forward`, `/api/reload`, `ctl back`,
      MCP `go_back`); single-page-app routes tracked; links that open new windows open new tabs.
- [x] Ordered tabs with stable ids, saved in that order; `GET /api/tabs`, MCP `list_tabs` and
      `tinker ctl tab list`.
- [x] × on the last tab opens the control center in its place (Dan's call, Dec 10), so the
      window and the API agents use never close by accident.

### M4. The agent surface, over HTTP MCP *(A)*

- [x] axum 0.6 → 0.8, then MCP at `/mcp` from the running app with rmcp:
      `claude mcp add --transport http tinker http://127.0.0.1:3003/mcp`. Stdio (`--mcp`) runs
      on rmcp too; the hand-rolled JSON-RPC is gone. Every API route now refuses non-loopback
      Hosts and requests with an Origin header (any web page could reach `/ws` before).
- [ ] A stdio bridge to the running app (`tinker mcp`), for stdio-only clients that should
      drive the signed-in window rather than start their own.
- [x] Retire the `execute_javascript` mock (Dec 10): console and uncaught errors and fetch/XHR
      are reported by every page from its first line; performance is measured in the page on
      request; `/api/element/wait` polls through the bridge. Tool failures are `isError` results.
- [x] Console and network over REST (`GET /api/console/logs?level=`, `/api/network/stats`,
      `/api/network/export`) and `tinker ctl console [--check]`.
- [ ] Actions that only acknowledge (navigate, monitoring start/stop, recording start/stop)
      should confirm the outcome. `create_tab` confirms since December; visual tests, measures
      and recording save since January 1.
- [ ] MCP resources: the live DOM, console buffer, and network log as readable context.
- [x] A **drive-tinker** Claude skill (`tinker ctl` and MCP usage, the gotchas, exit codes),
      shipped through anathesmelt (`claude-prime/skills/drive-tinker`, Dec 10).
- **Done when:** a fresh Claude Code session can open, read, click, and screenshot
  madnessinteractive.cc in Tinker without being taught how.

### M5. Evidence on macOS *(A, B)*

- [x] Screenshots via WKWebView `takeSnapshot` (Dec 10), saved under `~/.tinker/screenshots`;
      `tinker ctl shot`; MCP `take_screenshot` returns the image on macOS too.
- [x] Visual baselines and diffs through `ctl` (Dec 11): `tinker ctl baseline NAME` and
      `tinker ctl diff NAME [--tolerance] [--max]`, compared in the client with `visual.rs`;
      a diff image marks changed pixels in red.
- [x] The theme-color auditor on Tinker (Dec 11): `tinker ctl themes` cycles the site's Color
      schemes, measures WCAG contrast in the page, screenshots each, and ends on the starting
      scheme. First run found Templar Light's white-on-white controls (inventorium todo 503824d6).
- [x] Scripts can await (Dec 10): the JS bridge awaits a returned Promise on every platform
      (rather than macOS-only `callAsyncJavaScript`), and `ctl js --async` runs the script as an
      async function body.

### M6. Workshop hooks *(C)*

- [x] **Deploy check** (Dec 11): `tinker ctl check https://madnessinteractive.cc --expect-sha <sha>
      --view "/dashboard=Todo Management"` reads the live `version.json` in the site's page, opens
      each view in its own tab (signed in), waits for its text and for the page's requests to
      finish, screenshots it, and fails on console errors from the site. Exit 1 on any failure.
- [x] **MadQTT, as shared displays** (Dec 12, below): rather than streaming browsing events
      (URLs and titles of signed-in pages) to the broker, Tinker publishes one small state per
      display screen under `tinker/display/`. Dan's call: the broker is for coordinating screens.
- [x] **titancall** (Dec 11): `tinker ctl check` announces its verdict (`titancall
      success|error`, non-blocking, titancall's mute respected). Page errors and recordings:
      not yet.
- [ ] **File a todo from this page:** URL, console errors, screenshot, and deployed SHA into
      Omnispindle, using the site's own signed-in API.
- [ ] Control center live data: the site's version and Omnispindle todos.

### M6b. Shared displays: lab monitors agents share *(A, C)*

Dan, Dec 12: Tinkers on the monitors in the labs (freezer temperature monitoring), which AI
agents share to show people things: least recently used screen first, little context per call.
Guide: [docs/displays.md](docs/displays.md).

- [x] `tinker --display` (`~/.tinker/display.json`): one screen (`site/room/name`), a retained
      state on `tinker/display/<site>/<room>/<name>/state`, commands on `.../cmd` (show a named
      view for N minutes, extend, release), outcomes on `.../event`, last will for offline.
      Each screen judges its own claims; alarms take routine screens; claims expire home; views
      are names mapped to URLs on the screen, so the broker can't open arbitrary pages.
- [x] Agents: `tinker ctl displays | show | release`; MCP `displays`, `show_on_display`,
      `release_display` (least recently used free screen, next on refusal).
- [x] `--kiosk`: borderless full screen, no toolbar.
- [ ] Pilot: a monitor at Dan's desk, then one lab, then an Alloy alarm claiming the nearest
      screen.
- [ ] Customer sites: per-device broker credentials, TLS and topic ACLs; a read-only display
      account per site (needs profiles, M7). The workshop broker is anonymous today.
- [ ] Confirm kiosk fills the whole screen height (verified edge to edge; 1165 of 1329 pt tall
      on Dan's display, maybe the notch area).

### M7. Profiles *(B, C)*

- [x] Profiles on per-webview data stores on macOS (`with_data_store_identifier`, macOS 14+):
      `--profile NAME`, `--ephemeral`, and per-tab cookie jars (December 19–29).
- [ ] The same on Windows (WebView2 profiles) and Linux.
- [ ] Per profile: viewport presets, locale, timezone, user agent for testing your own sites.
      Not anti-detection (see below).

### M8. Testing workbench *(B)*

- [ ] Recording → a runnable, committable test; assertion authoring on top of
      `AddRecordingAssertion`.
- [ ] Run reports (HTML/JSON with screenshots, console and network) and JUnit export for CI.
      Compare runs have them (December 31); single-tab recordings don't yet.
- [x] Replay a compare run into new panes (same users, another build or environment) and
      check each step against the saved run (December 31; `ctl compare replay`).
- [ ] Cross-engine comparison: the CI matrix already runs WebKit (macOS, Linux) and Chromium
      (Windows); replay one recording on each and report divergences, with per-engine baselines.
- [ ] Parallel runs: several webviews or instances driven at once.

---

## Where the old plans went

| Old item | Now |
|---|---|
| Finish merging `feat/navigation-history` (January 2025) | Superseded: main has its own history; M3 replaces both with native per-tab history |
| DOM element finder and interaction API | Built (`inspector.rs`, `ctl find/click/type`) |
| Screenshot capture API endpoint | Endpoint exists; macOS implementation is M5 |
| WebSocket control API | Built (`/ws`); M4 makes MCP-over-HTTP the agent path |
| CLI Navigator → WebSocket bridge | Superseded by `tinker ctl` and HTTP MCP; reopen if that tool is still in use |
| Step debugger, breakpoints, DOM inspector "debug lab" | Covered by the Web Inspector, on in every build since M2 (right-click > Inspect Element, or View > Developer Tools) |
| Visual comparison engine | Exists (`visual.rs`); exposed and used in M5 and M8 |
| Profile management and stealth mode | Profiles in M7; stealth dropped |
| Parallel testing rig and isolation chamber | M8, on per-tab webviews (M3) and profiles (M7) |
| Platform abstraction layer | Deleted in M1 |

## Explicitly not doing

- **Embedding other JS engines** (V8, SpiderMonkey, JSC as libraries). Tried in January 2025 on
  `feat/js-engine-integration`: those are DOM-less interpreters and can't see the bugs that
  matter. Cross-engine coverage comes from the OS webviews in CI (M8).
- **Fingerprint evasion or stealth.** Profiles are for testing your own sites.
- **Selenium/Playwright bridges.** Deferred until someone brings a suite that needs one.
- **Hand-rolled MCP protocol code.** Replaced by rmcp in M4; tools only from here on.

## Keeping this honest

1. Update this file in the same commit as the feature it describes.
2. Cite the code, and say when a claim was last verified.
3. "Verified" means the command ran and passed that session (see the workshop's verification
   rules); anything else says "not verified".
