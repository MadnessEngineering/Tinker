// Compare runs (split view, mirror mode): the page side. The engine asks a
// pane to settle (no requests in flight, no DOM changes for a while, not
// navigating away) and then to describe itself: URL, title, its visible
// controls as role and name, the spec's regions and masks, the viewport. The
// answer goes back over IPC as {type:'compareProbe', id, result}.
//
// Runs in pages under test: it never throws into them, never changes their
// DOM, and makes no requests or console calls of its own (they would show up
// as the page's). A hidden window pauses animation frames and throttles nested
// timers to seconds apart, so besides its own timer the engine polls each
// probe (`poll`), and the page's own state (requests, DOM changes) is tracked
// by events rather than by looking again later.
(function () {
    if (window.top !== window) {
        return;
    }

    // The page's own scripts may replace these later; keep the originals.
    var setTimer = window.setTimeout.bind(window);
    var now = Date.now;
    var Observer = window.MutationObserver;
    var stringify = JSON.stringify;
    var nativeFetch = window.fetch;
    var XHR = window.XMLHttpRequest;
    var getStyle = window.getComputedStyle.bind(window);

    function send(msg) {
        try {
            window.ipc.postMessage(stringify(msg));
        } catch (e) {
            // No IPC in this document; nothing to report to.
        }
    }

    // ---- Requests in flight (fetch and XHR, top document) ----
    // Our own count: content_init's __tinkerInFlight can drift (a reused XHR
    // ends twice; an aborted open never ends).

    var pending = new Map();
    var nextRequest = 1;

    function track(url) {
        var id = nextRequest++;
        pending.set(id, { url: String(url || ''), at: now() });
        return id;
    }

    function done(id) {
        pending.delete(id);
    }

    if (typeof nativeFetch === 'function') {
        window.fetch = function (input, init) {
            var url = '';
            try {
                url = typeof input === 'string' ? input : (input && input.url) || String(input);
            } catch (e) { /* unreadable request */ }
            var id = track(url);
            var result;
            try {
                result = nativeFetch.apply(this, arguments);
            } catch (e) {
                done(id);
                throw e;
            }
            if (result && typeof result.then === 'function') {
                result.then(function () { done(id); }, function () { done(id); });
            } else {
                done(id);
            }
            return result;
        };
    }

    if (XHR && XHR.prototype) {
        var open = XHR.prototype.open;
        var sendRequest = XHR.prototype.send;
        XHR.prototype.open = function (method, url) {
            try {
                // Opening again abandons the request this object had going.
                if (this.__tinkerCompareId) done(this.__tinkerCompareId);
                this.__tinkerCompareUrl = String(url || '');
                this.__tinkerCompareId = 0;
            } catch (e) { /* never break the page */ }
            return open.apply(this, arguments);
        };
        XHR.prototype.send = function () {
            try {
                var xhr = this;
                var id = track(xhr.__tinkerCompareUrl);
                xhr.__tinkerCompareId = id;
                xhr.addEventListener('loadend', function () {
                    done(id);
                    if (xhr.__tinkerCompareId === id) xhr.__tinkerCompareId = 0;
                }, { once: true });
            } catch (e) { /* never break the page */ }
            return sendRequest.apply(this, arguments);
        };
    }

    // ---- Leaving, DOM changes, dialogs ----

    var leaving = 0;
    window.addEventListener('beforeunload', function () { leaving = now(); }, true);
    window.addEventListener('pagehide', function () { leaving = now(); }, true);
    // Back after a cancelled navigation (or from the back-forward cache).
    window.addEventListener('pageshow', function () { leaving = 0; }, true);

    var lastChange = now();
    var watching = false;
    var maskSelectors = [];
    function inMask(node) {
        if (!maskSelectors.length) return false;
        var el = node && node.nodeType === 1 ? node : node && node.parentElement;
        for (var i = 0; el && i < maskSelectors.length; i++) {
            try {
                if (el.closest(maskSelectors[i])) return true;
            } catch (e) { /* bad selector: ignore it */ }
        }
        return false;
    }
    // Started by the first settle, so pages outside compare runs pay nothing.
    function watchChanges() {
        if (watching || !Observer) return;
        watching = true;
        lastChange = now();
        try {
            new Observer(function (records) {
                for (var i = 0; i < records.length; i++) {
                    // Changes inside masked regions (clocks, live readings)
                    // aren't the page settling.
                    if (!inMask(records[i].target)) {
                        lastChange = now();
                        return;
                    }
                }
            }).observe(document, { subtree: true, childList: true, attributes: true, characterData: true });
        } catch (e) { /* no observer: rely on requests and load state */ }
    }

    var dialogs = [];
    ['alert', 'confirm', 'prompt'].forEach(function (kind) {
        var original = window[kind];
        if (typeof original !== 'function') return;
        window[kind] = function (message) {
            try {
                if (dialogs.length < 20) dialogs.push({ kind: kind, text: String(message === undefined ? '' : message).slice(0, 200) });
            } catch (e) { /* never break the page */ }
            return original.apply(this, arguments);
        };
    });

    // ---- Describing the page ----

    function collapse(text) {
        return String(text || '').replace(/\s+/g, ' ').trim();
    }

    var INPUT_ROLES = {
        button: 'button', submit: 'button', reset: 'button', image: 'button',
        checkbox: 'checkbox', radio: 'radio', range: 'slider', number: 'spinbutton',
        search: 'searchbox', email: 'textbox', text: 'textbox', tel: 'textbox', url: 'textbox',
        password: 'textbox', date: 'textbox', 'datetime-local': 'textbox', month: 'textbox',
        week: 'textbox', time: 'textbox', color: 'button', file: 'button'
    };

    function roleOf(el) {
        var explicit = (el.getAttribute('role') || '').trim().split(/\s+/)[0];
        if (explicit && explicit !== 'presentation' && explicit !== 'none') return explicit.toLowerCase();
        if (explicit) return '';
        var tag = el.localName;
        switch (tag) {
            case 'a': return el.hasAttribute('href') ? 'link' : '';
            case 'button': return 'button';
            case 'summary': return 'button';
            case 'input': {
                var type = (el.getAttribute('type') || 'text').toLowerCase();
                if (type === 'hidden') return '';
                return INPUT_ROLES[type] || 'textbox';
            }
            case 'textarea': return 'textbox';
            case 'select': return el.multiple || el.size > 1 ? 'listbox' : 'combobox';
            case 'h1': case 'h2': case 'h3': case 'h4': case 'h5': case 'h6': return 'heading' + tag.charAt(1);
            case 'nav': return 'navigation';
            case 'main': return 'main';
            case 'aside': return 'complementary';
            case 'dialog': return 'dialog';
            case 'table': return 'table';
            case 'th': return el.getAttribute('scope') === 'row' ? 'rowheader' : 'columnheader';
            case 'img': return el.getAttribute('alt') ? 'img' : '';
            case 'form': return el.getAttribute('aria-label') || el.getAttribute('name') ? 'form' : '';
            case 'header': return el.closest('article, section, main, aside, nav') ? '' : 'banner';
            case 'footer': return el.closest('article, section, main, aside, nav') ? '' : 'contentinfo';
            default: return el.isContentEditable && el === el.closest('[contenteditable]') ? 'textbox' : '';
        }
    }

    function textOfIds(ids) {
        return ids.split(/\s+/).map(function (id) {
            var ref = id && document.getElementById(id);
            return ref ? ref.textContent : '';
        }).join(' ');
    }

    function nameOf(el, role) {
        var name = '';
        var labelledBy = el.getAttribute('aria-labelledby');
        if (labelledBy) name = textOfIds(labelledBy);
        if (!collapse(name)) name = el.getAttribute('aria-label') || '';
        if (!collapse(name) && (el.localName === 'input' || el.localName === 'textarea' || el.localName === 'select')) {
            var type = (el.getAttribute('type') || '').toLowerCase();
            if (type === 'submit' || type === 'button' || type === 'reset') {
                name = el.value || '';
            } else {
                if (el.labels && el.labels.length) name = el.labels[0].textContent;
                if (!collapse(name)) name = el.getAttribute('placeholder') || '';
            }
        }
        if (!collapse(name) && el.localName === 'img') name = el.getAttribute('alt') || '';
        if (!collapse(name) && /^(button|link|heading\d|tab|menuitem\w*|option|columnheader|rowheader|switch|checkbox|radio|treeitem|cell)$/.test(role)) {
            name = el.innerText || el.textContent || '';
        }
        if (!collapse(name)) name = el.getAttribute('title') || '';
        return collapse(name).slice(0, 120);
    }

    function stateOf(el) {
        var state = [];
        var attr = function (name) { return el.getAttribute(name); };
        if (el.disabled || attr('aria-disabled') === 'true') state.push('disabled');
        if (el.indeterminate || attr('aria-checked') === 'mixed') state.push('mixed');
        else if (el.checked === true || attr('aria-checked') === 'true') state.push('checked');
        var expanded = attr('aria-expanded');
        if (expanded === 'true') state.push('expanded');
        else if (expanded === 'false') state.push('collapsed');
        if (el.localName === 'summary' && el.parentElement && el.parentElement.localName === 'details') {
            state.push(el.parentElement.open ? 'expanded' : 'collapsed');
        }
        if (attr('aria-selected') === 'true' || (el.localName === 'option' && el.selected)) state.push('selected');
        if (attr('aria-pressed') === 'true') state.push('pressed');
        if (el.required || attr('aria-required') === 'true') state.push('required');
        if (el.readOnly || attr('aria-readonly') === 'true') state.push('readonly');
        if (attr('aria-invalid') === 'true') state.push('invalid');
        var current = attr('aria-current');
        if (current && current !== 'false') state.push('current');
        return state;
    }

    function rendered(el) {
        var rect = el.getBoundingClientRect();
        if (rect.width <= 0 && rect.height <= 0) return false;
        var style = getStyle(el);
        if (style.visibility === 'hidden' || style.visibility === 'collapse' || style.display === 'none') return false;
        return !el.closest('[aria-hidden="true"], [hidden], [inert]');
    }

    function controls() {
        var out = [];
        if (!document.body) return out;
        var walker = document.createTreeWalker(document.body, NodeFilter.SHOW_ELEMENT);
        var seen = 0;
        for (var el = walker.currentNode; el && seen < 8000 && out.length < 2000; el = walker.nextNode()) {
            seen++;
            if (el.nodeType !== 1) continue;
            var role = roleOf(el);
            if (!role) continue;
            // An option in a closed dropdown isn't on screen.
            if (role === 'option' && el.closest('select') && !(el.closest('select').multiple || el.closest('select').size > 1)) continue;
            if (!rendered(el)) continue;
            out.push({ role: role, name: nameOf(el, role), state: stateOf(el) });
        }
        return out;
    }

    function regions(list) {
        return (list || []).slice(0, 50).map(function (region) {
            var text = null;
            try {
                var el = document.querySelector(region.selector);
                if (el) text = collapse(el.innerText || el.textContent || '').slice(0, 500);
            } catch (e) { /* bad selector: reported as not found */ }
            return { name: String(region.name || ''), text: text };
        });
    }

    function masks(selectors) {
        var out = [];
        (selectors || []).forEach(function (selector) {
            var found;
            try {
                found = document.querySelectorAll(selector);
            } catch (e) {
                return;
            }
            for (var i = 0; i < found.length && out.length < 200; i++) {
                var rect = found[i].getBoundingClientRect();
                if (rect.width > 0 && rect.height > 0 && rect.bottom > 0 && rect.right > 0
                    && rect.top < window.innerHeight && rect.left < window.innerWidth) {
                    out.push({ x: rect.left, y: rect.top, width: rect.width, height: rect.height });
                }
            }
        });
        return out;
    }

    function ignored(url, patterns) {
        for (var i = 0; i < patterns.length; i++) {
            var p = patterns[i];
            if (p.length > 2 && p.charAt(0) === '/' && p.charAt(p.length - 1) === '/') {
                try {
                    if (new RegExp(p.slice(1, -1), 'i').test(url)) return true;
                } catch (e) { /* bad pattern ignores nothing */ }
            } else if (p && url.indexOf(p) >= 0) {
                return true;
            }
        }
        return false;
    }

    // ---- Settle, then describe ----

    // The probe asked for last (a newer one replaces it).
    var probe = null;
    // Requests already running for a while when the step began (long
    // polling, streams) don't hold the page up.
    var LONG_LIVED_MS = 10000;

    function busy(p, at) {
        var reasons = [];
        if (document.readyState !== 'complete') reasons.push('still loading (' + document.readyState + ')');
        if (leaving && at - leaving < 8000) reasons.push('leaving the page');
        var waiting = 0;
        pending.forEach(function (req) {
            if (ignored(req.url, p.ignore)) return;
            if (req.at < p.start && at - req.at > LONG_LIVED_MS) return;
            waiting++;
        });
        if (waiting) reasons.push(waiting + ' request' + (waiting > 1 ? 's' : '') + ' pending');
        if (at - lastChange < p.quiet) reasons.push('page still changing');
        return reasons;
    }

    function answer(p, settled, reasons) {
        var result;
        try {
            result = {
                settled: settled,
                elapsed_ms: now() - p.start,
                reasons: reasons,
                hidden: document.visibilityState === 'hidden',
                url: location.href,
                title: document.title,
                controls: controls(),
                regions: regions(p.regions),
                masks: masks(maskSelectors),
                dialogs: dialogs.splice(0, dialogs.length),
                metrics: {
                    css_width: window.innerWidth, css_height: window.innerHeight,
                    dpr: window.devicePixelRatio || 1,
                    scroll_x: window.scrollX || 0, scroll_y: window.scrollY || 0
                }
            };
        } catch (e) {
            result = { settled: false, elapsed_ms: now() - p.start, reasons: ['describing the page failed: ' + String(e && e.message || e)], url: location.href };
        }
        send({ type: 'compareProbe', id: p.id, result: result });
    }

    // Answer probe `id` if the page has settled or its time is up. True once
    // it's answered (or isn't the probe going).
    function poll(id) {
        var p = probe;
        if (!p || p.id !== id) return true;
        var at = now();
        var reasons = at - p.start < p.grace ? ['waiting'] : busy(p, at);
        if (reasons.length && at - p.start < p.max) return false;
        probe = null;
        answer(p, !reasons.length, reasons);
        return true;
    }

    // opts[key] as a number, or `fallback` when it isn't one (0 is one).
    function number(opts, key, fallback) {
        var n = Number(opts[key]);
        return opts[key] == null || isNaN(n) ? fallback : n;
    }

    function settle(id, opts) {
        opts = opts || {};
        var quiet = Math.max(100, number(opts, 'quiet_ms', 500));
        probe = {
            id: id,
            start: now(),
            quiet: quiet,
            max: Math.max(quiet + 200, number(opts, 'max_ms', 10000)),
            grace: Math.max(0, number(opts, 'grace_ms', 150)),
            ignore: (opts.ignore || []).map(String),
            regions: opts.regions
        };
        maskSelectors = (opts.masks || []).map(String);
        watchChanges();
        function tick() {
            if (!poll(id)) setTimer(tick, 100);
        }
        setTimer(tick, Math.min(probe.grace, 100));
    }

    try {
        Object.defineProperty(window, '__tinkerCompare', {
            value: Object.freeze({ settle: settle, poll: poll }),
            enumerable: false
        });
    } catch (e) {
        // A page that already defined it: compare runs can't use this page.
    }
})();
