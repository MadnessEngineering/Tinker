// Mirror mode (split view): the pane you're in leads and the other panes
// follow. The engine tells each page its role. A leader reports what the user
// does (pointer, scroll, form values, a few keys) with the element it happened
// on, described so another page can find its twin. A follower finds that twin
// and answers where the point lands, so the engine can send a real OS mouse
// event there (macOS), or acts itself (elsewhere, and for scroll and values).
// Runs in pages under test: never throws into them, never changes their DOM.
(function () {
    if (window.top !== window) {
        return;
    }
    // Not in Tinker's own pages (tinker://, WebView2's http://tinker.*): their buttons open tabs
    // in signed-in jars and import cookies, so no page's events go in, and what's typed there
    // (a cookie snapshot) doesn't go out. `location` is this document's own; no page can fake it.
    if (location.protocol === 'tinker:' || (location.protocol === 'http:' && /^tinker\.(newtab|runs)$/.test(location.host))) {
        return;
    }

    // A lone surrogate (half an emoji) becomes U+FFFD: the engine's JSON
    // parser refuses the whole message over one.
    var LONE = /[\uD800-\uDBFF](?![\uDC00-\uDFFF])|([^\uD800-\uDBFF]|^)[\uDC00-\uDFFF]/g;
    // Handed over with the role (setRole) and sent back with every message: the engine takes
    // mirror events and replies only with it, and a frame in the page, which can post too, hasn't
    // got it.
    var token = null;
    function send(msg) {
        msg.token = token;
        try {
            window.ipc.postMessage(JSON.stringify(msg, function (key, value) {
                return typeof value === 'string'
                    ? value.replace(LONE, function (match, before) { return before === undefined ? '\uFFFD' : before + '\uFFFD'; })
                    : value;
            }));
        } catch (e) {
            // No IPC in this document (some data: pages); nothing to mirror.
        }
    }

    var role = 'off';
    // Leader: send pointer moves with no button held (hover). Off for canvas
    // games, which need presses, drags and the wheel only.
    var hover = true;

    // ---- Describing an element so another page can find its twin.

    var TEST_ATTRS = ['data-testid', 'data-test', 'data-test-id', 'data-cy', 'data-qa'];
    var TEXT_TAGS = /^(a|button|label|summary|option|h[1-6]|th|legend|dt)$/;
    var TEXT_ROLES = /^(button|link|tab|menuitem|option|checkbox|radio|switch|treeitem)$/;

    function words(el) {
        var text = (el.innerText || el.textContent || '').replace(/\s+/g, ' ').trim();
        return text.length <= 80 ? text : '';
    }

    function textKeyed(el) {
        return TEXT_TAGS.test(el.localName) || TEXT_ROLES.test(el.getAttribute('role') || '');
    }

    // Generated ids (React's :r1:, uuids, long numbers) differ between two
    // loads of one page; they'd match nothing.
    function stableId(id) {
        return !!id && !/\d{4,}|^[a-f0-9-]{16,}$|^:|:$/i.test(id);
    }

    function cssPath(el) {
        var parts = [];
        while (el && el.nodeType === 1 && el !== document.documentElement) {
            var tag = el.localName;
            var n = 1;
            for (var sib = el.previousElementSibling; sib; sib = sib.previousElementSibling) {
                if (sib.localName === tag) n++;
            }
            parts.unshift(tag + ':nth-of-type(' + n + ')');
            el = el.parentElement;
        }
        return parts.join('>');
    }

    function sameText(tag, roleName, text) {
        var pool = roleName ? document.querySelectorAll('[role="' + roleName + '"]') : document.getElementsByTagName(tag);
        var out = [];
        for (var i = 0; i < pool.length; i++) {
            if (words(pool[i]) === text) out.push(pool[i]);
        }
        return out;
    }

    function describe(el) {
        var d = { tag: el.localName, path: cssPath(el) };
        if (stableId(el.id)) d.id = el.id;
        for (var i = 0; i < TEST_ATTRS.length; i++) {
            var value = el.getAttribute(TEST_ATTRS[i]);
            if (value) {
                d.test = [TEST_ATTRS[i], value];
                break;
            }
        }
        var name = el.getAttribute('name');
        if (name) d.name = name;
        var aria = el.getAttribute('aria-label');
        if (aria) d.aria = aria;
        if (textKeyed(el)) {
            var text = words(el);
            if (text) {
                var roleName = TEXT_TAGS.test(el.localName) ? null : el.getAttribute('role');
                d.text = text;
                d.role = roleName;
                d.nth = sameText(el.localName, roleName, text).indexOf(el);
            }
        }
        return d;
    }

    // Moves describe the element under the pointer up to 60 times a second:
    // reuse a description while the pointer stays on one element.
    var lastMoveEl = null;
    var lastMoveDesc = null;
    function describeForMove(el) {
        if (el !== lastMoveEl) {
            lastMoveEl = el;
            lastMoveDesc = describe(el);
        }
        return lastMoveDesc;
    }

    // A short label for notices: button “Save”, input[name=email], div#app.
    function label(d) {
        if (!d) return 'the page';
        if (d.text) return d.tag + ' \u201c' + d.text.slice(0, 40) + '\u201d';
        if (d.aria) return d.tag + ' \u201c' + d.aria.slice(0, 40) + '\u201d';
        if (d.test) return d.tag + '[' + d.test[0] + '=' + d.test[1] + ']';
        if (d.name) return d.tag + '[name=' + d.name + ']';
        if (d.id) return d.tag + '#' + d.id;
        return d.tag;
    }

    function one(selector) {
        try {
            var found = document.querySelectorAll(selector);
            return found.length === 1 ? found[0] : null;
        } catch (e) {
            return null;
        }
    }

    // The twin of a described element here, strongest evidence first: a test
    // id, a stable id, a form name, an aria label, its text (the same
    // occurrence of it), and last its place in the DOM. `how` says which, so a
    // match by place alone can be told from a real one.
    function find(d) {
        if (!d) return null;
        // The page itself (a press on its background) has nothing to match by.
        if (d.tag === 'html') return { el: document.documentElement, how: 'page' };
        if (d.tag === 'body' && document.body) return { el: document.body, how: 'page' };
        var el;
        var q = function (v) { return '"' + CSS.escape(v) + '"'; };
        if (d.test && (el = one('[' + d.test[0] + '=' + q(d.test[1]) + ']'))) return { el: el, how: 'test id' };
        if (d.id) {
            el = document.getElementById(d.id);
            if (el && el.localName === d.tag) return { el: el, how: 'id' };
        }
        if (d.name && (el = one(d.tag + '[name=' + q(d.name) + ']'))) return { el: el, how: 'name' };
        if (d.aria && (el = one(d.tag + '[aria-label=' + q(d.aria) + ']'))) return { el: el, how: 'label' };
        if (d.text) {
            var same = sameText(d.tag, d.role, d.text);
            if (same.length) return { el: same[Math.min(Math.max(d.nth, 0), same.length - 1)], how: 'text' };
        }
        // A described element that had words, a name or an id and lost them
        // all here is a difference worth hearing about, not a guess.
        if (d.text || d.name || d.aria || d.test || d.id) return null;
        try {
            el = document.querySelector(d.path);
        } catch (e) {
            el = null;
        }
        return el && el.localName === d.tag ? { el: el, how: 'place' } : null;
    }

    // ---- Leader: report what the user does.

    // Native clicks on these open AppKit popups that run a modal loop (a
    // select's menu, the file panel, date and colour pickers): mirrored by
    // value instead. Right clicks aren't mirrored at all (the context menu).
    function nativeOk(el) {
        if (el.localName === 'select') return false;
        if (el.localName === 'input') {
            return !/^(file|color|date|datetime-local|month|week|time)$/.test(el.type);
        }
        return true;
    }

    function mods(e) {
        return { shift: e.shiftKey, ctrl: e.ctrlKey, alt: e.altKey, meta: e.metaKey };
    }

    var gesture = null;
    var lastDown = { at: 0, x: 0, y: 0, clicks: 0 };
    var lastUp = 0;
    var lastEnter = 0;

    function pointer(phase, e, anchor) {
        var r = anchor.getBoundingClientRect();
        send({
            type: 'mirror',
            evt: {
                kind: 'pointer',
                phase: phase,
                anchor: phase === 'move' ? describeForMove(anchor) : describe(anchor),
                ox: e.clientX - r.left,
                oy: e.clientY - r.top,
                fx: r.width ? (e.clientX - r.left) / r.width : 0.5,
                fy: r.height ? (e.clientY - r.top) / r.height : 0.5,
                aw: r.width,
                ah: r.height,
                vx: e.clientX,
                vy: e.clientY,
                clicks: gesture ? gesture.clicks : 1,
                mods: mods(e),
                native: nativeOk(anchor)
            }
        });
    }

    function elementOf(target) {
        return target && target.nodeType === 1 ? target : (target && target.parentElement) || document.documentElement;
    }

    // A follower reports its presses too: one the user made there makes it
    // lead (the engine checks the real pointer is over it), and goes to the
    // others like any press. Script-dispatched presses (isTrusted false)
    // can't be the user's.
    var lastPress = 0;
    function press(e) {
        if (role === 'off' || (role === 'follower' && !e.isTrusted) || e.isPrimary === false || e.button !== 0) return;
        lastPress = Date.now();
        // A hover move still waiting for its frame goes first, as a move.
        if (pendingMove) flushMove();
        // Pointer events carry no click count: count like AppKit does
        // (within the double-click time and a few points).
        var now = Date.now();
        var near = Math.abs(e.clientX - lastDown.x) < 5 && Math.abs(e.clientY - lastDown.y) < 5;
        var clicks = now - lastDown.at < 500 && near ? lastDown.clicks + 1 : 1;
        lastDown = { at: now, x: e.clientX, y: e.clientY, clicks: clicks };
        var anchor = elementOf(e.target);
        gesture = { anchor: anchor, clicks: clicks };
        pointer('down', e, anchor);
        // A native picker's popup runs a modal loop that eats the release:
        // its press is a whole click now, or the next press would join it.
        if (!nativeOk(anchor)) {
            pointer('up', e, anchor);
            gesture = null;
            lastUp = Date.now();
        }
    }
    window.addEventListener('pointerdown', function (e) {
        try { press(e); } catch (err) { /* never break the page */ }
    }, true);
    // After a native popup ate a release, WebKit still counts the button as
    // down and fires no pointerdown for the next press: only mousedown.
    window.addEventListener('mousedown', function (e) {
        try {
            if (Date.now() - lastPress > 100) press(e);
        } catch (err) { /* never break the page */ }
    }, true);

    var pendingMove = null;
    function flushMove() {
        var e = pendingMove;
        pendingMove = null;
        if (!e || role !== 'leader') return;
        if (gesture) pointer('drag', e, gesture.anchor);
        else pointer('move', e, elementOf(e.target));
    }

    window.addEventListener('pointermove', function (e) {
        try {
            if (role !== 'leader' || !e.isPrimary || (!hover && !gesture)) return;
            var first = !pendingMove;
            pendingMove = e;
            if (first) requestAnimationFrame(flushMove);
        } catch (err) { /* never break the page */ }
    }, true);

    function endGesture(e) {
        try {
            if (!e.isPrimary || !gesture) return;
            if (role !== 'leader') {
                // A follower's press that didn't make it lead.
                gesture = null;
                return;
            }
            if (pendingMove) flushMove();
            pointer('up', e, gesture.anchor);
            gesture = null;
            lastUp = Date.now();
        } catch (err) { /* never break the page */ }
    }
    window.addEventListener('pointerup', endGesture, true);
    window.addEventListener('pointercancel', endGesture, true);

    // A click with no press before it came from a script (tinker ctl click,
    // element.click()) or a key: mirrored as a press and release in the
    // element's middle, so an agent's clicks reach the followers too. Not
    // the click Enter makes on a form's submit button: the follower submits
    // on the mirrored Enter already.
    // A real click is the end of a press already mirrored, however long the
    // press or drag lasted: only a script's (isTrusted false) is new.
    window.addEventListener('click', function (e) {
        try {
            if (role !== 'leader' || e.button !== 0 || e.isTrusted) return;
            var now = Date.now();
            if (now - lastDown.at < 1000 || now - lastUp < 1000 || now - lastEnter < 300) return;
            var anchor = elementOf(e.target);
            var r = anchor.getBoundingClientRect();
            var middle = {
                clientX: r.left + r.width / 2, clientY: r.top + r.height / 2,
                shiftKey: e.shiftKey, ctrlKey: e.ctrlKey, altKey: e.altKey, metaKey: e.metaKey
            };
            gesture = { anchor: anchor, clicks: 1 };
            pointer('down', middle, anchor);
            pointer('up', middle, anchor);
            gesture = null;
        } catch (err) { /* never break the page */ }
    }, true);

    // Scroll follows from whichever pane scrolls: a wheel or trackpad scrolls
    // the pane under the pointer, not the one that leads. A pane remembers
    // where it was just scrolled to by another, so the scroll event that
    // causes isn't sent back (panes would bounce each other); a mirrored click
    // that scrolls its target into view stays quiet the same way.
    var pendingScroll = null;
    var scrolledTo = new WeakMap();
    var quietUntil = 0;
    function flushScroll() {
        var target = pendingScroll;
        pendingScroll = null;
        if (!target || role === 'off' || Date.now() < quietUntil) return;
        var el = target === document ? document.scrollingElement || document.documentElement : target;
        var placed = scrolledTo.get(el);
        if (placed) {
            scrolledTo.delete(el);
            if (Math.abs(el.scrollLeft - placed.x) < 2 && Math.abs(el.scrollTop - placed.y) < 2) return;
        }
        var maxX = el.scrollWidth - el.clientWidth;
        var maxY = el.scrollHeight - el.clientHeight;
        send({
            type: 'mirror',
            evt: {
                kind: 'scroll',
                target: target === document ? null : describe(el),
                rx: maxX > 0 ? el.scrollLeft / maxX : 0,
                ry: maxY > 0 ? el.scrollTop / maxY : 0
            }
        });
    }

    window.addEventListener('scroll', function (e) {
        try {
            scrolledSinceWheel = true;
            if (role === 'off') return;
            var first = !pendingScroll;
            pendingScroll = e.target;
            if (first) requestAnimationFrame(flushScroll);
        } catch (err) { /* never break the page */ }
    }, true);

    // The wheel over something that doesn't scroll (a game's canvas zooms
    // with it, a map) is mirrored as a wheel, a frame's turns at a time. Over
    // a page or box that scrolls, scroll mirroring already moves the others:
    // sending the wheel too would scroll them twice.
    var pendingWheel = null;
    var scrolledSinceWheel = false;

    function rootScrolls(axis) {
        var hidden = function (el) {
            var value = getComputedStyle(el)[axis === 'y' ? 'overflowY' : 'overflowX'];
            return value === 'hidden' || value === 'clip';
        };
        return !hidden(document.documentElement) && !(document.body && hidden(document.body));
    }

    function hasRoom(el, dx, dy) {
        var down = dy > 0 ? el.scrollTop + el.clientHeight < el.scrollHeight - 1 : el.scrollTop > 0;
        var right = dx > 0 ? el.scrollLeft + el.clientWidth < el.scrollWidth - 1 : el.scrollLeft > 0;
        return (dy !== 0 && down) || (dx !== 0 && right);
    }

    function canScroll(el, dx, dy) {
        var root = document.scrollingElement || document.documentElement;
        for (var node = el; node && node.nodeType === 1 && node !== root && node !== document.body; node = node.parentElement) {
            var style = getComputedStyle(node);
            var y = /(auto|scroll|overlay)/.test(style.overflowY) && node.scrollHeight > node.clientHeight + 1;
            var x = /(auto|scroll|overlay)/.test(style.overflowX) && node.scrollWidth > node.clientWidth + 1;
            if ((y || x) && hasRoom(node, x ? dx : 0, y ? dy : 0)) return true;
        }
        return hasRoom(root, rootScrolls('x') ? dx : 0, rootScrolls('y') ? dy : 0);
    }

    function flushWheel() {
        var w = pendingWheel;
        pendingWheel = null;
        if (!w || role !== 'leader' || scrolledSinceWheel) return;
        var r = w.el.getBoundingClientRect();
        var e = w.e;
        send({
            type: 'mirror',
            evt: {
                kind: 'wheel',
                anchor: describeForMove(w.el),
                ox: e.clientX - r.left,
                oy: e.clientY - r.top,
                fx: r.width ? (e.clientX - r.left) / r.width : 0.5,
                fy: r.height ? (e.clientY - r.top) / r.height : 0.5,
                aw: r.width,
                ah: r.height,
                vx: e.clientX,
                vy: e.clientY,
                dx: w.dx,
                dy: w.dy,
                lines: w.lines,
                mods: mods(e)
            }
        });
    }

    window.addEventListener('wheel', function (e) {
        try {
            if (role !== 'leader') return;
            var el = elementOf(e.target);
            if (canScroll(el, e.deltaX, e.deltaY)) return;
            // Pages (deltaMode 2) as pixels; lines stay lines.
            var scale = e.deltaMode === 2 ? window.innerHeight : 1;
            if (!pendingWheel) {
                pendingWheel = { el: el, e: e, dx: 0, dy: 0, lines: e.deltaMode === 1 };
                scrolledSinceWheel = false;
                requestAnimationFrame(flushWheel);
            }
            pendingWheel.e = e;
            pendingWheel.dx += e.deltaX * scale;
            pendingWheel.dy += e.deltaY * scale;
        } catch (err) { /* never break the page */ }
    }, { capture: true, passive: true });

    var VALUE_INPUTS = /^(text|search|email|url|tel|password|number|date|datetime-local|month|week|time|color)$/;
    function takesValue(el) {
        if (!el || el.nodeType !== 1) return false;
        if (el.isContentEditable) return true;
        if (el.localName === 'textarea' || el.localName === 'select') return true;
        return el.localName === 'input' && VALUE_INPUTS.test(el.type || 'text');
    }

    function valueOf(el) {
        return el.isContentEditable ? el.innerText : el.value;
    }

    // Fields whose value a compare run must never write down. Mirroring still
    // types it into the other panes; the engine drops it from anything saved.
    // A password field stays secret after a "show password" switch to text.
    var secrets = typeof WeakSet === 'function' ? new WeakSet() : null;
    function secretField(el) {
        if (!el || !el.getAttribute) return false;
        if (secrets && secrets.has(el)) return true;
        var auto = (el.getAttribute('autocomplete') || '').toLowerCase();
        var secret = (el.localName === 'input' && el.type === 'password')
            || /one-time-code|new-password|current-password|(^|\s)cc-/.test(auto);
        if (secret && secrets) secrets.add(el);
        return secret;
    }
    // Seen as a password while focused, it's remembered before any switch.
    window.addEventListener('focusin', function (e) {
        try { secretField(e.target); } catch (err) { /* never break the page */ }
    }, true);

    function reportValue(e) {
        try {
            if (role !== 'leader' || !takesValue(e.target)) return;
            // commit: the field's change (leaving a text field fires it), which
            // followers fire too.
            send({ type: 'mirror', evt: { kind: 'value', target: describe(e.target), value: valueOf(e.target), secret: secretField(e.target), commit: e.type === 'change' } });
        } catch (err) { /* never break the page */ }
    }
    window.addEventListener('input', reportValue, true);
    window.addEventListener('change', reportValue, true);

    window.addEventListener('keydown', function (e) {
        try {
            if (role !== 'leader' || !/^(Enter|Escape|Tab)$/.test(e.key) || e.isComposing) return;
            if (e.key === 'Enter') lastEnter = Date.now();
            var el = document.activeElement;
            send({
                type: 'mirror',
                evt: { kind: 'key', key: e.key, target: el && el !== document.body ? describe(el) : null, mods: mods(e) }
            });
        } catch (err) { /* never break the page */ }
    }, true);

    // ---- Follower: find where it lands, and land it.

    var held = null;
    // How far the press under way was spread off the leader's spot, so its
    // drags and release move with it.
    var heldNudge = { x: 0, y: 0 };

    function inside(el, ev, clamp) {
        var r = el.getBoundingClientRect();
        var sameSize = Math.abs(r.width - ev.aw) <= 1 && Math.abs(r.height - ev.ah) <= 1;
        var x = sameSize ? r.left + ev.ox : r.left + ev.fx * r.width;
        var y = sameSize ? r.top + ev.oy : r.top + ev.fy * r.height;
        if (clamp && r.width > 2 && r.height > 2) {
            x = Math.min(Math.max(x, r.left + 1), r.right - 1);
            y = Math.min(Math.max(y, r.top + 1), r.bottom - 1);
        }
        return { x: x, y: y };
    }

    function onScreen(p) {
        return p.x >= 0 && p.y >= 0 && p.x < window.innerWidth && p.y < window.innerHeight;
    }

    function fire(target, type, p, ev, extra) {
        var init = {
            bubbles: true, cancelable: true, composed: true, view: window,
            clientX: p.x, clientY: p.y, screenX: p.x, screenY: p.y,
            button: 0, buttons: type === 'pointerup' || type === 'mouseup' || type === 'click' ? 0 : (held ? 1 : 0),
            detail: ev.clicks || 1,
            shiftKey: !!(ev.mods && ev.mods.shift), ctrlKey: !!(ev.mods && ev.mods.ctrl),
            altKey: !!(ev.mods && ev.mods.alt), metaKey: !!(ev.mods && ev.mods.meta)
        };
        for (var k in extra) init[k] = extra[k];
        var make = /^pointer/.test(type) && window.PointerEvent ? PointerEvent : MouseEvent;
        if (make === PointerEvent) {
            init.pointerId = 1;
            init.pointerType = 'mouse';
            init.isPrimary = true;
        }
        target.dispatchEvent(new make(type, init));
    }

    // Where there's no OS event to send (Windows, Linux): the same sequence a
    // real click makes, dispatched from script (isTrusted is false).
    function act(phase, p, ev) {
        var target = document.elementFromPoint(p.x, p.y) || document.documentElement;
        if (phase === 'down') {
            held = target;
            fire(target, 'pointerdown', p, ev);
            fire(target, 'mousedown', p, ev);
            if (typeof target.focus === 'function') target.focus({ preventScroll: true });
        } else if (phase === 'up') {
            var pressed = held;
            held = null;
            fire(target, 'pointerup', p, ev);
            fire(target, 'mouseup', p, ev);
            if (pressed && (pressed === target || pressed.contains(target))) {
                if (typeof target.click === 'function' && ev.clicks < 2) target.click();
                else fire(target, 'click', p, ev);
                if (ev.clicks === 2) fire(target, 'dblclick', p, ev);
            }
        } else {
            fire(target, 'pointermove', p, ev);
            fire(target, 'mousemove', p, ev);
        }
    }

    // Spread a press (jx, jy) off its spot, kept inside the element it matched.
    function nudged(el, p, jx, jy) {
        if (!jx && !jy) return p;
        var r = el.getBoundingClientRect();
        return {
            x: Math.min(Math.max(p.x + jx, r.left + 1), Math.max(r.left + 1, r.right - 1)),
            y: Math.min(Math.max(p.y + jy, r.top + 1), Math.max(r.top + 1, r.bottom - 1))
        };
    }

    function pointerAt(ev, native, jx, jy) {
        var p;
        if (ev.phase === 'down' || ev.phase === 'move') {
            var found = find(ev.anchor);
            if (!found) {
                if (ev.phase === 'move') {
                    // Hover over something with no twin: same spot on screen.
                    p = { x: Math.min(ev.vx, window.innerWidth - 1), y: Math.min(ev.vy, window.innerHeight - 1) };
                    if (!native) act('move', p, ev);
                    return native ? { ok: true, x: p.x, y: p.y, vw: window.innerWidth, vh: window.innerHeight, how: 'screen' } : { ok: true, acted: true };
                }
                return { ok: false, reason: 'no ' + label(ev.anchor) + ' here, so the click wasn\u2019t sent' };
            }
            if (ev.phase === 'down') {
                held = found.el;
                if (!ev.native) {
                    // A select or picker: focus it; its value follows by itself.
                    if (typeof found.el.focus === 'function') found.el.focus({ preventScroll: true });
                    return { ok: true, acted: true, how: found.how };
                }
                p = inside(found.el, ev, true);
                if (!onScreen(p)) {
                    quietUntil = Date.now() + 250;
                    found.el.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
                    p = inside(found.el, ev, true);
                }
                var spot = nudged(found.el, p, jx, jy);
                heldNudge = { x: spot.x - p.x, y: spot.y - p.y };
                p = spot;
            } else {
                p = inside(found.el, ev, true);
                if (!onScreen(p)) return { ok: true, skipped: true };
            }
            var covered = null;
            if (ev.phase === 'down') {
                var hit = document.elementFromPoint(p.x, p.y);
                if (hit && hit !== found.el && !found.el.contains(hit) && !hit.contains(found.el)) {
                    covered = label(describe(hit)) + ' covers ' + label(ev.anchor) + ' here; the click went to it';
                }
            }
            if (!native) {
                act(ev.phase, p, ev);
                return { ok: true, acted: true, how: found.how, covered: covered };
            }
            return { ok: true, x: p.x, y: p.y, vw: window.innerWidth, vh: window.innerHeight, how: found.how, covered: covered };
        }
        // drag and up follow the element the press landed on.
        if (!held || !held.isConnected) {
            held = null;
            return { ok: true, skipped: true };
        }
        if (!ev.native) {
            if (ev.phase === 'up') held = null;
            return { ok: true, acted: true };
        }
        var r = held.getBoundingClientRect();
        var sx = ev.aw ? r.width / ev.aw : 1;
        var sy = ev.ah ? r.height / ev.ah : 1;
        p = { x: r.left + ev.ox * sx + heldNudge.x, y: r.top + ev.oy * sy + heldNudge.y };
        if (!native) {
            act(ev.phase === 'drag' ? 'move' : 'up', p, ev);
            if (ev.phase === 'up') held = null;
            return { ok: true, acted: true };
        }
        if (ev.phase === 'up') held = null;
        return { ok: true, x: p.x, y: p.y, vw: window.innerWidth, vh: window.innerHeight };
    }

    function scrollTo(ev) {
        var el;
        if (ev.target) {
            var found = find(ev.target);
            if (!found) return { ok: false, reason: 'no scrolling ' + label(ev.target) + ' here' };
            el = found.el;
        } else {
            el = document.scrollingElement || document.documentElement;
        }
        // Instant, so a smooth-scrolling page doesn't report every step of
        // the animation back as its own scroll.
        el.scrollTo({ left: ev.rx * (el.scrollWidth - el.clientWidth), top: ev.ry * (el.scrollHeight - el.clientHeight), behavior: 'instant' });
        scrolledTo.set(el, { x: el.scrollLeft, y: el.scrollTop });
        return { ok: true };
    }

    function wheelAt(ev, native) {
        var found = find(ev.anchor);
        var p = found ? inside(found.el, ev, true) : { x: Math.min(ev.vx, window.innerWidth - 1), y: Math.min(ev.vy, window.innerHeight - 1) };
        if (!onScreen(p)) return { ok: true, skipped: true };
        if (native) return { ok: true, x: p.x, y: p.y, vw: window.innerWidth, vh: window.innerHeight, how: found ? found.how : 'screen' };
        var target = document.elementFromPoint(p.x, p.y) || document.documentElement;
        target.dispatchEvent(new WheelEvent('wheel', {
            bubbles: true, cancelable: true, composed: true, view: window,
            clientX: p.x, clientY: p.y, deltaX: ev.dx, deltaY: ev.dy, deltaMode: ev.lines ? 1 : 0,
            shiftKey: !!ev.mods.shift, ctrlKey: !!ev.mods.ctrl, altKey: !!ev.mods.alt, metaKey: !!ev.mods.meta
        }));
        return { ok: true, acted: true };
    }

    function changesOnLeave(el) {
        if (el.localName === 'textarea') return true;
        return el.localName === 'input' && !/^(checkbox|radio|file|color|date|datetime-local|month|week|time|range)$/.test(el.type);
    }

    function setValue(el, value) {
        if (el.isContentEditable) {
            el.focus({ preventScroll: true });
            document.execCommand('selectAll', false);
            document.execCommand('insertText', false, value);
            return;
        }
        // Through the prototype's setter, so frameworks that track the value
        // (React) see a change, then the events a user's edit fires.
        var proto = el.localName === 'textarea' ? HTMLTextAreaElement.prototype
            : el.localName === 'select' ? HTMLSelectElement.prototype : HTMLInputElement.prototype;
        var setter = Object.getOwnPropertyDescriptor(proto, 'value').set;
        setter.call(el, value);
        el.dispatchEvent(new Event('input', { bubbles: true }));
        // Typing fires change only on leaving the field; a pick fires it at once.
        if (el.localName === 'select' || /^(date|datetime-local|month|week|time|color)$/.test(el.type)) {
            el.dispatchEvent(new Event('change', { bubbles: true }));
        }
    }

    function valueTo(ev) {
        var found = find(ev.target);
        if (!found) return { ok: false, reason: 'no ' + label(ev.target) + ' here to type into' };
        if (valueOf(found.el) !== ev.value) setValue(found.el, ev.value);
        // The leader left a text field it typed in: its change fires here too
        // (setValue fires change itself only for picks).
        if (ev.commit && changesOnLeave(found.el)) found.el.dispatchEvent(new Event('change', { bubbles: true }));
        return { ok: true, how: found.how };
    }

    function keyTo(ev) {
        var el = document.activeElement || document.body;
        if (ev.target) {
            var found = find(ev.target);
            if (!found) return { ok: false, reason: 'no ' + label(ev.target) + ' here for ' + ev.key };
            el = found.el;
        }
        var init = {
            key: ev.key, code: ev.key, bubbles: true, cancelable: true,
            shiftKey: !!ev.mods.shift, ctrlKey: !!ev.mods.ctrl, altKey: !!ev.mods.alt, metaKey: !!ev.mods.meta
        };
        var proceed = el.dispatchEvent(new KeyboardEvent('keydown', init));
        el.dispatchEvent(new KeyboardEvent('keyup', init));
        // A scripted Enter doesn't submit by itself; a real one does, unless
        // the page stopped it.
        if (proceed && ev.key === 'Enter' && el.form && el.localName === 'input') {
            if (typeof el.form.requestSubmit === 'function') el.form.requestSubmit();
            else el.form.submit();
        }
        return { ok: true };
    }

    // A staggered follower waits its turn first, then places the event
    // against its screen as it is by then. Timers of one length run in order,
    // so a press still comes before its release.
    function resolve(id, ev, native, wait, jx, jy) {
        if (wait > 0) {
            setTimeout(function () { resolveNow(id, ev, native, jx || 0, jy || 0); }, wait);
        } else {
            resolveNow(id, ev, native, jx || 0, jy || 0);
        }
    }

    function resolveNow(id, ev, native, jx, jy) {
        var result;
        try {
            // Every pane takes scroll (any pane can scroll first); the rest
            // only followers.
            if (role === 'off' || (role === 'leader' && ev.kind !== 'scroll')) {
                result = { ok: true, skipped: true };
            } else if (ev.kind === 'pointer') {
                result = pointerAt(ev, native, jx, jy);
            } else if (ev.kind === 'scroll') {
                result = scrollTo(ev);
            } else if (ev.kind === 'wheel') {
                result = wheelAt(ev, native);
            } else if (ev.kind === 'value') {
                result = valueTo(ev);
            } else if (ev.kind === 'key') {
                result = keyTo(ev);
            } else {
                result = { ok: false, reason: 'unknown mirror event ' + ev.kind };
            }
        } catch (e) {
            result = { ok: false, reason: String(e && e.message || e) };
        }
        send({ type: 'mirrorResult', id: id, result: result });
    }

    function setRole(next, options) {
        next = next === 'leader' || next === 'follower' ? next : 'off';
        // A follower made leader by a press keeps that press going: its drag
        // and release are the leader's now.
        var promoted = role === 'follower' && next === 'leader';
        role = next;
        hover = !(options && options.hover === false);
        if (options && typeof options.token === 'string') token = options.token;
        pendingWheel = null;
        if (!promoted) gesture = null;
        held = null;
        pendingMove = null;
        pendingScroll = null;
    }

    try {
        Object.defineProperty(window, '__tinkerMirror', {
            value: Object.freeze({ setRole: setRole, resolve: resolve, role: function () { return role; } }),
            enumerable: false
        });
    } catch (e) {
        return;
    }

    // A page that loads mid-mirror asks for its role again.
    function ready() { send({ type: 'mirrorReady' }); }
    if (document.readyState === 'loading') {
        document.addEventListener('DOMContentLoaded', ready, { once: true });
    } else {
        ready();
    }
})();
