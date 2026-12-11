// Text contrast on the visible page, by WCAG 2 relative luminance. Run by
// `tinker ctl themes` once per color scheme; returns the worst offenders.
// Every visible element with its own text is measured against the colour
// actually behind it: its own and its ancestors' backgrounds composited over
// the page base, with its text colour faded by any opacity on the way up.
(function () {
    'use strict';

    function parse(color) {
        var m = /rgba?\(([^)]+)\)/.exec(color || '');
        if (!m) return null;
        var p = m[1].split(/[\s,\/]+/).filter(Boolean).map(parseFloat);
        return { r: p[0], g: p[1], b: p[2], a: p.length > 3 ? p[3] : 1 };
    }

    // `top` (with alpha) laid over the opaque `bottom`.
    function over(top, bottom, alpha) {
        var a = top.a * (alpha === undefined ? 1 : alpha);
        return {
            r: top.r * a + bottom.r * (1 - a),
            g: top.g * a + bottom.g * (1 - a),
            b: top.b * a + bottom.b * (1 - a),
            a: 1
        };
    }

    function luminance(c) {
        function channel(v) {
            v /= 255;
            return v <= 0.03928 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4);
        }
        return 0.2126 * channel(c.r) + 0.7152 * channel(c.g) + 0.0722 * channel(c.b);
    }

    function ratio(a, b) {
        var la = luminance(a), lb = luminance(b);
        return (Math.max(la, lb) + 0.05) / (Math.min(la, lb) + 0.05);
    }

    function css(c) {
        return 'rgb(' + Math.round(c.r) + ', ' + Math.round(c.g) + ', ' + Math.round(c.b) + ')';
    }

    // The page's base colour: the scheme's solid background when the site
    // sets one, else the canvas (white).
    var root = getComputedStyle(document.documentElement);
    var base = parse(root.getPropertyValue('--bg-solid')) || parse(root.backgroundColor);
    if (!base || base.a === 0) base = parse(getComputedStyle(document.body).backgroundColor);
    if (!base || base.a === 0) base = { r: 255, g: 255, b: 255, a: 1 };
    base.a = 1;

    // Background behind `el`, and whether a gradient or image was involved
    // (then the solid colours underneath are only a guess).
    function background(el) {
        var layers = [];
        var guessed = false;
        for (var node = el; node && node.nodeType === 1; node = node.parentElement) {
            var style = getComputedStyle(node);
            var color = parse(style.backgroundColor);
            if (color && color.a > 0) layers.push(color);
            if (style.backgroundImage && style.backgroundImage !== 'none') guessed = true;
        }
        var bg = base;
        for (var i = layers.length - 1; i >= 0; i--) bg = over(layers[i], bg);
        return { color: bg, guessed: guessed };
    }

    function opacity(el) {
        var value = 1;
        for (var node = el; node && node.nodeType === 1; node = node.parentElement) {
            value *= parseFloat(getComputedStyle(node).opacity) || 0;
        }
        return value;
    }

    function ownText(el) {
        var text = '';
        for (var i = 0; i < el.childNodes.length; i++) {
            var child = el.childNodes[i];
            if (child.nodeType === 3) text += child.nodeValue;
        }
        return text.replace(/\s+/g, ' ').trim();
    }

    function describe(el) {
        var where = el.tagName.toLowerCase();
        if (el.id) where += '#' + el.id;
        var cls = (el.getAttribute('class') || '').split(/\s+/).filter(Boolean)[0];
        if (cls) where += '.' + cls;
        return where;
    }

    var checked = 0;
    var issues = [];
    var seen = {};
    var all = document.body ? document.body.getElementsByTagName('*') : [];
    for (var i = 0; i < all.length && checked < 2000; i++) {
        var el = all[i];
        if (/^(SCRIPT|STYLE|NOSCRIPT|TEMPLATE|svg|path)$/i.test(el.tagName)) continue;
        var text = ownText(el);
        if (!text) continue;
        var rect = el.getBoundingClientRect();
        if (rect.width === 0 || rect.height === 0) continue;
        if (rect.bottom <= 0 || rect.top >= innerHeight || rect.right <= 0 || rect.left >= innerWidth) continue;
        var style = getComputedStyle(el);
        if (style.visibility === 'hidden' || style.display === 'none') continue;
        var fade = opacity(el);
        if (fade < 0.1) continue;
        var fg = parse(style.color);
        if (!fg) continue;

        checked++;
        var bg = background(el);
        var seenFg = over(fg, bg.color, fade);
        var contrast = ratio(seenFg, bg.color);
        var size = parseFloat(style.fontSize) || 16;
        var large = size >= 24 || (size >= 18.66 && (parseInt(style.fontWeight, 10) || 400) >= 700);
        var needed = large ? 3 : 4.5;
        if (contrast >= needed) continue;

        var key = describe(el) + '|' + css(seenFg) + '|' + css(bg.color);
        if (seen[key]) {
            seen[key].count++;
            continue;
        }
        var issue = {
            text: text.slice(0, 40),
            where: describe(el),
            ratio: Math.round(contrast * 100) / 100,
            needed: needed,
            fg: css(seenFg),
            bg: css(bg.color),
            bgGuessed: bg.guessed,
            count: 1
        };
        seen[key] = issue;
        issues.push(issue);
    }

    issues.sort(function (a, b) { return a.ratio - b.ratio; });
    var failing = issues.reduce(function (sum, issue) { return sum + issue.count; }, 0);
    return {
        url: location.href,
        checked: checked,
        failing: failing,
        worst: issues.length ? issues[0].ratio : null,
        issues: issues.slice(0, 10)
    };
})();
