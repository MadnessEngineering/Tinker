# Tinker

A Madness engineered browser for tinkerers and test enthusiasts. Tinker is the
workshop's own browser: a Rust shell around the OS webview (WebKit on macOS and
Linux, WebView2 on Windows) that we use day to day and that agents drive, from a
shell (`tinker ctl`), REST, WebSocket, MQTT, or MCP. Its other half is a testing
workbench in progress: record, replay, and diff.

## The Blueprint

Born in a workshop of web innovation, Tinker builds the testing machinery into
the browser itself, so a craftsperson (or an agent) can control a real page,
watch what it does, and replay it. What's built and what's still on the bench is
listed below and in the [roadmap](ROADMAP.md), whose status tables name the code
behind each built item. Boxes are ticked only for what the code does today; the
rest is what we're building towards.

## Workshop Tools
- 🔧 Control from anywhere: `tinker ctl`, REST (65 routes), WebSocket, MQTT, MCP (42 tools)
- 🧩 DOM inspector and interaction: find, click, type, highlight, run JavaScript, with results returned
- 🎛️ Control center on every new tab (`tinker://newtab/`), and chrome that wears madnessinteractive.cc's color scheme
- 🔄 Recording and replay, with seek, step, speed, and loop (single-tab recordings replay navigations and tab changes; compare runs replay clicks and typing)
- 🎨 Screenshots (macOS and Windows; `tinker ctl shot`), visual baselines and pixel diffs
- ⚖️ Compare runs: a mirroring split as a multi-user or regression test, with a report of what differs after every step (macOS)
- 🌐 Console, network, and performance from the live page: console output and uncaught errors, fetch/XHR (no headers or bodies), Core Web Vitals and memory as WebKit reports them

## Machine Architecture

### Core Machinery
1. Browser Engine Room
   - Custom WebView Forge ✅
   - Event Capture & Replay Mechanisms 🚧 (navigations and tab changes record and replay; clicks and typing only in compare runs so far)
   - MQTT Control Panel Integration ✅ (opt-in: `--mqtt-control`)

2. Testing Workbench
   - Remote Control Interface ✅ (REST, WebSocket, MQTT, MCP, `tinker ctl`)
   - Test Assembly Line 🚧 (recording works; test generation doesn't)
   - Visual Inspection System ✅ (capture on macOS and Windows, baselines, diffing)

3. Event Workshop
   - MQTT Signal Tower ✅
   - Event Blueprint System ✅
   - Replay Engineering ✅ (seek, step, speed, loop)

4. **Advanced Testing Laboratory**
   - DOM Element Inspector ✅
   - JavaScript Injection Engine ✅ (REST, MCP, and `ctl js` return the page's value)
   - Network Traffic Monitor ✅ (fetch and XHR: method, URL, status, size, type; HAR export)
   - Console Monitor ✅ (console calls, uncaught errors, unhandled rejections)
   - Performance Analyzer ✅ (measured in the page: LCP, FCP, TTFB; WebKit has no CLS or JS heap)
   - Breakpoints and step debugging ❌ in Tinker's API (the Web Inspector has them and is on in every build: right-click > Inspect Element, or View > Developer Tools)

## Quick Start

> **First build?** Install the native dependencies first — GTK and WebKitGTK
> headers on Linux. They aren't in `Cargo.toml` and a cold clone fails without
> them. See [Getting Started](docs/getting-started.md).

- 🔧 Clone the repository
- 🛠️ Run `cargo build`
- 🚀 Start with `cargo run -- --url https://example.com`
- 🌐 Start with API: `cargo run -- --api` (runs on http://127.0.0.1:3003)
- 🤖 Start with MCP: `cargo run -- --mcp` (Model Context Protocol for AI agents)

See [Getting Started Guide](docs/getting-started.md) for detailed setup.

### Install

**macOS (Apple Silicon), with Homebrew:**

```bash
brew install --cask madnessengineering/tap/tinker   # Tinker.app + `tinker` on PATH
tinker ctl start                                    # opens Tinker.app, waits for its API
tinker ctl status
brew upgrade --cask tinker                          # later, for new releases
```

**Windows (builds and passes its tests in CI; not yet tried by hand):** download
`Tinker-<version>-windows-x64.zip` from
[Releases](https://github.com/MadnessEngineering/Tinker/releases), unzip, run
`tinker.exe`. It needs the WebView2 runtime, which Windows 11 includes and
Microsoft has put on nearly every Windows 10 PC; if it's missing, install it
from Microsoft.

**From source:** `scripts/bundle-macos.sh --install` builds and installs
`/Applications/Tinker.app` on this Mac, or `cargo install --git
https://github.com/MadnessEngineering/Tinker --locked` for the bare `tinker`
command (Rust 1.92 or newer; on Linux, the GTK and WebKitGTK headers too).

The cask and the Windows zip install the latest release (0.3.0, December 28,
2026), which predates split view, mirror mode and compare runs: build from
source for those until the next release.

The app is ad-hoc signed, not notarized; the cask clears macOS's quarantine
flag so it opens without a warning. Its WebKit data (cookies, logins) lives
under the bundle id `cc.madnessinteractive.tinker`. Cutting a release:
[docs/releasing.md](docs/releasing.md).

## Control CLI (`tinker ctl`)

Drive Tinker from a shell, hook or agent. Most subcommands are one or a few
calls to the REST API below; the display commands (`displays`, `show`,
`release`) go through the MQTT broker, and `start`, `restart` and `autostart`
act on this machine. Tinker doesn't have to be running: a command that
needs the browser starts it first (in the background, with a line on stderr
saying so), then does its job.

```bash
tinker ctl tab new https://web.playwos.com/ --jar wos31   # starts Tinker if it isn't up
tinker ctl start                          # just start it (and wait until it answers)
tinker ctl restart                        # quit and start again, same profile, tabs back
tinker ctl quit                           # as Cmd+Q; fine if it isn't running
tinker ctl autostart on                   # open Tinker.app at login (macOS; off / no arg = status)
tinker ctl --no-start tab list            # don't start it: exit 3 if it isn't running
```

- On a Mac, `start` opens Tinker.app, so it's a normal app with its Dock icon
  and menu bar. A bare build (`cargo build`, or `--binary`) starts that binary
  instead, detached in its own process group. Either way its log goes to
  `~/.tinker/logs/tinker.log` (`tinker-PROFILE.log`), the previous run's kept
  as `.log.1`. Only an endpoint on this machine is started.
- The log holds Tinker's info lines and its libraries' warnings. `RUST_LOG`
  replaces that when set, and `start` and `restart` pass it on to Tinker.app,
  with `TINKER_LOG_MAX_MB`: `RUST_LOG=warn,tinker=debug` for more of Tinker's.
  A value that names only `tinker` silences the libraries, their errors
  included, and a bare `RUST_LOG=debug` or `trace` turns on their own output,
  which Tinker doesn't vet (rmcp logs whole MCP messages at trace). Tinker's
  lines name tabs and windows by id and count things; they don't carry page
  titles, console text, typed values or cookies, and page URLs appear only at
  debug. Every URL in the log, at any level, loses its user:password, fragment
  and query values (`?org&token`, as compare runs keep them): a query runs to
  the quote or bracket around its URL, or else to the end of the line, so a
  raw space or quote in a value can't end it early. `data:` and `javascript:`
  URLs are cut to their scheme along with the rest of the line, `blob:` URLs
  to their scheme. What's left can still carry something: the path (a token
  in the path itself stays), a short query key even when it's a value sent
  without one (`?S3CRET4`), and a URL percent-encoded inside other text.
  Panics go through the same redaction and cap; anything a library writes
  straight to stderr doesn't. Past 50 MB in one run (`TINKER_LOG_MAX_MB`) the
  log takes only warnings and errors, after one line saying so, and past
  twice that nothing.
- Starting waits until the browser itself answers, not only its API, so the
  command lands. `start` reports the version, pid and profile.
- `status` doesn't start Tinker: it's the question "is it up?" (exit 3 if not).
  Nor do `quit` and the display commands (they go through the broker).
- `--no-start`, or `TINKER_START=0`, keeps Tinker stopped: the command exits 3
  instead. For agents and scripts that would rather know than start it.
- `--profile NAME` (or `TINKER_PROFILE`) starts it on a profile; give that one
  its own port with `--endpoint http://127.0.0.1:3010`. `start` won't run a
  second Tinker for a profile one is already running on (they'd share a jar and
  a session file); it tells you which pid to look at instead. It finds them
  with `ps`, so not on Windows.
- `autostart` is a LaunchAgent (`~/Library/LaunchAgents/cc.madnessinteractive.tinker.autostart.plist`)
  that opens Tinker.app in the background when you log in. It doesn't restart
  Tinker when you quit it.

Then:

```bash
tinker ctl status                         # API up? which page?
tinker ctl open https://madnessinteractive.cc/dashboard   # navigate + wait for load
tinker ctl find Lessons                   # describe the first text node containing "Lessons"
tinker ctl highlight Lessons --color '#ff00ff'
tinker ctl click Lessons
tinker ctl wait --text "Todo Management"  # also --css / --url / --title / --js
tinker ctl js 'document.title'            # or pipe a script in: echo 'document.title' | tinker ctl js -
tinker ctl js --async 'const r = await fetch("/version.json"); return (await r.json()).commitHash'
                                          # a returned Promise is awaited; --async allows await + return
tinker ctl back                           # also forward / reload (the active tab's own history)
tinker ctl console --check                # console + uncaught errors; exit 1 if any page errored
tinker ctl shot                           # PNG of the page -> ~/.tinker/screenshots/shot-<time>.png
tinker ctl shot --chrome                  # ...with the toolbar and tabs above it (works with the screen locked)
tinker ctl keys                           # every shortcut, and what's wrong with keybindings.json
tinker ctl themes [--check]               # every madnessinteractive.cc color scheme: contrast + screenshots
tinker ctl check https://madnessinteractive.cc --expect-sha 1d8034b --view "/dashboard=Todo Management"
                                          # deploy check: version.json, views render, no console errors
tinker ctl baseline home                  # remember how the page looks...
tinker ctl diff home --max 0.5            # ...and fail (exit 1) if more than 0.5% of it changed
tinker ctl tab list                       # ids, titles, URLs, [jar]; * marks the active tab
tinker ctl tab new https://madnessinteractive.cc/   # no URL opens the control center
tinker ctl tab new https://web.playwos.com/ --jar wos31   # in a cookie jar of its own
tinker ctl tab new https://web.playwos.com/ --window new  # in a new window (or --window N)
tinker ctl tab move 4 --window new        # a tab to a window of its own; on a Mac its page keeps running (elsewhere it reloads)
tinker ctl tab new http://localhost:3000/ --jar temp --seed signed-in
                                          # a throwaway jar, signed in from a fixture
tinker ctl jar list                       # see "Jars: a cookie jar per tab"
tinker ctl cookies --jar wos31 list       # any cookies command, on a jar's store
tinker ctl tab switch 3
tinker ctl cookies signout google.com     # see "Cookies and site data"
tinker ctl quit                           # as Cmd+Q, and wait until it's gone
tinker ctl --json status                  # raw JSON for scripts
```

`find`, `click`, `highlight` and `type <target> <text>` take text by default,
or `--css <selector>` (with `--index N`, counting from 0, to pick one of several
matches) or `--xpath`.

- **Exit codes:** `0` ok, `1` the command failed (no match, timeout, page error,
  or a value ctl checks itself, like `split 4`), `2` a usage error the argument
  parser catches, `3` Tinker not reachable (`status`, `--no-start`, or an
  endpoint on another machine).
- **Endpoint:** `--endpoint` or `TINKER_ENDPOINT` (default `http://127.0.0.1:3003`;
  match it to `tinker --api --api-port <port>`). `start` starts Tinker on that
  port.
- **Text matching** is case-sensitive against the DOM text, so a label styled as
  `PROJECTS` may really be `Projects`.
- `wait` and `open` poll the page from the client. `tab new` answers once
  the tab exists, with its id and jar. `back`, `forward`, `reload`, `tab
  switch` and `tab close` only queue the command, so they can't report failure
  (an unknown tab id is ignored). Closing the last tab opens the control center
  in its place.

## Shortcuts and colours

Shortcuts come from [madness-sdk](https://github.com/MadnessEngineering/madness-sdk)'s
shared keybinding spec, so New Tab, Reload, Settings and the rest match the
other Madness apps. Change them in `~/.tinker/keybindings.json`, a flat file in
the format Madness Desktop exports, with Tinker's action ids (action id to
binding, `null` to unbind):

```json
{ "new-tab": "CmdOrCtrl+Shift+N", "close-tab": null }
```

Under Tinker's file sits **`~/.madness/keybindings.json`**, the same format,
which Tinker, Madness Desktop and Shellomancy read: set a shared action there
(`new-tab`, `open-settings`…) and each of them that has that action follows it
(Desktop has no tab actions; Shellomancy reads the file when it starts),
unless one sets it in its own file, which wins. Leaving an action out
of Tinker's file hands it back to the shared one. `tinker ctl keys` marks each
binding `*` (Tinker's file) or `~` (the shared one).

Tinker picks up an edit to either when its window comes back to the front (or
on `tinker ctl keys`). The control center's Shortcuts card lists every action
and any line it couldn't use; reserved keys such as Cmd+Q are refused.

New Window is ⌘N, and the next and previous tab in the window you're in, round
from the end to the start, are ⌃⇥ / ⌃⇧⇥ (bound to Ctrl+PageDown / Ctrl+PageUp
on Windows and Linux, not yet tried there): `new-window`, `next-tab`,
`previous-tab` in the files.
Safari's ⌘⇧] / ⌘⇧[ work too, fixed. ⌘[ and ⌘] are Back and Forward, the
page's own history.

Settings > Colours on the control center pins the chrome to a MadnessThemes
palette instead of following madnessinteractive.cc's scheme (saved as
`"palette"` in `~/.tinker/settings.json`).

## Windows

Tinker opens as many windows as you like, each with its own tabs.

- **⌘N** opens a new window (File > New Window).
- **Drag a tab off the strip** and let go: it moves to a window of its own
  there, and its page keeps running (no reload, so a game or a form is where
  you left it). Dragging a window's only tab just moves the window.
- **Drop it on another window's toolbar or tab strip** and it joins that
  window instead (still running); a window left with no tabs closes.
- **Right-click a tab** (macOS) for Move Tab to New Window, or Move Tab to "…"
  (another window, by the page it shows).
- Closing a window closes its tabs (Reopen Closed Tab brings them back); closing
  the last window quits, as before.
- Sessions save each window's tabs and where it was, and reopen them there,
  the window that was in front on top. The Window menu lists them.
- For scripts: `tinker ctl tab new URL --window new` (or `--window N`),
  `tinker ctl tab move ID --window new|N`, `tinker ctl window list` (each
  window's number, tabs and frame; `GET /api/windows`), and `tinker ctl tab
  list` groups tabs by window. Commands without a tab id (`open`, `js`, `shot`…) act on the
  focused window's active tab.

```bash
tinker ctl tab new https://web.playwos.com/ --jar wos31 --window new
tinker ctl tab new https://web.playwos.com/ --jar wos32 --window new
```

Not yet: a dropped tab joins the end of the other window's strip, not the
spot it was dropped on; where windows overlap, the drop goes to the first one
under the pointer, not necessarily the one in front; on Windows and Linux a
moved tab reloads in its new window.

## Split view

Two or three tabs side by side in one window, for comparing a page with
itself somewhere else: dev against prod, two builds, three jars of one site.
The full guide, with recipes and the API: [docs/split-and-mirror.md](docs/split-and-mirror.md).

![Tinker in split view: one site in three cookie jars side by side](docs/images/split-view.jpg)

*One site in three cookie jars (wos33, wos32, wos31), side by side. The strip shows each tab's pane number and jar; the line under the toolbar sits over the active pane, the third. The ⇄ button by the address bar turns on mirror mode.*

- **⌥⌘2 / ⌥⌘3** (View > Split View) show the tab you're on beside the next
  one or two in the strip (the ones before it if it's at the end), opening
  control-center tabs if there aren't enough. **⌥⌘1** (Single View) goes back
  to one. The split button by the address bar toggles a two-pane split; hold
  or right-click it for its menu (macOS): panes, stacked, single view. The ⇄
  mirror button's menu (macOS) has the mirror settings; elsewhere they're on
  the control center's Settings card.
- **Right-click a tab** (macOS) for Split with Active Tab (or Add to Split
  View, as the third pane), and Remove from Split View; elsewhere, `tinker ctl
  split --tabs`.
- **Click into a pane** and its tab is the active one: the address bar, Back,
  Reload and the keys act on it. The split's tabs wear their pane numbers on
  the strip, and a line under the toolbar sits over the active pane.
- Switch to a tab outside the split and it shows alone; switch back to one of
  the split's and the split comes back. Close one of two and the split ends.
- Each pane is its own page at its own size, so a responsive site lays out
  for a third of the window.
- For scripts: `tinker ctl split 3`, `tinker ctl split 2 --tabs 4,7 --rows`
  (stacked), `tinker ctl split off`; `POST /api/split`; `tinker ctl window
  list --json` shows each window's split.

The shortcuts are Tinker's own actions (`split-view-2`, `split-view-3`,
`single-view`, and `toggle-mirror` for ⇧⌘M), bound on a Mac only (Ctrl+Alt is
AltGr on many Windows and Linux keyboards). You can bind them in
`~/.tinker/keybindings.json` there, though that hasn't been tried yet.

Not yet: a split isn't saved with the session; panes are equal sizes (no
dragging the gap).

### Mirror mode

**⇧⌘M** (View > Mirror Input Across Panes, or the ⇄ button by the address bar
while a split shows): the pane you're in leads and the others follow, so one
hand drives dev and prod at once. Press in any pane and it leads from that
press on, the press included. Turning it on without a split splits two ways
first, the new pane on the control center. Tinker's own pages (the control
center, cookies) stay out of mirroring: a pane on one neither leads nor
follows until it goes on to a web page, though it goes along when the leader
navigates.

- **Pointer**: hover, clicks, double-clicks and drags. On macOS they reach the
  followers as real mouse events (an NSEvent handed to each page), so pages
  get trusted events, CSS `:hover` applies and sliders drag. The pointer
  doesn't move and keyboard focus stays in the leader. On Windows and Linux
  they're dispatched from script instead (`isTrusted` is false there); that
  builds in CI but hasn't been tried.
- **Clicks only**: Settings > Mirror hover off (or `tinker ctl mirror --hover
  off`, remembered) stops sending the pointer's moves: presses, drags and the
  wheel still go. A canvas game played with clicks, drags and the wheel needs
  nothing more, and the followers do less work each frame.
- **Delay**: Settings > Mirror delay (or `tinker ctl mirror --delay 500`,
  remembered) staggers the followers: each takes the leader's clicks that
  long after the pane before it, placed against its screen as it is by then.
  Time for a slower pane to catch up, and to watch each one take it. Scroll
  doesn't wait.
- **Spread**, for testing hit areas and timing: Settings > Mirror spread (or
  `tinker ctl mirror --spread-px 5 --spread-ms 250`, remembered) lands each
  follower's press at random up to that far off the leader's spot, never off
  the element it matched, and up to that much later. A press, its drag and
  its release move and wait together. Seeded: `tinker ctl mirror` shows the
  seed, and `--seed N` repeats the same spread for the same input.
- **Wheel**: over something that doesn't scroll (a game's canvas zooms with
  it, a map), the wheel itself is mirrored at the same spot, as a real wheel
  event on macOS. Over a page or box that scrolls, scroll mirroring moves the
  others instead. A canvas tap or wheel lands on whatever is at that spot in
  each follower: a canvas is one element, so Tinker can't tell when the
  screens differ there.
- **Where**: each event is matched to the same element in the follower (by
  test id, id, name, aria-label, text, or else its place in the page) at the
  same spot inside it, so pages laid out differently still line up. A
  follower without that element isn't clicked blind: the toolbar says so
  ("Pane 2: no button “Save” here, so the click wasn't sent"). When something
  covers the element, the click still goes to that spot and lands on whatever
  is on top, as a user's would; the notice says what covered it.
- **Scroll**: the page and scrolled boxes, by the same fraction of their
  length, from whichever pane scrolls (a trackpad scrolls the pane under the
  pointer, leading or not).
- **Typing**: text fields, textareas, editable regions and selects take the
  leader's value (through the field's own setter, so React and friends
  notice). Enter submits a follower's form unless its page stops it; Escape
  and Tab are passed on. Keys are script events, not OS ones.
- **Address bar, Back, Forward, Reload** (and `tinker ctl open/back/forward/
  reload`): followers go too. A leader that stays on its site takes each
  follower to the same path on the follower's own site (`localhost:3000/todos`
  beside `example.com/todos`); one that leaves for another site takes them
  there.
- Not mirrored: right clicks (the context menu). A click that opens a native
  picker (select menus, file, date and colour pickers) doesn't open it in the
  followers: a select, date or colour value follows instead, a file choice
  doesn't. Only the left button.
- For scripts: `tinker ctl mirror on|off`, `tinker ctl mirror` (who leads,
  events landed and missed, recent notices), `GET`/`POST /api/mirror`.
  `tinker ctl click` and `type` in the leader are mirrored too.

A compare run (below) records a mirror session as steps and can replay it
into new panes.

## Compare runs

A compare run turns a mirroring split into a test: each pane a user (admin
and viewer) or a build, the pane you use leading. After every click, typing
pause, key or navigation, each pane settles and is snapshotted (controls by
role and name, API calls, console errors, named values, a masked
screenshot), and Tinker reports where the panes differ from the one that led,
and from the same step of an earlier run if you give one. A spec says which
differences are expected ("viewers lack Delete").

```sh
tinker ctl compare start --users qa-admin,qa-viewer --url https://app.example.com/devices
# ...use the app in the left pane...
tinker ctl compare stop
tinker ctl compare report   # exits 1 when a step differed unexpectedly
```

Users there are cookie fixtures: each pane opens in a throwaway jar signed in
from one (macOS 14+). Runs, with an HTML report and `junit.xml`, stay in
`~/.tinker/runs`, readable only by you; screenshots are masked before they're
saved (password, one-time-code and card fields always), URLs keep no query
values, API calls no headers or bodies, and password fields are never kept;
console errors keep their text as the page logged it (up to 300 characters).
`tinker ctl compare replay RUN` replays a saved run into new panes (another
build, another environment) and compares every step with it. Also
`/api/compare` and the MCP `compare` tool. Checked on a dev build (macOS)
against a local test page, with script-driven and real mouse and keyboard
input; not yet on a real app, or on Windows or Linux. Guide:
[docs/compare-runs.md](docs/compare-runs.md).

## Cookies and site data

Sign-ins stick: the cookie jar keeps everything for as long as each site asks,
across restarts. **Cookies & Site Data** (Tinker menu, ⇧⌘⌫ on a Mac or
Ctrl+Shift+Delete elsewhere (`open-cookies` in keybindings.json), or the control
center's Settings card; `tinker://newtab/cookies`) shows the jar grouped by
site, and from there you can:

- **Sign out of a site**: type `google.com` and its cookies go, subdomains
  included, along with everything else it stored (local storage, IndexedDB,
  caches, service workers). Reload its tabs afterwards.
- Delete one cookie, one site's cookies, all cookies, or wipe everything.
- **Rules**, saved as `"cookies"` in `~/.tinker/settings.json`: per domain
  (and its subdomains), `keep` (the default), `session` (cleared when Tinker
  quits) or `block`; plus a default for domains without a rule. Default
  `block` or `session` with `keep` rules for trusted sites makes an allow-list.
- **Snapshots** for tests: save the signed-in state, restore it later, or
  keep it as a named fixture.

### Rule scopes

Every rule, and every default, belongs to a scope: `global`, `default` (Tinker
without `--profile`), `ephemeral` (every `--ephemeral` run) or `profile:NAME`.
Rules saved before scopes existed are global. What a profile gets:

1. Of the global rules and its own scope's rules that cover the cookie's
   domain, the most specific domain (the longest) wins.
2. For the same domain, the profile's own rule beats the global one.
3. With no rule, its scope's own default, else the global default.

`tinker ctl cookies rules --scope NAME` (or the page's "what this scope's
profile actually gets") lists the effective rules and where each came from.

The default profile is an **admin**: it sees and edits every scope. Others
can be made admins (`tinker ctl cookies admin NAME on`, saved as
`cookies.admin_profiles`; a Tinker already running as NAME picks it up when it
restarts); `--ephemeral` never is. Anyone else sees global and its own rules
and edits only its own (`--scope this`); Tinker refuses the rest, however it's
asked. Without `--scope`, rule changes go to global. Each Tinker reads
settings.json when it starts and writes it back on a rule change, so with two
running, restart one after changing rules in the other.

```bash
tinker ctl cookies list --domain google.com    # values hidden unless --values
tinker ctl cookies get sid --domain localhost  # print a value; exit 1 if there's none
tinker ctl cookies set sid abc --domain localhost --max-age 3600 --http-only
tinker ctl cookies signout google.com           # cookies + site data
tinker ctl cookies export -o auth.json          # or --playwright for a storageState file
tinker ctl cookies import auth.json --replace   # exactly this jar again (Playwright files too)
tinker ctl cookies rule ads.example block       # keep | session | block | default (drop the rule)
tinker ctl cookies rule google.com keep --scope agent-a
tinker ctl cookies default session               # or --scope NAME; inherit drops a scope's default
tinker ctl cookies rules --scope agent-a         # effective rules for a profile
tinker ctl cookies sites                        # what each site stores besides cookies
tinker ctl cookies wipe --yes
tinker ctl quit                                 # as Cmd+Q: tabs saved, session rules applied
```

Regression and agent kit:

```bash
tinker ctl cookies fixture save signed-in --full   # ~/.tinker/cookie-fixtures/signed-in.json
tinker ctl cookies fixture load signed-in --replace
tinker ctl cookies fixture list
tinker ctl cookies diff signed-in live             # + added, - removed, ~ changed (never values)
tinker ctl cookies diff before.json after.json
tinker ctl cookies watch --json                    # one line per cookie change, as it happens
```

`--full` (on `export` and `fixture save`) adds local storage, using WebKit's
own store export (macOS 15.2+). WebKit won't export IndexedDB or session
storage, so those aren't in it. Restored local storage shows in new tabs; a
tab that's already open keeps the copy it has.

### Jars: a cookie jar per tab

A tab can open in a jar of its own, so one window holds several sign-ins to the
same site side by side: three game accounts, or two users of one chat app.

```bash
tinker ctl tab new https://web.playwos.com/ --jar wos31
tinker ctl tab new https://web.playwos.com/ --jar wos32
tinker ctl tab list        # jar tabs show [wos31], [wos32]
```

Or without a shell: the control center's **Jars** card opens a tab in a jar
you've used or a new one, and right-clicking a tab offers Duplicate Tab, Close
Tab and **Open in Jar** (the same page in another jar, or New Jar…). A tab in a
jar wears the jar's colour along its top and its name before the title.

- Tabs in one jar share cookies, local storage and IndexedDB; other jars and
  the window's own jar see none of it.
- Each named jar gets a colour the first time it's used, the first of eight
  no other jar has (after eight they repeat), saved in
  `~/.tinker/profiles/NAME/jar.json`; edit it to change it.
- A jar is a profile's store: jar `wos31` and `tinker --profile wos31` are the
  same sign-ins. `default` is the default jar, whatever the window runs on.
- Popups (a "Sign in with Google" window) open in their page's jar. New tabs
  (⌘T) open in the window's jar.
- Saved sessions and Reopen Closed Tab keep each tab's named jar; a reopened
  throwaway tab comes back in a new, empty throwaway jar.
- `POST /api/tabs` and the MCP `create_tab` tool take a `jar` too, and answer
  the new tab's id and jar.

**Throwaway jars, for tests.** Jar `temp` is a new, empty jar each time, named
`temp-1`, `temp-2`… so more tabs can join it (`--jar temp-1`). When its last
tab closes it's wiped, and its store is removed (or, if WebKit still holds it,
at the next launch). Throwaway tabs aren't saved with the session.

```bash
tinker ctl cookies fixture save signed-in          # once, while signed in
tinker ctl tab new http://localhost:3000/ --jar temp --seed signed-in
tinker ctl tab new http://localhost:3000/ --jar temp --seed signed-in-other-user
```

`--seed` loads a cookie fixture into the jar before the page opens, so each
tab starts signed in as its own test user. The control center's Jars card and
the tab menu offer throwaway jars too.

**Cookies in a jar.** Every `tinker ctl cookies` command takes `--jar NAME`
(and `POST /api/cookies` and the MCP `cookies` tool take `jar`; `GET
/api/cookies` lists the window's jar), and the Cookies page has a jar picker:
list, sign out, export, fixtures and the rest work on that jar's store. A
jar's cookies follow the rules for scope `profile:NAME` (throwaway jars:
`ephemeral`) once the jar is opened this run (a new tab in it, a `cookies
--jar` command or the page's picker; tabs restored from the last session don't
count yet): from then on, and at quit. Rule changes are the window's either
way.

```bash
tinker ctl jar list                      # jars, open tabs, throwaway or not
tinker ctl cookies --jar wos31 list
tinker ctl jar rename wos31 wos33        # same sign-ins, rules and open tabs
tinker ctl jar delete wos31 --yes        # its store and everything in it
```

Renaming keeps the jar's store (recorded in its `jar.json`, since the new name
would otherwise mean another one), and its colour, cookie rules
(`profile:OLD` becomes `profile:NEW`), open tabs and recently closed tabs come
along. A new jar later made under the old name starts empty. The Cookies page's
jar picker has Rename too.

Deleting a jar needs its tabs closed; it can't be `default` or the window's
own. A window running a profile that isn't an admin (an agent's, or
`--ephemeral`) may use throwaway jars and its own (`PROFILE`,
`PROFILE.anything`) only, so it can't open a tab in your jar. Fixtures are
shared between profiles, though, and `--seed` loads any of them: keep fixtures
of your own sign-ins away from agents.

For agents and tests, a separate jar for the whole window:

- `tinker --profile NAME` runs with the profile's own cookies and storage
  (WebKit's store for that name) and saved tabs (`~/.tinker/profiles/NAME/`),
  so a test account never touches your own sign-ins. Give a second Tinker its
  own port: `--api-port 3010`.
- `tinker --ephemeral` starts with an empty jar and keeps nothing: no tabs are
  restored or saved, and its storage is deleted at the next launch.

What WebKit can't do, and how Tinker gets close:

- **Block isn't refusal.** WebKit has no per-site accept hook, so a blocked
  cookie is deleted as soon as the store reports a change. A page can read a
  cookie it just set for that moment.
- **Session rules at quit** get 1.5 seconds; anything left in the window's jar
  is swept at the next launch, as Tinker starts, and in a tab jar when it's
  next opened. (Checked with `tinker ctl quit`: the sweep finished before exit
  and stuck.)
- Profiles, jars and `--ephemeral` need macOS 14 (WebKit data stores by id).
  A tab's jar is fixed when it opens; to change jar, open the page again.
- A jar keeps its session cookies until something opens it this run (a new
  tab in it, or a `cookies --jar` command; tabs restored from the last session
  don't yet): its rules apply from then, and at quit.
- Cookie management is macOS-only for now. wry's own cookie calls block the UI
  thread on every platform, so Windows and Linux report the jar as unavailable.

## API Endpoints

Tinker provides a comprehensive REST API for automation and testing:

### Core Browser Control
- `POST /api/navigate` - Navigate to URL
- `POST /api/tabs` - Create new tab: `{"url", "jar"?, "seed"?, "window"?}`;
  answers `{"id", "url", "jar", "window"}` once it exists (jar `temp` comes
  back as `temp-N`; window `"new"` as its number)
- `POST /api/tabs/{id}/move` - Move a tab to `{"window": "new"}` or a window's
  number; answers `{"id", "window"}`
- `DELETE /api/tabs/{id}` - Close tab
- `POST /api/tabs/{id}/activate` - Switch to tab
- `POST /api/split` - Split view: `{"count": 2|3, "rows"?}`, `{"tabs": [ids]}` or
  `{"off": true}`, optionally `"window"`; answers `{"window", "split"}`
- `GET /api/mirror` - Mirror mode: who leads, events landed and missed, recent
  notices. `POST /api/mirror` `{"on": true|false, "window"?}` sets it
- `GET /api/cookies?domain=` - Cookies grouped by site
- `POST /api/cookies` - Any cookie operation: `{"op": "sign_out", "domain": "google.com"}`
  (list, set, delete, clear, sign_out, wipe, export, import, sites, rules,
  set_rule, remove_rule, set_default, set_admin, sweep, fixture_save,
  fixture_load, fixture_list, fixture_delete, diff, events); rule operations
  take `scope`, cookie operations `jar` (a tab jar's store). Plus `jars`,
  `rename_jar` and `delete_jar`
- `POST /api/quit` - Quit as Cmd+Q does
- `GET /health` - Up? With the version, pid and profile

### Visual Testing
- `POST /api/screenshot` - Capture screenshot
- `POST /api/visual/baseline` - Create a visual baseline: `{"test_name"}`; answers its path,
  width and height
- `POST /api/visual/test` - Run a visual regression test: `{"test_name", "tolerance"?,
  "max"?}`; answers `passed`, the percent of pixels changed and the diff image's path (up to 30s)

### DOM Inspection & Interaction
- `POST /api/element/find` - Find elements with CSS/XPath/text selectors
- `POST /api/element/interact` - Click, type, hover, scroll elements, as DOM calls (hover sends
  `mouseover` only, so CSS `:hover` doesn't apply)
- `POST /api/element/highlight` - Highlight elements for debugging
- `POST /api/element/wait` - Wait for element conditions
- `POST /api/javascript/execute` - Execute JavaScript in page
- `GET /api/page/info` - Extract page information

### Network Monitoring
- `POST /api/network/start` - Start network monitoring
- `POST /api/network/stop` - Stop network monitoring
- `GET /api/network/stats` - Get network statistics
- `GET /api/network/export` - Export HAR 1.2; `?raw` answers the HAR document itself, to save as
  a `.har` file
- `POST /api/network/filter` - Keep only matching requests: `{"filter": {...}}` with any of
  `url_pattern`, `method`, `resource_type`, `status_code_min`, `status_code_max`, `failed_only`
- `POST /api/network/clear-filters` - Clear all filters

### Performance
- `POST /api/performance/start` / `stop` - Start and stop monitoring (🚧 nothing is collected in
  the background yet; every read below measures the page when asked)
- `GET /api/performance/metrics` - Collect current metrics
- `GET /api/performance/core-web-vitals` - LCP, FID, CLS, INP, TTFB, FCP, each null where the
  engine doesn't report it (CLS in WebKit; FID and INP until real input)
- `GET /api/performance/memory` - DOM nodes, and JS heap where the engine reports it (null in
  WebKit); listener count 🚧 (null)
- `GET /api/performance/summary` - Aggregate summary
- `POST /api/performance/profiling/start` / `stop` - JS profiling (🚧 records only the span's
  duration; no function samples yet)
- `POST /api/performance/marker` - Add a custom marker
- `POST /api/performance/measure` - Measure between two markers: answers `duration_ms`, or which
  marker is missing

### Console
- `POST /api/console/start` - Start console monitoring
- `POST /api/console/stop` - Stop console monitoring
- `GET /api/console/logs` - Retrieve captured logs
- `POST /api/console/clear` - Clear the log buffer
- `POST /api/console/filter` - Filter by level

### Recording & Playback
- `POST /api/recording/start` - Start recording the tab's browser events (navigations, tabs,
  titles, console, network; not clicks or typing)
- `POST /api/recording/stop` - Stop recording
- `POST /api/recording/pause` / `resume` - Pause and resume
- `POST /api/recording/save` / `load` - Persist and restore recordings (save works during a
  recording or after stop, and answers the path and event count)
- `POST /api/recording/assertion` - Attach an expected-state assertion (🚧 stored; nothing checks
  it on replay yet)
- `POST /api/recording/snapshots` - Enable periodic snapshots (🚧 each holds only its time so far)
- `POST /api/playback/start` / `stop` / `pause` / `resume` - Replay the loaded recording in the
  window: its navigations and tab changes
- `POST /api/playback/seek` - Seek to a timestamp
- `POST /api/playback/step/forward` / `backward` - Step through events (forward runs the next
  one; backward steps back without undoing)
- `POST /api/playback/speed` - Set playback speed (0.1 to 10×)
- `POST /api/playback/loop` - Looping on or off: `{"enable": true|false}`
- `GET /api/playback/state` - State, position and duration (ms), event index and count, speed,
  looping

### Real-time Control
- `WS /ws` - WebSocket: browser events out, `BrowserCommand` JSON in (results aren't sent back
  on the socket)
- MQTT - with `--broker-url`, events on `browser/...`; add `--mqtt-control` (or
  `TINKER_MQTT_CONTROL=1`) and commands on `browser/command` drive the browser. Off by default:
  anyone who can publish to the broker would drive your signed-in browser
- `GET /health` - Health check
- `GET /api/info` - Browser and capability info

## MCP Server (AI Agent Control)

Tinker serves the Model Context Protocol so agents like Claude can drive it.
The macOS app serves it over HTTP on its API port (elsewhere, start Tinker with
`tinker ctl start` or `--api`), so an agent attaches to the browser you already
have open and signed in:

```bash
claude mcp add --transport http tinker http://127.0.0.1:3003/mcp
```

Or let a client start its own Tinker over stdio:

```bash
cargo run -- --mcp --url https://example.com          # its own window
cargo run -- --mcp --headless                          # protocol only, no page
```

```json
{
  "mcpServers": {
    "tinker": { "command": "tinker", "args": ["--mcp"] }
  }
}
```

Only local tools get in: the API (REST, `/ws` and `/mcp`) refuses requests
whose Host isn't loopback and any request carrying an `Origin` header, which a
web page's fetch, XHR, form post and WebSocket always carry (the plain GETs a
page can send without one, from an image or a link, only read, and the page
can't see the answer). Tinker is signed in to your accounts; no page should be
able to drive it. Pages reach Tinker's own side only as data: a title or URL
goes into the toolbar's scripts as a JSON literal, and an answer to a script
counts only from the tab or toolbar it was sent to, carrying a token only that
script holds. Cookie, new-tab and settings requests count only from Tinker's
own pages: by the URLs WebKit reports for the tab, the page it last committed
and the frame that sent them (never a URL the page names), and with the token
Tinker served the page with, which no web page can read. On macOS Tinker
hears only a tab's page, never the frames in it; WebView2 lets only the page
post; WebKitGTK reports only the tab's URL, so on Linux a frame passes for its
page. Mirror mode keeps Tinker's own pages out: no pane's events go into one,
and none come out.

Then ask Claude to control the browser:
- "Open madnessinteractive.cc/dashboard and tell me what's on it"
- "Find the search button and click it"
- "List my tabs and switch to the docs"

### Available MCP Tools

- **Navigation**: navigate, go_back, go_forward, reload, list_tabs, create_tab (`jar`, `seed`, `window`; answers the tab's id, jar and window), close_tab, switch_tab
- **Cookies**: cookies (the `/api/cookies` operations: sign out of a site, snapshots, rules, `jar` for a tab jar, `jars`, `rename_jar`, `delete_jar`)
- **Compare**: compare (multi-user and regression runs on a mirroring split: `op` start, checkpoint, stop, status, list, report, open, replay)
- **Visual Testing**: take_screenshot, create_visual_baseline, run_visual_test
- **DOM Interaction**: find_element, click_element, type_text
- **JavaScript**: execute_javascript, get_page_info
- **Network**: start_network_monitoring, stop_network_monitoring, get_network_stats, export_network_har
- **Console**: start_console_monitoring, stop_console_monitoring, get_console_logs, clear_console_logs
- **Performance**: start_performance_monitoring, stop_performance_monitoring, get_core_web_vitals, get_memory_metrics, get_performance_summary
- **Recording & Replay**: start_recording, stop_recording, save_recording, load_recording, start_playback, stop_playback, get_playback_state, step_playback

**What comes back.** Page reads (`get_page_info`, `execute_javascript`,
`find_element`, `click_element`, `type_text`, `take_screenshot`) wait up to 10s
for the page's answer, and so do the performance reads (`get_core_web_vitals`,
`get_memory_metrics`, `get_performance_summary`), measured when asked.
`create_visual_baseline` and `run_visual_test` wait up to 30s for the baseline's
path or the verdict (passed, percent changed, diff image). Monitor
reads (`get_console_logs`, `get_network_stats`, `export_network_har`,
`get_playback_state`, `list_tabs`) answer from what the engine has collected:
every page reports its console from its first line (on by default), and
fetch/XHR while network monitoring is on. `create_tab`, `cookies` and
`compare` wait for the browser's answer too, and `displays`, `show_on_display`
and `release_display` for the screens'. Everything else is an action that
replies `"Command '<name>' sent successfully"` without confirming the outcome.
A tool that runs and fails (the page throws, or doesn't answer in 10s) returns
an `isError` result with the page's message; an unknown tool or a missing
argument is a protocol error, except that the display tools and `cookies`
answer a missing argument with an `isError` result (and `compare` with no `op`
reports status).

See [MCP Server Documentation](docs/mcp-server.md) for the protocol and
per-tool arguments (`cookies`, `compare` and `create_tab`'s `jar`, `seed` and
`window` aren't in it yet).

## Shared displays

Tinker can run a lab monitor that AI agents share: `tinker --display --kiosk`
shows a home view full screen and announces itself over MQTT; agents claim the
least recently used free screen at a site to show a named view for a few
minutes, then give it back. Alarms take precedence. Screens only open the views
configured on them.

```bash
tinker ctl displays boston                        # a line per screen
tinker ctl show freezer/F-12/chart --site boston --minutes 10 --by agent-7
tinker ctl release boston/freezer-room/wall-1 --by agent-7
```

MCP: `displays`, `show_on_display`, `release_display`. Setup, rules, topics
and security: [docs/displays.md](docs/displays.md).

## Documentation
- [Getting Started](docs/getting-started.md) - Install, build, run
- [Shared Displays](docs/displays.md) - Lab monitors that agents share
- [Split View and Mirror Mode](docs/split-and-mirror.md) - Tabs side by side, driven from one pane: settings, recipes, reference
- [Compare Runs](docs/compare-runs.md) - A mirroring split as a multi-user or regression test: steps, checks, specs, baselines, reports
- [Contributing](CONTRIBUTING.md) - Join the guild! Its architecture notes are from January 2025, before real tabs, windows, MCP and compare runs; the roadmap and the guides describe the code as it is now
- [Changelog](CHANGELOG.md) - The first week of work, January 2025 (dated 2024 in the file); later history is in the git log and the GitHub releases (v0.2.0 to v0.3.0)
- [Roadmap](ROADMAP.md) - Future development plans
- [Lessons Learned](LESSONS_LEARNED.md) - Engineering insights

## Project Status

Tinker works and is useful, with the caveats below. Status here was checked
claim by claim against the code on January 1, 2027; see the
[roadmap](ROADMAP.md) for a per-capability breakdown citing the implementing
files.

**Verified**: January 1, 2027, on macOS · `cargo test --locked` → 564 passed, 0
failed · replay, MQTT control, `/ws`, vitals, HAR export and the visual, measure
and playback answers checked live on a dev build · CI builds and tests Linux,
macOS, and Windows on every push (`.github/workflows/ci.yml`)

### What works

- **Daily driver on macOS** — installable `Tinker.app`, session saved on quit
  and restored on launch, sign-ins kept, chrome that follows
  madnessinteractive.cc's color scheme (or a pinned MadnessThemes palette), an
  optional unified title bar, a
  control center on new tabs, shortcuts through the menu bar that you can change
- **Core engine** — window and WebView creation, navigation, HiDPI layout
  across displays
- **Real tabs** — one webview per tab, so switching keeps each page's state
  and scroll position; native back/forward; links that open a new window open
  a tab; ordered tabs with stable ids, saved and restored in order
- **Multiple windows** (macOS) — ⌘N, tabs moved into their own window with the
  page still running (dragged off the strip, from the tab menu, or `tinker ctl
  tab move`), saved and reopened where they were; the drag itself hasn't been
  checked with a real mouse yet
- **Split view** — two or three tabs side by side (or stacked) in one window,
  the pane you click into the active one
- **Mirror mode** — in a split, the pane you're in leads and the others follow:
  pointer (real OS mouse events on macOS), scroll, form values and the address
  bar, matched element to element, with a notice where a follower can't follow
- **Popups as tabs** — on macOS a `window.open` popup opens as a tab that keeps
  `window.opener`, which sign-in popups such as Google's post their result
  back through (checked with a local opener page; a real Google sign-in hasn't
  been verified end to end yet). When the popup closes itself, so does its
  tab, and the page that opened it comes back to the front
- **Cookie jars per tab** (macOS 14+) — several sign-ins to one site side by
  side, each tab's jar colour-marked; throwaway jars for tests, seeded from
  cookie fixtures; cookie tools, rules and deletion per jar
- **Control surfaces** — `tinker ctl` (which can start Tinker itself), REST
  API, WebSocket at `/ws` (events out, commands in), MQTT (events, and commands
  with `--mqtt-control`), and MCP for AI agents (HTTP at `/mcp`, or stdio)
- **DOM automation** — CSS/XPath/text selectors, click/type/hover/scroll,
  element highlighting, JavaScript execution, with the page's result returned
- **Visual testing** — baselines and pixel-level diffing, the verdict and diff
  image returned over REST and MCP
- **Recording and replay** — record a tab's browser events (navigations, tabs,
  titles, console, network), save and load them, and replay the navigations
  and tab changes in the window with seek, step, speed and looping

### Known gaps

- **WebKit reports less than Chromium.** On macOS there's no CLS or JS heap
  size (WebKit has neither; they read null), and network capture covers fetch
  and XHR, not images, scripts or stylesheets.
- **FID and INP need real input.** Browsers time only trusted input, so
  Tinker's own scripted clicks never produce them, and they haven't been
  checked with a person's clicks yet.
- **No screenshots on Linux yet** (macOS uses WKWebView snapshots, Windows the
  WebView2 DevTools); they capture the visible page, not the full scroll height.
- **Windows and Linux are built and tested in CI, not used.** The December
  chrome (unified title bar, HiDPI layout, theme sync) has only been checked by
  hand on macOS.
- **Popups lose their opener on Windows and Linux.** There a `window.open`
  popup is a fresh tab on its URL, so a sign-in popup that reports back through
  `window.opener` can't finish.
- **Single-tab recordings hold browser events, not input.** Clicks, typing
  and scrolling aren't recorded, so replay repeats navigations and tab
  changes, and they can't become tests or reports (they save as JSON). Compare
  runs record and replay clicks and typing, check each step against the saved
  run, and write an HTML report and `junit.xml`.
- **Keyboard input isn't exposed.** `browser/keymap.rs` handles shortcuts
  (`GET /api/keys` and `tinker ctl keys` list them), but nothing over the API
  or MCP sends a key press: `type` sets a field's value, and compare replays
  repeat a recorded Enter, Escape or Tab as script events. So keyboard-driven
  testing (tab order, accessibility) isn't scriptable yet.
- **Recording assertions are inert.** Single-tab recordings can store expected
  state, but nothing checks it on replay and there's no authoring UX. Compare
  runs have checks, specs and pass/fail verdicts.
- **Profiling and recording snapshots are stubs.** A JS profile records only
  its duration, and a recording snapshot only its time.

### Getting it running

`cargo build` needs system libraries that aren't in `Cargo.toml` — GTK and
WebKitGTK development headers on Linux. A cold clone fails without them, in a
dependency, with an error that doesn't name the fix. See
[Getting Started](docs/getting-started.md).

## Testing

```bash
cargo test
```

The Rust suites need no running browser. For manual smoke tests against a live
instance, see [`tests/integration/README.md`](tests/integration/README.md).

## License

This workshop is licensed under the MIT License - see the [LICENSE](LICENSE) file for details.