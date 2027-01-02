window.tabs = new Map();

// Send a message to Rust. wry injects a frozen window.ipc whose postMessage
// forwards a single string to the host (read via TryGetWebMessageAsString), so
// the payload must be stringified here. Do not reassign window.ipc (frozen).
function send(msg) {
    window.ipc.postMessage(JSON.stringify(msg));
}

// This file is injected as an initialization script, which runs before the
// chrome's HTML is parsed: anything touching the DOM has to wait for it.
function whenReady(fn)
{
    if (document.readyState === 'loading') {
        document.addEventListener('DOMContentLoaded', fn, { once: true });
    } else {
        fn();
    }
}

// Wear the madnessinteractive.cc color scheme in use. Sent by the engine,
// which only accepts it from the site and has already checked every value is
// a plain color or gradient. Chrome variable -> site variables, first wins.
const THEME_MAP = {
    '--t-bg': ['--bg-primary', '--bg-solid'],
    '--t-solid': ['--bg-solid'],
    '--t-text': ['--text-primary'],
    '--t-accent': ['--accent-primary'],
    '--t-focus': ['--accent-cyan', '--accent-secondary'],
    '--t-border': ['--border-primary', '--accent-primary'],
};

function applyTheme(theme)
{
    const vars = (theme && theme.vars) || {};
    const root = document.documentElement.style;
    for (const [name, keys] of Object.entries(THEME_MAP)) {
        const value = keys.map((k) => vars[k]).find(Boolean);
        // A theme without this colour puts the default back (unpinning).
        if (value) root.setProperty(name, value);
        else root.removeProperty(name);
    }
    whenReady(() =>
    {
        const badge = document.getElementById('scheme-badge');
        const scheme = (theme && theme.scheme) || '';
        badge.textContent = scheme;
        badge.title = !scheme ? ''
            : theme.pinned ? 'Pinned palette: ' + scheme + ' (change it in Settings on the control center)'
            : 'madnessinteractive.cc color scheme: ' + scheme;
        badge.hidden = !scheme;
        reportWindowColour();
    });
}

// Tab management functions. `jar` ({ name, colour }) marks a tab in a cookie
// jar of its own; the colour is a #rrggbb Rust has checked.
function createTab(id, url = 'about:blank', title = 'New Tab', jar = null)
{
    const tab = document.createElement('div');
    tab.className = 'tab';
    tab.dataset.tabId = id;
    tab.dataset.url = url;

    setJarOn(tab, jar);

    const titleSpan = document.createElement('span');
    titleSpan.className = 'tab-title';
    titleSpan.textContent = title;

    const closeButton = document.createElement('span');
    closeButton.className = 'tab-close';
    closeButton.textContent = '×';
    closeButton.onclick = (e) =>
    {
        e.stopPropagation();
        send({
            type: 'close',
            id: parseInt(id)
        });
    };

    tab.appendChild(titleSpan);
    tab.appendChild(closeButton);

    tab.onclick = () =>
    {
        // The click that ends a drag isn't a click on the tab.
        if (tab.dataset.dragged) {
            delete tab.dataset.dragged;
            return;
        }
        send({
            type: 'switch',
            id: parseInt(id)
        });
    };

    // Drag a tab off the strip and let go: it moves to a window of its own
    // there (its page keeps running). The pointer is captured, so moves keep
    // coming once it's past the toolbar's edge.
    let drag = null;
    tab.addEventListener('pointerdown', (e) =>
    {
        if (e.button !== 0 || e.target.closest('.tab-close')) return;
        drag = { x: e.clientX, y: e.clientY, moved: false, out: false };
        tab.setPointerCapture(e.pointerId);
    });
    tab.addEventListener('pointermove', (e) =>
    {
        if (!drag) return;
        if (Math.abs(e.clientX - drag.x) + Math.abs(e.clientY - drag.y) > 8) drag.moved = true;
        // Out of the toolbar: below it (onto the page) or above the window.
        drag.out = e.clientY > window.innerHeight + 12 || e.clientY < -12
            || e.clientX < -12 || e.clientX > window.innerWidth + 12;
        tab.classList.toggle('tearing', drag.out);
    });
    const endDrag = (e, cancelled) =>
    {
        if (!drag) return;
        const { moved, out } = drag;
        drag = null;
        tab.classList.remove('tearing');
        if (tab.hasPointerCapture(e.pointerId)) tab.releasePointerCapture(e.pointerId);
        if (moved) tab.dataset.dragged = '1';
        if (!cancelled && moved && out) {
            send({ type: 'move_to_window', id: parseInt(id), window: null, at: [e.screenX, e.screenY] });
        }
    };
    tab.addEventListener('pointerup', (e) => endDrag(e, false));
    tab.addEventListener('pointercancel', (e) => endDrag(e, true));

    // A native menu, drawn by Rust: one in this page would be cut off at the
    // bottom of the toolbar.
    tab.addEventListener('contextmenu', (e) =>
    {
        e.preventDefault();
        send({ type: 'tab_menu', id: parseInt(id), x: e.clientX, y: e.clientY });
    });

    const strip = document.getElementById('tabs');
    strip.appendChild(tab);
    window.tabs.set(id, tab);

    return tab;
}

// Mark a tab as in `jar` ({ name, colour }), or in the window's own (null).
function setJarOn(tab, jar)
{
    let label = tab.querySelector('.tab-jar');
    if (!jar || !jar.name) {
        tab.classList.remove('in-jar');
        tab.style.removeProperty('--jar');
        delete tab.dataset.jar;
        tab.removeAttribute('title');
        if (label) label.remove();
        return;
    }
    tab.classList.add('in-jar');
    tab.style.setProperty('--jar', jar.colour);
    tab.dataset.jar = jar.name;
    tab.title = 'Jar: ' + jar.name;
    if (!label) {
        label = document.createElement('span');
        label.className = 'tab-jar';
        tab.prepend(label);
    }
    label.textContent = jar.name;
}

// A jar was renamed: its tabs wear the new name.
function setTabJar(id, jar)
{
    const tab = window.tabs.get(id);
    if (tab) setJarOn(tab, jar);
}

function removeTab(id)
{
    const tab = window.tabs.get(id);
    if (tab) {
        tab.remove();
        window.tabs.delete(id);
    }
}

function updateTabUrl(id, url)
{
    const tab = window.tabs.get(id);
    if (tab) {
        tab.dataset.url = url;
    }
}

function updateTabTitle(id, title)
{
    const tab = window.tabs.get(id);
    if (tab) {
        const titleSpan = tab.querySelector('.tab-title');
        if (titleSpan)
        {
            titleSpan.textContent = title;
        }
    }
}

function setActiveTab(id) {
    window.tabs.forEach((tab) =>
    {
        tab.classList.remove('active');
    });
    const tab = window.tabs.get(id);
    if (tab)
    {
        tab.classList.add('active');
        // Once tabs are at their narrowest the strip scrolls; keep this one visible.
        tab.scrollIntoView({ block: 'nearest', inline: 'nearest' });
    }
}

// The window's split view (null: none): its tabs wear their pane number,
// dimmed while a tab outside the split is showing, and a marker under the
// toolbar sits over the pane that's active (side by side only).
function setSplit(state)
{
    whenReady(() =>
    {
        const members = (state && state.tabs) || [];
        const showing = !!(state && state.showing);
        window.tabs.forEach((tab, id) =>
        {
            const pane = members.indexOf(Number(id));
            let badge = tab.querySelector('.tab-pane');
            tab.classList.toggle('in-split', pane >= 0);
            tab.classList.toggle('split-idle', pane >= 0 && !showing);
            if (pane >= 0) {
                if (!badge) {
                    badge = document.createElement('span');
                    badge.className = 'tab-pane';
                    tab.insertBefore(badge, tab.firstChild);
                }
                badge.textContent = String(pane + 1);
                badge.title = 'Pane ' + (pane + 1) + ' of ' + members.length;
            } else if (badge) {
                badge.remove();
            }
        });
        const active = members.indexOf(state ? state.active : -1);
        const marker = document.getElementById('pane-marker');
        marker.hidden = !(showing && state.axis !== 'rows' && active >= 0);
        if (!marker.hidden) {
            marker.style.left = (active * 100 / members.length) + '%';
            marker.style.width = (100 / members.length) + '%';
        }
        const button = document.getElementById('split-button');
        button.classList.toggle('on', showing);
        button.title = (showing ? 'Back to one pane' : 'Split view: this tab and the next') + ' (hold for options)';
        const mirroring = showing && !!state.mirror;
        const mirror = document.getElementById('mirror-button');
        mirror.hidden = !showing;
        mirror.classList.toggle('on', mirroring);
        mirror.title = (mirroring
            ? 'Mirroring' + (state.hover === false ? ' clicks only' : '') + ': pane ' + (active + 1) + ' leads (click to stop)'
            : 'Mirror input across panes: the pane you\u2019re in leads') + ' (hold for options)';
        document.body.classList.toggle('mirroring', mirroring);
        if (!mirroring) document.getElementById('mirror-notice').hidden = true;
    });
}

// What a mirroring follower couldn't follow ("Pane 2: no button “Save”
// here…"), shown for a few seconds; hover for the whole line.
let mirrorNoticeTimer = null;
function mirrorNotice(text)
{
    whenReady(() =>
    {
        const notice = document.getElementById('mirror-notice');
        notice.textContent = text;
        notice.title = text;
        notice.hidden = false;
        clearTimeout(mirrorNoticeTimer);
        mirrorNoticeTimer = setTimeout(() => { notice.hidden = true; }, 6000);
    });
}

// Hold or right-click the split or mirror button for its options (`menu`:
// split_menu or mirror_menu): a native menu below the button (one in this
// page would be cut off at the bottom of the toolbar). A hold that opened the
// menu isn't a click.
function optionsOnHold(button, menu)
{
    let timer = null;
    const open = () =>
    {
        timer = null;
        button.dataset.held = '1';
        const r = button.getBoundingClientRect();
        send({ type: menu, x: r.left, y: r.bottom });
    };
    button.addEventListener('contextmenu', (e) =>
    {
        e.preventDefault();
        open();
    });
    button.addEventListener('pointerdown', (e) =>
    {
        if (e.button !== 0) return;
        delete button.dataset.held;
        timer = setTimeout(open, 450);
    });
    const cancel = () =>
    {
        clearTimeout(timer);
        timer = null;
    };
    button.addEventListener('pointerup', cancel);
    button.addEventListener('pointerleave', cancel);
}

// True once for a click that ends a hold which opened the options menu.
function wasHeld(button)
{
    const held = button.dataset.held === '1';
    delete button.dataset.held;
    return held;
}

// The chrome's solid colour, as rgb, for the window behind the pages: it
// shows in the gaps between a split's panes.
function reportWindowColour()
{
    const probe = document.createElement('span');
    probe.style.color = 'var(--t-solid)';
    probe.hidden = true;
    document.body.appendChild(probe);
    const parts = getComputedStyle(probe).color.match(/[\d.]+/g);
    probe.remove();
    if (parts && parts.length >= 3) {
        send({ type: 'windowColour', rgb: parts.slice(0, 3).map((n) => Math.round(Number(n))) });
    }
}

// macOS unified title bar: the traffic lights sit at the left of the address
// row, and the chrome's empty space moves the window (double-click zooms),
// like a real title bar. Rust handles dragWindow/zoomWindow immediately.
function setUnifiedTitlebar(on, clearancePx)
{
    document.documentElement.style.setProperty('--t-lights', on ? clearancePx + 'px' : '0px');
    whenReady(() => document.body.classList.toggle('unified', !!on));
}

function isDragSurface(target)
{
    return document.body.classList.contains('unified')
        && !target.closest('button, input, .tab, #scheme-badge');
}

whenReady(() =>
{
    for (const id of ['address-bar', 'tab-bar']) {
        document.getElementById(id).addEventListener('mousedown', (e) =>
        {
            if (e.button !== 0 || !isDragSurface(e.target)) return;
            // The drag loop swallows the first click's mouse-up, so read the
            // double click off the second mouse-down rather than dblclick.
            send({ type: e.detail === 2 ? 'zoomWindow' : 'dragWindow' });
        });
    }
});

// Mark the page while it's hidden, so tab styles skip their fade (tab_bar.html).
function syncHidden()
{
    document.documentElement.classList.toggle('doc-hidden', document.hidden);
}
document.addEventListener('visibilitychange', syncHidden);
whenReady(syncHidden);

// Address-bar helpers (Rust -> page)
function isNewTabUrl(url)
{
    // By scheme and host, as newtab.rs judges it: http://tinker.newtab.example.com/ is
    // someone's page, and blanking its address bar would hide where it is.
    try {
        const u = new URL(url);
        if (u.username || u.password) return false;
        return (u.protocol === 'tinker:' && u.host === 'newtab') || (u.protocol === 'http:' && u.host === 'tinker.newtab');
    } catch (e) {
        return false;
    }
}

function updateAddressBar(url)
{
    const input = document.getElementById('url-input');
    if (!input) return;
    if (isNewTabUrl(url)) {
        // Empty, like a real new tab. Typing goes to the control center's own
        // search box (the page has focus), so don't fake a second focus here.
        input.value = '';
    } else if (document.activeElement !== input) {
        input.value = url;
    }
}

// Cmd+L: the cursor in the address bar, its text selected to type over.
function focusAddressBar()
{
    const input = document.getElementById('url-input');
    if (!input) return;
    input.focus();
    input.select();
}

function normalizeUrl(input)
{
    let url = input.trim();
    if (!url) return null;
    if (!/^https?:\/\//i.test(url)) {
        if (url.includes('.') && !url.includes(' ')) {
            url = 'https://' + url;
        } else {
            url = 'https://www.google.com/search?q=' + encodeURIComponent(url);
        }
    }
    return url;
}

// Event listeners (after the DOM exists; see whenReady)
whenReady(() =>
{
    document.getElementById('new-tab-button').onclick = () =>
    {
        // No URL: Tinker opens its new-tab control center.
        send({
            type: 'create',
            url: ''
        });
    };

    document.getElementById('url-input').addEventListener('keypress', (e) =>
    {
        if (e.key === 'Enter') {
            const url = normalizeUrl(e.target.value);
            if (url) send({ type: 'navigate', url: url });
        }
    });

    // The gear: settings live on the control center.
    document.getElementById('brand').onclick = () => send({ type: 'open_settings' });
    document.getElementById('back-button').onclick = () => send({ type: 'back' });
    document.getElementById('forward-button').onclick = () => send({ type: 'forward' });
    document.getElementById('reload-button').onclick = () => send({ type: 'reload' });
    const split = document.getElementById('split-button');
    const mirror = document.getElementById('mirror-button');
    split.onclick = () => { if (!wasHeld(split)) send({ type: 'toggle_split' }); };
    mirror.onclick = () => { if (!wasHeld(mirror)) send({ type: 'toggle_mirror' }); };
    optionsOnHold(split, 'split_menu');
    optionsOnHold(mirror, 'mirror_menu');
    reportWindowColour();
});
