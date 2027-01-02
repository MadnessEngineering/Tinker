# Split view and mirror mode

Two or three tabs side by side in one window, and a way to drive them all
from the one you're in. Made for comparing a page with itself somewhere else:
dev against prod, two builds, one site signed in to three cookie jars, or one
flow repeated across accounts.

![Tinker in split view: one site in three cookie jars side by side](images/split-view.jpg)

*One site in three cookie jars (wos33, wos32, wos31), side by side. The strip shows each tab's pane number and jar; the line under the toolbar sits over the active pane, the third. The ⇄ button by the address bar turns on mirror mode.*

Status: built on macOS, December 30, 2026. Checked on a dev build through
`tinker ctl`, with input dispatched from script in the leading pane and each
follower logging what reached it, then on December 31 with real OS mouse and
keyboard input (driven through Hammerspoon): the options menus, clicking into
a pane, a real press in a follower taking the lead, scrolling over a
follower, Enter submitting a follower's form, the tab menu items and the
keyboard shortcuts (details under [What was checked](#what-was-checked)).
Windows and Linux build in CI but haven't been tried; there, mirrored pointer
events come from script, not the OS.

## Split view

### Open and close

| To | Keys (Mac) | Menu | Command line |
|---|---|---|---|
| Show this tab and the next | ⌥⌘2 | View > Split View: Two Panes | `tinker ctl split 2` |
| ...and the one after | ⌥⌘3 | View > Split View: Three Panes | `tinker ctl split 3` |
| Back to one tab at a time | ⌥⌘1 | View > Single View | `tinker ctl split off` |
| Pick the tabs | | Tab right-click > Split with Active Tab | `tinker ctl split 2 --tabs 4,7` |
| Add a third pane | | Tab right-click > Add to Split View | `tinker ctl split 3 --tabs 4,7,9` |
| Take one out | | Tab right-click > Remove from Split View | |
| Stack them | | | `tinker ctl split 2 --rows` |

The split button by the address bar toggles a two-pane split. **Hold it, or
right-click it,** for its menu: two or three panes, stacked, single view,
ticked as set (macOS). The ⇄ mirror button has its own (below).

A split takes the tab you're on and the next one or two in the strip, or the
ones before it when it's at the end. If the window has too few tabs, Tinker
opens control-center tabs to fill the split.

The shortcuts are Tinker's own actions (`split-view-2`, `split-view-3`,
`single-view`), bound on a Mac only: on Windows and Linux, Ctrl+Alt is AltGr on
many keyboards, which types characters in pages. Bind them there in
`~/.tinker/keybindings.json`.

### Working in a split

- **Click into a pane** and its tab is the active one: the address bar, Back,
  Reload and the keys act on it.
- **The strip shows the split**: its tabs wear their pane numbers (dimmed while
  a tab outside the split is showing), and a line under the toolbar sits over
  the active pane (side by side only).
- **Each pane is its own page at its own size**, so a responsive site lays out
  for half or a third of the window. Panes are equal, with a 2-point gap in the
  toolbar's colour.
- **Switch to a tab outside the split** and it shows alone; switch back to one
  of the split's tabs and the split comes back.
- **Close a pane's tab** and the split closes up around it; with one tab left
  it ends. A tab moved to another window leaves its split.

Not yet: splits aren't saved with the session, and the gap between panes
can't be dragged.

## Mirror mode

### Turn it on

**⇧⌘M**, View > Mirror Input Across Panes, the ⇄ button by the address bar
(it appears while a split is on screen), or `tinker ctl mirror on`. Without a
split, turning it on splits two ways first, the new pane on the control
center. ⇧⌘M, the menu item or the button again turns it off, as does `tinker
ctl mirror off`; ending the split ends it too.

Tinker's own pages (the control center, the cookies page) stay out of it:
their buttons open tabs in signed-in jars and import cookies, so no pane's
events go into one, and nothing typed in one goes out. A pane on one neither
leads nor follows until it goes on to a web page; it still goes along when the
leader navigates.

### Who leads

The pane you're in leads and the rest follow. Press in any other pane and it
leads from that press on, and the press itself goes to the others like any:
click whichever pane is handy.

Keyboard focus stays in the leading pane. A mirrored press lands in the
followers as a real event too, and can focus a follower's page (one on a text
field does, and so does a game canvas), so a pane only takes the lead when the
real pointer is over it and no mirrored press landed there in the last 0.6
seconds.

### What follows

| What you do | What the followers get |
|---|---|
| Move the pointer | Real mouse moves (macOS), so hover menus open and CSS `:hover` applies. Off with Mirror hover (below) |
| Press, release, click | Real mouse presses and releases at the matched spot (macOS); the page's events are trusted (`isTrusted`). A press on the page's background lands at the same spot |
| Double-click | A double click: two presses within half a second and 5 pixels count as one, as AppKit counts them |
| Drag | Real mouse drags: sliders move, a canvas pans, text selects |
| Turn the wheel over something that doesn't scroll | A real wheel event at the matched spot (a game's canvas zooms, a map) |
| Scroll a page or box | The same fraction of its length, from whichever pane scrolled (a trackpad scrolls the pane under the pointer, leading or not) |
| Type in a field or pick in a select | The same value, through the field's own setter so React and friends notice, with the input and change events a user's edit fires |
| Press Enter, Escape or Tab | Script keyboard events; Enter also submits the follower's form unless its page stops it |
| Use the address bar, Back, Forward or Reload | The same in each follower. A leader that stays on its site takes each follower to the same path, query and fragment on the follower's own site (`localhost:3000/todos?f=1` beside `example.com/todos?f=1`); one that leaves for another site takes them there |

The real pointer doesn't move; each follower's page receives the event
directly.

### How a follower finds the spot

Each event comes with the element it happened on, and the follower looks for
the same element, strongest evidence first:

1. a test id (`data-testid`, `data-test`, `data-test-id`, `data-cy`, `data-qa`)
2. its id, unless it looks generated (React's `:r1:`, uuids, long numbers)
3. a form field's `name`
4. its `aria-label`
5. its text, for buttons, links, labels, headings and elements with a role
   (the same occurrence of that text: the third "Delete" stays the third)
6. its place in the page, only for an element with none of the above

Inside the element it lands on the same spot: the same offset when the two
are the same size, the same fraction of the way across when they aren't. A
target that's off screen in the follower is scrolled into view first.

**When a follower has no such element, it isn't clicked blind.** The toolbar
says so for a few seconds ("Pane 2: no button “Save” here, so the click
wasn't sent") and `tinker ctl mirror` keeps the last 20 notices. A hover over
something with no twin goes to the same spot on screen instead.

**When something covers the element** (a cookie banner only that follower
shows), the click goes to whatever is on top, as a user's would, and the
notice says what covered what.

### Not mirrored

- Right clicks: the context menu would open in every pane.
- Clicks that open a native picker: select menus, and file, date and colour
  inputs. Their popups run AppKit's modal loop, which would stall Tinker until
  dismissed. The select or field is focused instead, and its value follows
  when you pick one.
- The middle button, and trackpad pinch.
- Typing as keystrokes: values follow, keys don't (apart from Enter, Escape
  and Tab, sent from script).
- A bare scripted `dblclick` or `mouseover` (what `tinker ctl`'s double-click
  and hover interactions fire). A scripted `click` is mirrored.

## Mirror settings

All remembered in `~/.tinker/settings.json`, and set from the menu you get
by holding or right-clicking the ⇄ button (mirror on, hover, delay, spread,
each ticked as set, and the spread's seed while mirroring with one), the
control center's Settings card, `tinker ctl mirror`, or `POST /api/mirror`.

| Setting | Choices | `tinker ctl mirror` | API field (`settings.json` key) | Default |
|---|---|---|---|---|
| Mirror hover | on / off | `--hover on\|off` | `hover` (`mirror_hover`) | on |
| Mirror delay | 0 to 3000 ms between panes | `--delay MS` | `delay_ms` (`mirror_delay_ms`) | 0 |
| Mirror spread | 0 to 50 px off the spot | `--spread-px PX` | `spread_px` (`mirror_spread_px`) | 0 |
| | 0 to 3000 ms more wait | `--spread-ms MS` | `spread_ms` (`mirror_spread_ms`) | 0 |

The Settings card offers common values (delay 0.25, 0.5, 1 or 2 s apart;
spread within 2, 5 or 10 px and up to 0.1, 0.25 or 0.5 s); the command line
and API take any number up to the cap.

### Mirror hover off: clicks only

Pointer moves with no button held aren't sent. Presses, drags, the wheel,
scroll, values and keys still are. A canvas game needs nothing more, and the
followers do less work each frame.

### Mirror delay: one pane, then the next

Each following pane takes the leader's events that long after the pane before
it: with 400 ms, the second pane 400 ms after the leader and the third 800 ms
after. The follower waits first, then finds the spot on its screen as it is
by then, so a pane that was still loading or animating has caught up. Press
and release keep their order and the time between them. Scroll doesn't wait.

### Mirror spread: testing hit areas and timing

Each follower's press lands at random up to the spread's pixels off the
leader's spot, never outside the element it matched, and waits up to the
spread's milliseconds more (on top of any delay). A press, its drags and its
release share one offset and one wait, so a drag keeps its shape and a
release can't overtake its press.

The spread is seeded, so a run can be repeated. Each time mirror mode turns
on it starts from a new seed, which `tinker ctl mirror` shows:

```
window 0: mirroring, tab 1 leads 2 and 3 (12 landed, 0 missed)
  spread: within 5 px, up to 250 ms more; seed 1798619396137 (--seed repeats it)
```

To reproduce a failure, start again from that seed and give the same input:

```bash
tinker ctl mirror on --seed 1798619396137
```

The same seed and the same events land on the same points with the same
waits. Each spread press is also written to Tinker's log at debug level,
with its offset and wait: start Tinker with `RUST_LOG=warn,tinker=debug`
(`tinker ctl start` and `restart` pass it on) to see them.

## Recipes

**Dev against prod.** Open `http://localhost:3000/` and the live site in two
tabs, `tinker ctl split 2`, then ⇧⌘M. Browse in either pane. Address-bar
navigation keeps each pane on its own site, and a missing or renamed button
on one side shows as a notice instead of a stray click.

**Responsive layouts.** Three panes give each page a third of the window.
Zoom one pane (View > Zoom In, ⌘=) to try another width; mirroring places
clicks by element, so the layouts don't have to match.

**One flow, several accounts.** Open the site in a cookie jar per account
(tab right-click > Open in Jar, or `tinker ctl tab new URL --jar NAME`), split
three ways and mirror. For a canvas app such as a game: turn Mirror hover off,
and a Mirror delay gives slower accounts time to keep up. A canvas is one
element, so every tap lands at the same spot on each canvas whatever is drawn
there: get all three to the same screen first (close any popup only one of
them shows), and watch them, because Tinker can't tell when they differ.

**Hit areas.** Set a spread (say 5 px and 250 ms), click through the flow,
and look for notices or a pane that went somewhere else. When one fails,
note the seed from `tinker ctl mirror` and replay with `--seed`.

**From a script or agent.**

```bash
tinker ctl tab new http://localhost:3000/ --json
tinker ctl tab new https://example.com/ --json
tinker ctl split 2 --tabs 3,4
tinker ctl mirror on --hover off --delay 300
tinker ctl click "Sign in"          # acts on the leader; the follower follows
tinker ctl mirror                   # what landed, what missed
tinker ctl mirror off && tinker ctl split off
```

`tinker ctl click` and `type` act on the active tab, the leader, and the
followers follow: a script's click (not a real one, which ends a press already
mirrored however long it lasted) is mirrored as a press and release in the
element's middle, and typed values follow like any. The followers still get real OS events. `tinker ctl`'s double-click and
hover interactions aren't mirrored: they fire only a `dblclick` or
`mouseover`, which mirror mode doesn't follow; use two clicks, or real
pointer input.

## Command line and API

### `tinker ctl split [2|3|off]`

| Option | |
|---|---|
| `--rows` | Stack the panes instead of side by side |
| `--tabs 4,7[,9]` | These tabs (ids from `tinker ctl tab list`) instead of the active one and its neighbours |
| `--window N` | In window N (from `tinker ctl window list`) instead of the focused one |

Prints `window 0: tabs 4 | 7 side by side`, or `one tab at a time`.

### `tinker ctl mirror [on|off|status]`

No argument reports. Options: `--hover on|off`, `--delay MS`, `--spread-px
PX`, `--spread-ms MS`, `--seed N`, `--window N`.

### `POST /api/split`

Body: `{"count": 2|3, "rows": bool}`, `{"tabs": [ids], "rows": bool}` or
`{"off": true}`, each with an optional `"window"`. Answers the window and its
split:

```json
{"window": 0, "split": {"tabs": [4, 7], "axis": "columns", "showing": true, "active": 4, "mirror": false, "hover": true}}
```

`split` is `null` without one. `GET /api/windows` (and `tinker ctl window
list --json`) carries the same `split` for each window.

### `GET /api/mirror`, `POST /api/mirror`

`GET` reports; `POST` takes any of `on`, `hover`, `delay_ms`, `spread_px`,
`spread_ms`, `seed` and `window`, then reports:

```json
{
  "window": 0, "on": true, "split": [4, 7, 9], "leader": 4, "followers": [7, 9],
  "landed": 12, "missed": 1, "notices": ["Pane 2: no button “Save” here, so the click wasn’t sent"],
  "native": true, "hover": false, "delay_ms": 300, "spread_px": 0, "spread_ms": 0, "seed": 1798619396137
}
```

`native` is true where pointer and wheel events reach followers as OS events
(macOS). `landed` counts follower answers, including events with nothing to
do (a hover over nothing, a release with no press).

## Limits

- **Canvas apps match by position only**: the canvas is one element, so a
  follower showing something else at that spot gets the click there, without
  a notice.
- **Pages without Tinker's page bridge can't take part.** Some `data:` pages
  don't answer Tinker's scripts (`tinker ctl js` times out on them too), so
  they neither lead nor follow.
- **Mirrored wheel events report the wrong `screenX`/`screenY`**; `clientX`/
  `clientY`, and what's under the pointer, are right.
- **A follower more than 12 seconds behind** (delay plus spread, with a slow
  page) has its event forgotten.
- **The toolbar notice is cut short in a narrow window**; hover over it for the
  whole line.

## What was checked

On a dev build (port 3017, ephemeral, its own home folder), with the leader
driven by script-dispatched events and followers served from another origin
(`localhost` against `127.0.0.1`):

- Split: three columns gave 265-pixel panes in an 800-point window, two rows
  800 × 261; `split off` restored 800 × 524; closing one of two tabs ended the
  split.
- Mirror: the follower received trusted pointerdown, mousedown, pointerup,
  mouseup and click on the matched button and ran its handler; a double click
  as dblclick; trusted moves with `:hover` moving to the hovered field; a drag
  taking a range input from 0 to 100; typed and selected values; scroll both
  ways with no echo; address-bar navigation mapped to the follower's origin;
  Back and Reload followed; a missing button reported and not clicked; a
  click into a text field leaving the leader leading; `tinker ctl click`
  and `tinker ctl type` in the leader reaching the follower (the click
  trusted there), and a full press, release, click sequence counting once.
- Canvas: wheel turns of +120 at (150, 200) and −60 at (300, 80) reached the
  follower canvas as trusted wheel events with those deltas at those points;
  with Mirror hover off, no moves were sent.
- Delay: at 400 ms, the second pane pressed 402 ms after the leader and the
  third 803 ms after, each holding the press as long as the leader did.
- With real OS input (December 31, Hammerspoon posting mouse and key events
  to a dev window): holding or right-clicking the split button opened its
  menu with the right ticks, and a pick applied; a hold didn't also toggle
  the split; clicking into a pane made it active; with mirroring on (⇧⌘M), a
  press in a follower made it lead and reached the other pane; a wheel over
  a follower scrolled the leader; Enter in the leader's form field submitted
  both; the tab menu's Remove from Split View and Split with Active Tab
  worked; ⌥⌘2, ⌥⌘3 and ⌥⌘1 changed the split. On a canvas with Mirror hover
  off: no hover moves reached the follower; a one-second drag gave one
  trusted press and release there, with no tap after it; five wheel turns
  arrived trusted. Three faults turned up and were fixed: a press after
  picking from a native select wasn't mirrored (the popup ate its release);
  leaving a text field fired change only in the leader; and mirrored moves
  gave no hover in a follower while the real pointer was over the leader.
- Spread: at 5 px and 200 ms, presses landed within 5 px; the same seed gave
  identical landings after a reload.
- Three panes: mirrored presses coming back from the followers didn't move
  the lead; a 1.5-second press's own click added no tap; a press on the page's
  background landed instead of being reported missing.

Dan's own test on the dev build, with the real mouse and the window in front,
showed his moves and clicks arriving mirrored as trusted events.

## How it works

For contributors. The pieces:

| File | Does |
|---|---|
| `src/browser/tabs.rs` | Which tabs are in each window's split (`Split`, `set_split`, `showing_split`); a closed or moved tab leaves it |
| `src/browser/tab_ui.rs` | Pane rectangles (`split_bounds`, `pane_layout`); the split and mirror chrome calls |
| `src/browser/mod.rs` | Showing and sizing split tabs (`update_tab_visibility`, `layout_tab_views`); mirror roles, fan-out and landing (`sync_mirror`, `mirror_event`, `mirror_result`, `land_pointer`); focus (`focus_pane`); navigation (`navigate_mirrored`, `step_mirrored`) |
| `src/templates/mirror.js` | The page side, injected into every tab: a leader's capture, element descriptions, a follower's matching and landing |
| `src/browser/mirror.rs` | Mirror state: windows on, replies owed, notices, the seeded spread; `follow_url` and `stagger` |
| `src/browser/native_mouse.rs` | macOS: the NSEvent for a press, drag, release or move, and the CGEvent-made NSEvent for the wheel, handed to the follower's WKWebView |
| `src/templates/tab_bar.*`, `newtab.html` | The toolbar's split and mirror buttons, notice and pane marker; the Settings card rows |

An event's path:

1. The engine gives each page in a mirroring split its role (`setRole`):
   leader, follower, or off, with its tab's token, which every `mirror` and
   `mirrorResult` message carries back (a frame in the page can post too, but
   hasn't got it). A pane on one of Tinker's own pages, by the URLs WebKit
   reports for it, is off, and mirror.js does nothing there at all. Only a
   leader reports, so what a follower does on a mirrored event never comes
   back. A reloaded page asks for its role again (`mirrorReady`), and a pane
   that commits a page has its role settled again.
2. The leader's page reports an event over IPC (`mirror`), with the element
   described.
3. The engine asks each follower page to resolve it
   (`__tinkerMirror.resolve(id, event, native, wait, dx, dy)`), with that
   follower's stagger and spread, skipping any on one of Tinker's pages
   (`mirror_targets`). It's a direct call, not `eval`, so pages that require
   Trusted Types still take it.
4. The follower waits its turn, finds the element and answers over IPC
   (`mirrorResult`): a point, a miss, or "done" for what it did itself
   (scroll, values, keys, and pointer events off macOS).
5. For a point, the engine sends the OS event to the follower's WKWebView,
   unless it has come onto one of Tinker's pages meanwhile. It isn't posted
   to the system: the pointer stays put and no other app sees it. Not making
   the view first responder is NSWindow's part of a real click, so focus
   stays with the leader.

Two macOS details: NSEvent has no way to make a wheel event, so it's made as
a CGEvent; and an NSEvent made from a CGEvent belongs to no window, so WebKit
reads its screen point as a point in the view's window. `native_mouse::wheel`
places it on screen where that comes out right, which is why the page's
`screenX`/`screenY` for it are off.
