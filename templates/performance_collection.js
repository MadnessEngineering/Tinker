// Performance metrics collection script
// This script collects comprehensive performance data from the browser

(function() {
    'use strict';

    const perfData = {
        coreWebVitals: {},
        navigationTiming: {},
        resourceTimings: [],
        memory: {},
        timestamp: Date.now()
    };

    function reported(value) {
        return typeof value === 'number' && isFinite(value) ? value : null;
    }

    function entriesOfType(type) {
        return performance.getEntriesByType ? performance.getEntriesByType(type) : [];
    }

    // Collect Core Web Vitals. LCP, CLS and INP come only from what
    // content_init.js observed, since their entries never reach
    // performance.getEntriesByType. A metric the engine doesn't provide is
    // null, never 0.
    function collectCoreWebVitals() {
        const observed = window.__tinkerVitals || {};
        if (typeof observed.flush === 'function') observed.flush();
        const fid = reported(observed.fid);
        return {
            lcp: reported(observed.lcp),
            fid: fid !== null ? fid : firstInputDelay(),
            cls: reported(observed.cls),
            inp: reported(observed.inp),
            ttfb: timeToFirstByte(),
            fcp: firstContentfulPaint()
        };
    }

    // Unlike LCP, CLS and INP, the first input is on the performance timeline
    // as well.
    function firstInputDelay() {
        const entry = entriesOfType('first-input')[0];
        return entry ? entry.processingStart - entry.startTime : null;
    }

    // TTFB as web.dev measures it: from the navigation's start to the first
    // byte of its response, so redirects, DNS and connecting count as well. A
    // document fetched over HTTP has one even when it rounds to 0 ms (WebKit
    // coarsens to whole milliseconds, and a local server answers faster); one
    // that wasn't fetched (loaded from a string, say) has none, where
    // performance.timing would call it 0.
    function timeToFirstByte() {
        const navigation = entriesOfType('navigation')[0];
        if (!navigation || !/^https?:/.test(navigation.name || '')) return null;
        return navigation.responseStart;
    }

    // By type as well as name: a page's own performance.mark can share the name.
    function firstContentfulPaint() {
        const paint = performance.getEntriesByName
            ? performance.getEntriesByName('first-contentful-paint', 'paint')[0]
            : null;
        return paint ? paint.startTime : null;
    }

    // Collect Navigation Timing
    function collectNavigationTiming() {
        if (!performance.timing) {
            return null;
        }

        const timing = performance.timing;
        const navigation = performance.navigation || {};

        return {
            navigation_start: timing.navigationStart,
            unload_event_start: timing.unloadEventStart || null,
            unload_event_end: timing.unloadEventEnd || null,
            redirect_start: timing.redirectStart || null,
            redirect_end: timing.redirectEnd || null,
            redirect_count: navigation.redirectCount || 0,
            fetch_start: timing.fetchStart,
            domain_lookup_start: timing.domainLookupStart,
            domain_lookup_end: timing.domainLookupEnd,
            connect_start: timing.connectStart,
            connect_end: timing.connectEnd,
            secure_connection_start: timing.secureConnectionStart || null,
            request_start: timing.requestStart,
            response_start: timing.responseStart,
            response_end: timing.responseEnd,
            dom_interactive: timing.domInteractive,
            dom_content_loaded_event_start: timing.domContentLoadedEventStart,
            dom_content_loaded_event_end: timing.domContentLoadedEventEnd,
            dom_complete: timing.domComplete,
            load_event_start: timing.loadEventStart,
            load_event_end: timing.loadEventEnd
        };
    }

    // Collect Resource Timing
    function collectResourceTimings() {
        if (!performance.getEntriesByType) {
            return [];
        }

        const resources = performance.getEntriesByType('resource');
        return resources.map(resource => ({
            name: resource.name,
            initiator_type: resource.initiatorType,
            start_time: resource.startTime,
            duration: resource.duration,
            fetch_start: resource.fetchStart,
            domain_lookup_start: resource.domainLookupStart,
            domain_lookup_end: resource.domainLookupEnd,
            connect_start: resource.connectStart,
            connect_end: resource.connectEnd,
            secure_connection_start: resource.secureConnectionStart || null,
            request_start: resource.requestStart,
            response_start: resource.responseStart,
            response_end: resource.responseEnd,
            transfer_size: resource.transferSize || 0,
            encoded_body_size: resource.encodedBodySize || 0,
            decoded_body_size: resource.decodedBodySize || 0,
            from_cache: resource.transferSize === 0 && resource.decodedBodySize > 0
        }));
    }

    // Collect Memory Metrics. The JS heap comes from performance.memory, which
    // only Chromium has; elsewhere it's null, not 0. No page API counts event
    // listeners or detached nodes, so those are null on every engine.
    function collectMemoryMetrics() {
        const memory = performance.memory;
        return {
            js_heap_size_limit: memory ? memory.jsHeapSizeLimit : null,
            total_js_heap_size: memory ? memory.totalJSHeapSize : null,
            used_js_heap_size: memory ? memory.usedJSHeapSize : null,
            dom_node_count: document.getElementsByTagName('*').length,
            event_listener_count: null,
            detached_node_count: null,
            timestamp: Date.now()
        };
    }

    // Long Task Timing (requires PerformanceObserver)
    function collectLongTasks() {
        if (!window.PerformanceObserver || !PerformanceObserver.supportedEntryTypes.includes('longtask')) {
            return [];
        }

        const longTasks = performance.getEntriesByType('longtask');
        return longTasks.map(task => ({
            name: task.name,
            entry_type: task.entryType,
            start_time: task.startTime,
            duration: task.duration,
            attribution: task.attribution ? task.attribution.map(attr => ({
                name: attr.name,
                entry_type: attr.entryType,
                start_time: attr.startTime,
                duration: attr.duration,
                container_type: attr.containerType,
                container_src: attr.containerSrc,
                container_id: attr.containerId,
                container_name: attr.containerName
            })) : []
        }));
    }

    // Paint Timing
    function collectPaintTimings() {
        if (!performance.getEntriesByType) {
            return {};
        }

        const paintEntries = performance.getEntriesByType('paint');
        const timings = {};

        paintEntries.forEach(entry => {
            timings[entry.name.replace(/-/g, '_')] = entry.startTime;
        });

        return timings;
    }

    // Collect all performance data
    perfData.coreWebVitals = collectCoreWebVitals();
    perfData.navigationTiming = collectNavigationTiming();
    perfData.resourceTimings = collectResourceTimings();
    perfData.memory = collectMemoryMetrics();
    perfData.longTasks = collectLongTasks();
    perfData.paintTimings = collectPaintTimings();

    // Return the collected data. The browser's dispatch_js wrapper serializes
    // the eval result, so return the object directly to avoid double-encoding.
    return perfData;
})();
