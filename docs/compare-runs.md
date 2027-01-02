# Compare runs

A compare run turns a mirroring split into a test. Each pane is one side of
the comparison: a user (admin and viewer), a build (dev and prod), or both.
You use the leading pane as usual and mirroring repeats each action in the
others. After every action Tinker waits for each pane to settle, then
snapshots it: the controls on the page by role and name, its API calls, its
console errors, the values you named, and a screenshot. It reports where the
panes differ from the pane that led, and optionally where each pane differs
from the same step of an earlier run.

The comparison is mostly about structure. Two users seldom see identical
pixels (names, counts, avatars), but the same page should offer the same
buttons and make the same calls. When it shouldn't, because a viewer isn't
meant to have Delete, you say so in a spec and that difference becomes
expected.

Status: built on macOS, December 31, 2026. Checked on a dev build against a
local test page, with two users opened from cookie fixtures and input typed
and clicked from script in the leading pane (details under
[What was checked](#what-was-checked)). Not yet checked: real mouse input in a
visible window, EM's app or any other real app, and Windows or Linux (they
build in CI).

## Start a run

There are three ways, all ending in a mirroring split with a run going.

**The split on screen.** Split two or three tabs (`tinker ctl split 2`, or
⌥⌘2), sign each pane in however you like (jars help: one jar per user),
then:

```sh
tinker ctl compare start --name "devices page by role"
```

**Name the panes.** The same, with each pane's user given in order. Names
label the report, and roles are what allowances match on:

```sh
tinker ctl compare start --users admin,viewer
```

With a spec, `users` can carry roles too (`{"name": "dana", "role": "admin"}`).
`--users` given alongside a spec keeps the spec's role for each user: by
name, else by position.

**Open a pane per user.** Save a cookie fixture for each test user once:
open a tab in a throwaway jar, sign in, and save it.

```sh
tinker ctl tab new --jar temp https://app.example.com/login
# sign in as the QA admin, then (with the jar the tab shows, e.g. temp-1):
tinker ctl cookies --jar temp-1 fixture save qa-admin
```

Then a run can open them itself, each in a fresh throwaway jar signed in from
its fixture (macOS 14 and later), split side by side:

```sh
tinker ctl compare start --users qa-admin,qa-viewer --url https://app.example.com/devices
```

Mirroring goes on when a run starts. The pane you use leads. Then use the
app: click, type, navigate. Stop when you're done:

```sh
tinker ctl compare stop        # waits until the last step is written
tinker ctl compare report      # exits 1 when a step differed unexpectedly
tinker ctl compare open        # the HTML report in a new tab
```

Over the API or MCP, `stop` answers at once; `report`, a baseline or a
replay of that run answers "still being written" until `status` shows
`written: true`.

`compare status` shows the run as it goes: steps, verdict counts and the
latest unexpected differences. The window's notice line says the same.

## Steps

A step is everything done since the last snapshot. A new step starts with:

- a click or a drag (press to release, double clicks included);
- typing in a field, once it pauses for 0.8 s;
- a key (Enter, Tab, Escape...), which first ends any typing before it;
- the wheel or scrolling;
- the address bar, Back, Forward or Reload;
- `tinker ctl compare checkpoint "after save"`, a step of its own.

Then each pane settles:

1. Followers get time to replay the action: 4 s, plus mirroring's stagger
   and spread if those are set.
2. The page has loaded, isn't leaving, has no fetch or XMLHttpRequest
   running (requests running since well before the step, like long polls,
   don't count, nor ones the spec ignores), and its DOM hasn't changed for
   `settle.quiet_ms` (500 ms). Changes inside masked areas don't count, so a
   live clock doesn't hold the page up.
3. Past `settle.timeout_ms` (10 s) the pane is snapshotted anyway, marked as
   not settled with the reasons.

If you act again before the panes settle, the new action joins the step,
which is marked as merged.

## What's compared

The pane that led the step is the reference: every other pane is compared
with it. With a baseline, each pane is also compared with itself in the same
step of the baseline run.

| Check | Finds | Severity |
|---|---|---|
| Route | A pane on another path (IDs in paths compared as `:id`) | fail |
| Controls | A control the reference has and the pane lacks, or the other way round, by role and accessible name (names compare case-insensitively, digits as `#`). A page with more than 2000 controls (or 30000 elements) isn't compared control by control: an info finding says so | fail for buttons, links, fields and the like; warn for headings and landmarks |
| Control state | Checked, disabled, expanded, selected... differs | warn |
| API | An endpoint (method and path template) called in one and not the other | warn |
| API status | The status class differs (2xx, 3xx, 4xx, 5xx), or the call failed | fail |
| Server errors | Any 5xx, even in every pane | fail |
| Console | An error in the pane and not the reference (uncaught exceptions and rejections too; numbers, IDs and URLs normalised) | fail; warn when every pane has it |
| Values | A named region's text, which should be the same (or should differ) | fail |
| Dialogs | An alert, confirm or prompt in one and not the other | warn |
| Title | The page title differs | info |
| Settle | A pane didn't settle in time, or failed to answer | warn; error |
| Landing | A follower couldn't replay part of the action | warn |
| Visual | More than `visual.tolerance` of the pixels changed, masks blacked out first. Against the baseline always; across panes only with `visual.cross_pane` | fail |

Each step gets a verdict:

- **same**: nothing differs;
- **expected**: the only differences are allowed by the spec, or informational;
- **unexpected**: a warn or fail difference that no allowance covers;
- **error**: a pane couldn't be snapshotted.

## A spec

A spec is a JSON file: who the panes are, what to hide, what to read, and
which differences are expected.

```json
{
  "name": "devices by role",
  "users": [
    { "name": "qa-admin", "role": "admin" },
    { "name": "qa-viewer", "role": "viewer" }
  ],
  "masks": [".clock", "[data-live-reading]"],
  "regions": [
    { "name": "device count", "selector": "#device-count", "expect": "same" }
  ],
  "allow": [
    { "id": "viewer-no-delete", "why": "viewers can't delete devices",
      "role": "viewer", "lacks": "button:/delete|remove/" },
    { "why": "viewers are refused the audit log",
      "role": "viewer", "api": "GET /api/audit", "status": [403] }
  ],
  "ignore_requests": ["/analytics", "/heartbeat$/"],
  "visual": { "tolerance": 0.01, "threshold": 0.1, "cross_pane": false },
  "settle": { "quiet_ms": 500, "timeout_ms": 10000 }
}
```

```sh
tinker ctl compare start --spec devices.json --url https://app.example.com/devices
```

| Field | Meaning |
|---|---|
| `name` | The run's name in reports |
| `url` | The page users' panes open at (or `--url`) |
| `users` | 2 or 3, in pane order: `name`, `fixture` (defaults to the name), `role` |
| `masks` | CSS selectors blacked out of screenshots before they're saved, and left out of settling |
| `regions` | Named values to read: `name`, `selector`, `expect` (`same`, `differ` or `any`) |
| `allow` | Expected differences (below) |
| `ignore_requests` | Requests to leave out of settling and the API check: substrings of the path, or `/regex/` |
| `visual` | `tolerance` (fraction of pixels that may change), `threshold` (per-pixel difference that counts), `cross_pane` |
| `settle` | `quiet_ms` (100 to 10000) and `timeout_ms` (1000 to 120000) |

Unknown fields are errors, so a typo doesn't silently do nothing.

An allowance covers the findings that match every field it sets:

| Field | Matches |
|---|---|
| `role`, `user` | Findings on panes of that role or user |
| `check` | One check: `route`, `controls`, `api`, `console`, `values`, `dialogs`, `settle`, `visual`, `landing`, `title` |
| `lacks`, `extra` | Controls the pane may lack, or may have only it: `role:name`, `role:/regex/`, `*:name` |
| `api` | Endpoints that may differ: `METHOD /path` (a path or a template like `/devices/:id`), `* /regex/` |
| `status` | With `api`: the statuses those panes may get |
| `region` | A region that may read differently |
| `route` | A path those panes may be on instead |
| `key` | A finding's key, exactly or as `/regex/` (keys are in the report) |

`id` and `why` show in the report next to what they allowed.

## Baselines

`--baseline RUN` compares every step with the same-numbered step of an
earlier run, pane by pane: the same checks, plus a screenshot diff with
changed regions boxed. Do the same things in the same order, and a release
that moved a value, dropped a button or started failing a call shows up as an
unexpected step.

```sh
tinker ctl compare list
tinker ctl compare start --users qa-admin,qa-viewer --url https://staging.example.com/devices \
    --baseline 20261231-024531-default-2723
```

## Replays

A saved run can be replayed into new panes, against another build or
environment, and every step compared with the saved one:

```sh
tinker ctl compare replay 20261231-024531-default-2723
tinker ctl compare replay 20261231-024531-default-2723 --url https://staging.example.com/devices
```

When the saved run opened its panes from fixtures, the replay opens the same
users again (at the saved run's first page, or `--url`). `--users` opens
others, keeping the saved roles (by name, else by position); a `--spec` with
users opens those. Otherwise it replays into the split on screen, which needs
as many panes. Each recorded step is replayed in order: its actions at their
recorded spacing (pauses over 5 s cut to 5 s), a gesture's events at theirs
(a gesture longer than 10 s is sped up), typing, keys, the wheel and
scrolling, each sent to every pane as mirroring sends it to a follower (real
OS events on macOS). A recorded navigation goes to the same place on each
pane's own site, as mirroring takes followers along; after it, the step's
next action waits for the new pages (10 s at most). Then the panes settle as
one step, compared across panes and with the saved run's step (its baseline,
unless `--baseline` names another). The run ends by itself after the last
step.

While a replay runs every pane follows and none leads: hands off until
`compare status` says it's finished.

Replays work from what was kept, so:

- password, one-time-code and card fields replay empty: sign users in with
  fixtures rather than by typing;
- navigation replays to the address without its query values;
- what a page does on its own timing (a toast that disappears) may come out
  differently, as it would by hand.

## Reports and files

Every run gets a folder in `~/.tinker/runs/<run>/`:

| File | Holds |
|---|---|
| `run.json` | The run: name, profile, window, panes, spec, baseline, state |
| `steps.jsonl` | One line per step: its actions, each pane's snapshot, the findings and the verdict |
| `summary.json` | Verdict counts and each step's line in the report |
| `report.html` | The report: a static page, no scripts |
| `junit.xml` | A test case per step, failing when unexpected, for CI |
| `shots/` | Each pane's masked screenshot per step, thumbnails, and diff images |

`compare open` shows the report at `tinker://runs/<run>/report.html`. The
control center's Compare runs card lists the latest runs. Report pages run no
scripts, so Tinker's page tools that run script there (`tinker ctl info`,
`find`, `click`) don't work on them; `shot` does. Use
`tinker ctl compare report` to read one from a shell.

## What's kept, and what isn't

Runs stay on this machine. Use QA accounts and test organisations even so:
screenshots and page text are whatever the app shows.

- The run folder is readable only by you (folders 0700, files 0600), and
  Tinker serves and lists a run only to the profile that made it (admin
  profiles see all).
- Screenshots have masks blacked out before they're first written, and
  password, one-time-code and card fields are always masked, spec or not.
  When a page can't be measured for its masks, no screenshot is kept.
- URLs keep their origin, path and query keys; query values are dropped.
  `data:`, `blob:` and `javascript:` URLs keep only their scheme.
- API calls keep method, path, template, query keys, status, timing and size:
  never headers or bodies.
- Console errors keep their text, up to 300 characters, as the page logged
  it.
- Typed values are kept in `steps.jsonl` as the step's action, except in
  password, one-time-code and card fields: those are never kept (a password
  field stays secret after a "show password" switch).
- Tinker's own logs name runs by id and count things; they don't carry URLs,
  labels or page text from runs. The rest of Tinker's logging keeps the same
  rule: no console text, page titles or typed values at any level, and page
  URLs only at debug, where they lose their query values, fragment and
  user:password as they do here.

## From scripts and agents

| Surface | |
|---|---|
| Command line | `tinker ctl compare start / checkpoint / stop / status / list / report / open / replay` (`--json` for the raw answer) |
| API | `GET /api/compare` (status), `POST /api/compare {op, ...}`, `GET /api/compare/runs?limit=` |
| MCP | the `compare` tool, with `op`: `start`, `checkpoint`, `stop`, `status`, `list`, `report`, `open`, `replay` |

`op: start` takes `users`, `url`, `spec` (the spec's JSON), `name`,
`baseline` and `window`; `op: replay` takes `id` and the same. Both answer
at once; follow the run with `status`.

## Limits

- **Keep the run's window visible.** A hidden, minimised or covered window
  throttles its pages' timers to seconds apart, so pages are slow to do what
  they'd do at once on screen. Tinker still settles them (it polls each pane
  itself), and notes a hidden window in each pane's settle reasons.
- One run at a time.
- Steps come from mirrored actions. What you do in a follower isn't mirrored
  or recorded, except a press there, which takes the lead (as in mirror
  mode).
- Pixel diffs across panes only make sense for the same user on different
  builds, so they're off unless `visual.cross_pane` is set.
- Panes of a split differ in width by a point when the window doesn't divide
  evenly. Screenshots up to 2% apart in size are compared over their common
  area; further apart, they aren't compared (an info finding says so).
- A run's window size is whatever the window is: compare against a baseline
  made at the same size, or its screenshots won't be comparable.

## What was checked

On a dev build (macOS), with a test page whose controls, calls and console
depend on a `role` cookie:

- `compare start --users qa-admin,qa-viewer --url ...` opened two throwaway
  jars signed in from the fixtures, split them and snapshotted the start.
- The viewer's missing Delete button was allowed by the spec's allowance; its
  missing Settings link was reported as unexpected.
- Typing in a field and clicking Save from script in the leading pane became
  two steps; both landed in the follower (2 of 2 events each). The Save step
  found the viewer calling a different endpoint, getting a 404 and logging a
  console error (normalised as `Save failed for user <n>: <n>`).
- Screenshots were masked (the live clock blacked out), the follower showed
  the typed text, the folder and files were 0700 and 0600.
- `compare report` listed each step's unexpected findings and exited 1;
  `junit.xml` had a failing test case per step; `compare open` served the
  report at `tinker://runs/...` with its images under its CSP.
- A second run with `--baseline` and the page's total changed from 1234 to
  1299 reported the changed value in every step, in both panes.
- A run on a split already on screen, with `--users` naming its panes,
  reported the panes being on different routes.
- The page side settled with masks, reported two hanging requests as pending
  and ignored them when told to, and was found to stall in a hidden window
  until the engine polled it (fixed).
- `compare replay` of the four-step run opened both users again, typed and
  clicked in both panes (2 of 2 events landed in each), and matched the
  saved run step for step. A replay against the page with its status text
  changed ("Saved" to "Stored") reported nothing: that text is neither a
  control nor a named region, and the pixel change was under the 1%
  tolerance. A region with `"expect": "same"` would have caught it.
- After a review's fixes: `compare stop` waited for the last step (about
  2.5 s) and the `report` right after it had all three steps; the password
  field was blacked out of every screenshot though the spec only masked the
  clock; a replay matched its run, and mirroring had a leader again after
  it.
