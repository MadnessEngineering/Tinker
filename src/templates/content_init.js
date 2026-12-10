// Injected into every page loaded in the content view. Reports page lifecycle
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

    function report() {
        send({ type: 'pageLoaded', url: location.href });
        send({ type: 'titleChanged', title: document.title });
    }

    if (document.readyState === 'complete') {
        report();
    }
    window.addEventListener('load', report);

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
