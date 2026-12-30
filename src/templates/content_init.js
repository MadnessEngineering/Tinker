// Injected into every page loaded in a tab's webview. Reports page lifecycle
// (title + load) back to the browser engine so the chrome (tab labels, address
// bar) can stay in sync. Kept deliberately minimal — this runs in the context
// of arbitrary pages under test, so it must not throw or pollute the page.
(function () {
    // Only the top document speaks for the tab; an iframe reporting its load
    // (often about:blank) would blank the tab title. wry injects into the main
    // frame only on macOS and Linux, but WebView2 always injects into subframes
    // too, so the guard stays.
    if (window.top !== window) {
        return;
    }

    function send(msg) {
        try {
            window.ipc.postMessage(JSON.stringify(msg));
        } catch (e) {
            // window.ipc may be unavailable in some contexts; ignore.
        }
    }

    // Keyboard focus came to this page. A real click does that (the page's
    // view becomes first responder); in a split it makes this tab the active
    // one. Mirrored clicks don't move focus, so they never report here.
    window.addEventListener('focus', function () { send({ type: 'paneFocus' }); });

    function report() {
        send({ type: 'pageLoaded', url: location.href });
        send({ type: 'titleChanged', title: document.title });
    }

    if (document.readyState === 'complete') {
        report();
    }
    window.addEventListener('load', report);

    // Single-page apps change the URL without a load (history.pushState, and
    // back/forward between their own routes); report those so the address bar
    // and the saved session follow. The wrappers call straight through.
    var lastUrl = location.href;
    function reportUrl() {
        if (location.href !== lastUrl) {
            lastUrl = location.href;
            send({ type: 'urlChanged', url: location.href });
        }
    }
    ['pushState', 'replaceState'].forEach(function (name) {
        var original = history[name];
        if (typeof original !== 'function') return;
        history[name] = function () {
            var result = original.apply(this, arguments);
            try { reportUrl(); } catch (e) { /* never break the page's navigation */ }
            return result;
        };
    });
    window.addEventListener('popstate', reportUrl);
    window.addEventListener('hashchange', reportUrl);

    // Console output and uncaught errors, from the page's first line, for the
    // console monitor (get_console_logs, deploy checks). The wrappers call
    // straight through, and a chatty page is capped at 50 messages a second.
    var budget = { count: 0, since: Date.now() };
    function describe(value) {
        if (typeof value === 'string') return value;
        if (value instanceof Error) return value.name + ': ' + value.message;
        try { return JSON.stringify(value); } catch (e) { return String(value); }
    }
    function withinBudget() {
        var now = Date.now();
        if (now - budget.since > 1000) {
            budget.count = 0;
            budget.since = now;
        }
        return ++budget.count <= 50;
    }
    ['log', 'info', 'warn', 'error', 'debug'].forEach(function (level) {
        var original = console[level];
        if (typeof original !== 'function') return;
        console[level] = function () {
            try {
                if (withinBudget()) {
                    var text = Array.prototype.map.call(arguments, describe).join(' ');
                    send({ type: 'console', level: level, message: text.slice(0, 2000), url: location.href });
                }
            } catch (e) { /* never break the page's logging */ }
            return original.apply(this, arguments);
        };
    });
    window.addEventListener('error', function (event) {
        try {
            if (!withinBudget()) return;
            var error = event.error;
            send({
                type: 'jsError',
                message: String(event.message || describe(error)),
                filename: String(event.filename || location.href),
                line: event.lineno || 0,
                column: event.colno || 0,
                stack: error && error.stack ? String(error.stack) : '',
                errorType: error && error.name ? String(error.name) : 'Error'
            });
        } catch (e) { /* ignore */ }
    });
    window.addEventListener('unhandledrejection', function (event) {
        try {
            if (!withinBudget()) return;
            var reason = event.reason;
            send({
                type: 'jsError',
                message: describe(reason),
                filename: location.href,
                line: 0,
                column: 0,
                stack: reason && reason.stack ? String(reason.stack) : '',
                errorType: 'UnhandledRejection'
            });
        } catch (e) { /* ignore */ }
    });

    // fetch and XMLHttpRequest for the network monitor: method, URL, status,
    // size and type only. Never headers or bodies, which carry the signed-in
    // session. The engine keeps these only while network monitoring is on.
    // __tinkerInFlight counts requests still running, so `tinker ctl check` can
    // wait for a page to go quiet before leaving it (leaving mid-fetch makes
    // the page log the aborted requests as errors).
    var netSeq = 0;
    window.__tinkerInFlight = 0;
    function netStart(method, url, kind) {
        window.__tinkerInFlight++;
        var id = (++netSeq) + '-' + Date.now();
        send({ type: 'netRequest', id: id, method: String(method || 'GET').toUpperCase(), url: url, kind: kind });
        return id;
    }
    function netDone() {
        window.__tinkerInFlight = Math.max(0, window.__tinkerInFlight - 1);
    }
    function netEnd(id, status, statusText, length, mime) {
        netDone();
        send({ type: 'netResponse', id: id, status: status, statusText: statusText || '', size: Number(length) || 0, mime: mime || '' });
    }
    function netFail(id, error) {
        netDone();
        send({ type: 'netFailed', id: id, error: String(error) });
    }
    function absolute(url) {
        try { return new URL(url, location.href).href; } catch (e) { return String(url); }
    }
    if (typeof window.fetch === 'function') {
        var originalFetch = window.fetch;
        window.fetch = function (input, init) {
            var id = null;
            try {
                var url = typeof input === 'string' ? input : (input && input.url) || String(input);
                id = netStart((init && init.method) || (input && input.method) || 'GET', absolute(url), 'fetch');
            } catch (e) { /* ignore */ }
            return originalFetch.apply(this, arguments).then(function (response) {
                try {
                    if (id) netEnd(id, response.status, response.statusText,
                        response.headers.get('content-length'), response.headers.get('content-type'));
                } catch (e) { /* ignore */ }
                return response;
            }, function (error) {
                try { if (id) netFail(id, error); } catch (e) { /* ignore */ }
                throw error;
            });
        };
    }
    var xhrOpen = XMLHttpRequest.prototype.open;
    var xhrSend = XMLHttpRequest.prototype.send;
    XMLHttpRequest.prototype.open = function (method, url) {
        try { this.__tinkerRequest = { method: method, url: absolute(url) }; } catch (e) { /* ignore */ }
        return xhrOpen.apply(this, arguments);
    };
    XMLHttpRequest.prototype.send = function () {
        var xhr = this;
        try {
            if (xhr.__tinkerRequest) {
                var id = netStart(xhr.__tinkerRequest.method, xhr.__tinkerRequest.url, 'xhr');
                xhr.addEventListener('loadend', function () {
                    try {
                        if (xhr.status) {
                            netEnd(id, xhr.status, xhr.statusText,
                                xhr.getResponseHeader('content-length'), xhr.getResponseHeader('content-type'));
                        } else {
                            netFail(id, 'network error or aborted');
                        }
                    } catch (e) { /* ignore */ }
                });
            }
        } catch (e) { /* ignore */ }
        return xhrSend.apply(this, arguments);
    };

    // On madnessinteractive.cc, report the site's color scheme so Tinker's
    // chrome can wear it. The site writes the scheme's CSS variables into
    // <html style> and names it in the Color button's aria-label
    // ("Current: Deep Space. Tap → Hazmat, …").
    if (/(^|\.)madnessinteractive\.cc$/.test(location.hostname)) {
        var THEME_VARS = ['--bg-primary', '--bg-solid', '--text-primary', '--accent-primary',
                          '--accent-cyan', '--accent-secondary', '--border-primary'];
        var lastTheme = '';
        var themeTimer = null;
        var nameRetries = 0;

        function schemeName() {
            var buttons = document.querySelectorAll('button[aria-label^="Current:"]');
            for (var i = 0; i < buttons.length; i++) {
                if (/Color/i.test(buttons[i].textContent || '')) {
                    var m = /^Current:\s*([^.]+)\./.exec(buttons[i].getAttribute('aria-label') || '');
                    return m ? m[1].trim() : '';
                }
            }
            return '';
        }

        function reportTheme() {
            var style = document.documentElement.style;
            var vars = {};
            var any = false;
            THEME_VARS.forEach(function (name) {
                var value = style.getPropertyValue(name).trim();
                if (value) {
                    vars[name] = value;
                    any = true;
                }
            });
            if (!any) return; // the app hasn't applied a scheme yet
            var scheme = schemeName();
            // The Color button can mount after the variables land, and mounting
            // isn't an attribute change; look again shortly for its name.
            if (!scheme && nameRetries < 5) {
                nameRetries++;
                setTimeout(scheduleTheme, 1000);
            }
            var msg = { type: 'themeChanged', scheme: scheme, vars: vars };
            var key = JSON.stringify(msg);
            if (key !== lastTheme) {
                lastTheme = key;
                send(msg);
            }
        }

        function scheduleTheme() {
            clearTimeout(themeTimer);
            themeTimer = setTimeout(reportTheme, 120);
        }

        // The scheme's variables land on <html style>; its name on a button the
        // app renders later and relabels on every tap.
        new MutationObserver(scheduleTheme).observe(document.documentElement,
            { attributes: true, attributeFilter: ['style'] });
        new MutationObserver(scheduleTheme).observe(document.documentElement,
            { subtree: true, attributes: true, attributeFilter: ['aria-label'] });
        scheduleTheme();
    }
})();
