# Shared displays

Tinkers on monitors that AI agents share. Each screen runs Tinker in display
mode and announces itself over MQTT; an agent asks for a *named view* on the
least recently used free screen at a site, holds it for a few minutes, and
gives it back. The aim is lab monitors that show people what matters (a
freezer's temperature chart when it starts to fail), driven by agents that
only ever read a line per screen.

Status: pilot. Verified on the workshop broker with a test screen (see the
roadmap). Not yet built: broker credentials and TLS, and per-site display
accounts (profiles, M7).

## Run a screen

Create `~/.tinker/display.json` on the machine driving the monitor:

```json
{
  "screen": "boston/freezer-room/wall-1",
  "broker": "mqtt://BROKER_HOST:4140",
  "home": "overview",
  "default_minutes": 5,
  "views": {
    "overview": "https://madnessinteractive.cc/dashboard",
    "freezer/F-12/chart": "https://example.lab/freezers/F-12"
  }
}
```

- `screen` is `site/room/name`: letters, digits, `-` and `_`.
- `views` are the only pages this screen will ever open. Agents ask for them
  by name; nothing on the broker can send a screen to any other URL.
- `home` is shown when nobody holds the screen, and after every claim.
- `broker` may be left out if `TINKER_BROKER` or `AWSIP`/`AWSPORT` is set.

Then:

```bash
tinker --display --kiosk      # or TINKER_DISPLAY=1 TINKER_KIOSK=1
```

`--kiosk` is borderless full screen with no toolbar. A display never restores
or saves tabs, so it won't disturb a personal Tinker's session. One caveat:
two Tinkers from the same app on one Mac share a sign-in store; give a
display its own machine (or wait for profiles, M7).

## Drive screens (agents and shells)

From a shell:

```bash
tinker ctl displays boston                     # one line per screen
tinker ctl show freezer/F-12/chart --site boston --minutes 10 --by agent-7
tinker ctl show freezer/F-12/chart --site boston --alarm --by alarm-bot
tinker ctl release boston/freezer-room/wall-1 --by agent-7
```

Over MCP (the running app at `http://127.0.0.1:3003/mcp`, or `tinker --mcp`):

| Tool | Does |
|---|---|
| `displays {site?}` | One line per screen: what it shows, who holds it, time left, last used, its views |
| `show_on_display {view, site?, screen?, minutes?, priority?, by?}` | Claims the least recently used free screen under `site` that knows `view` (or `screen` itself) and answers which |
| `release_display {screen, by?}` | Gives it back |

A roll call line looks like:

```
boston/freezer-room/wall-1  showing freezer/F-12/chart  held by agent-7 (4m12 left)  last used 48s ago
```

The broker comes from `--broker`, then `TINKER_BROKER`, then `AWSIP`/`AWSPORT`,
then `"broker"` in `~/.tinker/settings.json` (the app doesn't see shell
variables, so set it there for the app's MCP tools), then `display.json`.

## The rules

Each screen is the only judge of its own state; there's no central allocator.

- A free screen takes any claim for one of its views. Its holder may switch
  views or `extend`.
- Claims last `minutes` (the screen's `default_minutes` when omitted; 60 at
  most). When one runs out the screen goes home.
- An `alarm` claim takes a screen held for routine use. A routine claim never
  takes one from anybody.
- Only the holder (`by`) releases or extends. Use a name per agent.
- `show` without `--screen` tries free screens first, least recently used
  first, then (for alarms) screens it may take over; if a screen refuses, it
  tries the next.
- A screen that drops is marked offline by its MQTT last will; one whose
  heartbeat (every 15s) is older than 90s counts as gone.

## Topics

Under `tinker/display/<site>/<room>/<name>/`:

| Topic | Who writes | What |
|---|---|---|
| `state` (retained) | the screen | `{screen, showing, owner, priority, until, last_used, seen, health, views}`; `until`, `last_used`, `seen` are Unix seconds |
| `cmd` | agents | `{"op": "show", "view", "by", "minutes"?, "priority"?: "routine"\|"alarm", "request"?}`, `{"op": "extend", "by", "minutes"}`, `{"op": "release", "by"}` |
| `event` | the screen | `{request, by, screen, accepted, reason}` for each command |

Clear a retired screen's retained state with an empty retained message:
`mosquitto_pub -h HOST -p PORT -t tinker/display/<site>/<room>/<name>/state -r -n`.

## Security

- **What's on the broker:** screen names, view names, holder names and times.
  No URLs, page content or browsing history.
- **What the broker can make a screen do:** switch between its configured
  views. Nothing else; the old `browser/command` topic is not involved.
- **The workshop broker is anonymous.** Anyone who can reach it can claim a
  screen (within the rules above). Customer sites need per-device broker
  credentials, TLS and topic ACLs (a screen publishes only its own topics),
  and a read-only display account per site. None of that is built yet.
