//! Browser performance monitoring and metrics collection
//!
//! This module provides comprehensive performance tracking including:
//! - Core Web Vitals (LCP, FID, CLS, INP, TTFB)
//! - Navigation timing
//! - Resource timing
//! - JavaScript profiling
//! - Memory usage tracking

use serde::{Serialize, Deserialize};
use std::collections::HashMap;
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{debug, info, warn};
use anyhow::Result;

/// How a metric the page's engine doesn't provide reads in text, where a 0
/// would pass for a measurement.
const NOT_REPORTED: &str = "not reported";

/// Share of the JS heap limit in use above which memory use is high.
const HIGH_HEAP_PERCENT: f64 = 80.0;

/// Core Web Vitals metrics. A metric the page's engine doesn't provide is
/// `None` (null in the page's report).
///
/// See: https://web.dev/vitals/
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoreWebVitals {
    /// Largest Contentful Paint (LCP) - Loading performance
    /// Good: < 2.5s, Needs improvement: 2.5s - 4s, Poor: > 4s
    pub lcp: Option<f64>,

    /// First Input Delay (FID) - Interactivity
    /// Good: < 100ms, Needs improvement: 100ms - 300ms, Poor: > 300ms
    pub fid: Option<f64>,

    /// Cumulative Layout Shift (CLS) - Visual stability
    /// Good: < 0.1, Needs improvement: 0.1 - 0.25, Poor: > 0.25
    pub cls: Option<f64>,

    /// Interaction to Next Paint (INP) - Responsiveness
    /// Good: < 200ms, Needs improvement: 200ms - 500ms, Poor: > 500ms
    pub inp: Option<f64>,

    /// Time to First Byte (TTFB) - Server response time, from the navigation's start
    /// Good: < 800ms, Needs improvement: 800ms - 1800ms, Poor: > 1800ms
    pub ttfb: Option<f64>,

    /// First Contentful Paint (FCP)
    /// Good: < 1.8s, Needs improvement: 1.8s - 3s, Poor: > 3s
    pub fcp: Option<f64>,
}

impl CoreWebVitals {
    pub fn new() -> Self {
        Self {
            lcp: None,
            fid: None,
            cls: None,
            inp: None,
            ttfb: None,
            fcp: None,
        }
    }

    /// Check if all reported metrics are within "good" thresholds; one that
    /// isn't reported doesn't count against it.
    pub fn is_good(&self) -> bool {
        self.lcp.map_or(true, |v| v < 2500.0) &&
        self.fid.map_or(true, |v| v < 100.0) &&
        self.cls.map_or(true, |v| v < 0.1) &&
        self.inp.map_or(true, |v| v < 200.0) &&
        self.ttfb.map_or(true, |v| v < 800.0) &&
        self.fcp.map_or(true, |v| v < 1800.0)
    }

    /// Score (0-100) of LCP, FID and CLS against their thresholds, averaged
    /// over those reported; `None` when none of them is.
    pub fn get_score(&self) -> Option<u8> {
        let mut score = 0;
        let mut count = 0;

        if let Some(lcp) = self.lcp {
            score += if lcp < 2500.0 { 100 } else if lcp < 4000.0 { 50 } else { 0 };
            count += 1;
        }

        if let Some(fid) = self.fid {
            score += if fid < 100.0 { 100 } else if fid < 300.0 { 50 } else { 0 };
            count += 1;
        }

        if let Some(cls) = self.cls {
            score += if cls < 0.1 { 100 } else if cls < 0.25 { 50 } else { 0 };
            count += 1;
        }

        (count > 0).then(|| (score / count) as u8)
    }
}

impl Default for CoreWebVitals {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for CoreWebVitals {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "LCP {}, FID {}, CLS {}, INP {}, TTFB {}, FCP {}",
            millis(self.lcp),
            millis(self.fid),
            self.cls.map_or_else(|| NOT_REPORTED.to_string(), |cls| format!("{cls:.3}")),
            millis(self.inp),
            millis(self.ttfb),
            millis(self.fcp),
        )
    }
}

fn millis(value: Option<f64>) -> String {
    value.map_or_else(|| NOT_REPORTED.to_string(), |ms| format!("{ms:.1} ms"))
}

/// Navigation timing metrics based on Navigation Timing API
///
/// See: https://www.w3.org/TR/navigation-timing-2/
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NavigationTiming {
    /// Time when navigation started
    pub navigation_start: u64,

    /// Unload event timing
    pub unload_event_start: Option<u64>,
    pub unload_event_end: Option<u64>,

    /// Redirect timing
    pub redirect_start: Option<u64>,
    pub redirect_end: Option<u64>,
    pub redirect_count: u32,

    /// Fetch/cache timing
    pub fetch_start: u64,
    pub domain_lookup_start: u64,
    pub domain_lookup_end: u64,
    pub connect_start: u64,
    pub connect_end: u64,
    pub secure_connection_start: Option<u64>,

    /// Request/response timing
    pub request_start: u64,
    pub response_start: u64,
    pub response_end: u64,

    /// DOM processing timing
    pub dom_interactive: u64,
    pub dom_content_loaded_event_start: u64,
    pub dom_content_loaded_event_end: u64,
    pub dom_complete: u64,

    /// Load event timing
    pub load_event_start: u64,
    pub load_event_end: u64,
}

impl NavigationTiming {
    /// Calculate total page load time in milliseconds
    pub fn total_load_time(&self) -> u64 {
        self.load_event_end.saturating_sub(self.navigation_start)
    }

    /// Calculate DNS lookup time in milliseconds
    pub fn dns_time(&self) -> u64 {
        self.domain_lookup_end.saturating_sub(self.domain_lookup_start)
    }

    /// Calculate TCP connection time in milliseconds
    pub fn tcp_time(&self) -> u64 {
        self.connect_end.saturating_sub(self.connect_start)
    }

    /// Calculate request time in milliseconds
    pub fn request_time(&self) -> u64 {
        self.response_start.saturating_sub(self.request_start)
    }

    /// Calculate response time in milliseconds
    pub fn response_time(&self) -> u64 {
        self.response_end.saturating_sub(self.response_start)
    }

    /// Calculate DOM processing time in milliseconds
    pub fn dom_processing_time(&self) -> u64 {
        self.dom_complete.saturating_sub(self.dom_interactive)
    }
}

/// Resource timing entry for individual resources
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResourceTiming {
    /// Resource name/URL
    pub name: String,

    /// Resource type (script, stylesheet, image, etc.)
    pub initiator_type: String,

    /// Start time relative to navigation start
    pub start_time: f64,

    /// Duration of the resource load
    pub duration: f64,

    /// Detailed timing breakdown
    pub fetch_start: f64,
    pub domain_lookup_start: f64,
    pub domain_lookup_end: f64,
    pub connect_start: f64,
    pub connect_end: f64,
    pub secure_connection_start: Option<f64>,
    pub request_start: f64,
    pub response_start: f64,
    pub response_end: f64,

    /// Transfer size in bytes
    pub transfer_size: u64,

    /// Encoded body size in bytes
    pub encoded_body_size: u64,

    /// Decoded body size in bytes
    pub decoded_body_size: u64,

    /// Whether resource was loaded from cache
    pub from_cache: bool,
}

impl ResourceTiming {
    /// Calculate DNS lookup time
    pub fn dns_time(&self) -> f64 {
        self.domain_lookup_end - self.domain_lookup_start
    }

    /// Calculate TCP connection time
    pub fn tcp_time(&self) -> f64 {
        self.connect_end - self.connect_start
    }

    /// Calculate time to first byte
    pub fn ttfb(&self) -> f64 {
        self.response_start - self.request_start
    }

    /// Calculate download time
    pub fn download_time(&self) -> f64 {
        self.response_end - self.response_start
    }
}

/// JavaScript execution profile
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JavaScriptProfile {
    /// Profile ID
    pub id: String,

    /// Script URL or identifier
    pub script_url: String,

    /// Start time
    pub start_time: u64,

    /// End time
    pub end_time: u64,

    /// Total execution time in milliseconds
    pub duration: f64,

    /// Function call breakdown
    pub functions: Vec<FunctionProfile>,

    /// Total number of function calls
    pub call_count: u32,
}

impl JavaScriptProfile {
    pub fn new(id: String, script_url: String) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        Self {
            id,
            script_url,
            start_time: now,
            end_time: 0,
            duration: 0.0,
            functions: Vec::new(),
            call_count: 0,
        }
    }

    pub fn finish(&mut self) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        self.end_time = now;
        self.duration = (now - self.start_time) as f64;
    }
}

/// Individual function execution profile
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionProfile {
    /// Function name
    pub name: String,

    /// File and line number
    pub location: String,

    /// Self time in milliseconds (excluding callees)
    pub self_time: f64,

    /// Total time in milliseconds (including callees)
    pub total_time: f64,

    /// Number of times called
    pub call_count: u32,
}

/// Memory usage metrics. A figure the page can't provide is `None` (null in
/// the page's report): the JS heap comes from `performance.memory`, which only
/// Chromium has, and no page API counts event listeners or detached nodes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryMetrics {
    /// JavaScript heap size limit in bytes
    pub js_heap_size_limit: Option<u64>,

    /// Total allocated JavaScript heap size in bytes
    pub total_js_heap_size: Option<u64>,

    /// Used JavaScript heap size in bytes
    pub used_js_heap_size: Option<u64>,

    /// Number of DOM nodes
    pub dom_node_count: u32,

    /// Number of event listeners
    pub event_listener_count: Option<u32>,

    /// Number of detached DOM nodes
    pub detached_node_count: Option<u32>,

    /// Timestamp when metrics were collected
    pub timestamp: u64,
}

impl MemoryMetrics {
    /// Used share of the heap limit, in percent; `None` when the heap isn't
    /// reported.
    pub fn heap_usage_percentage(&self) -> Option<f64> {
        let (used, limit) = (self.used_js_heap_size?, self.js_heap_size_limit?);
        (limit > 0).then(|| used as f64 / limit as f64 * 100.0)
    }

    /// Check if memory usage is concerning (above `HIGH_HEAP_PERCENT` percent
    /// of the limit); never when the heap isn't reported.
    pub fn is_high_memory_usage(&self) -> bool {
        self.heap_usage_percentage().is_some_and(|percent| percent > HIGH_HEAP_PERCENT)
    }
}

impl fmt::Display for MemoryMetrics {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = |value: Option<u32>| value.map_or_else(|| NOT_REPORTED.to_string(), |n| n.to_string());
        write!(
            f,
            "heap used {}, {} DOM nodes, event listeners {}, detached nodes {}",
            self.used_js_heap_size
                .map_or_else(|| NOT_REPORTED.to_string(), |bytes| format!("{} MB", bytes / 1024 / 1024)),
            self.dom_node_count,
            count(self.event_listener_count),
            count(self.detached_node_count),
        )
    }
}

/// Custom performance marker
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PerformanceMarker {
    /// Marker name
    pub name: String,

    /// Timestamp when marker was created
    pub timestamp: f64,

    /// Optional additional data
    pub metadata: Option<HashMap<String, String>>,
}

/// Custom performance measure (between two markers)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PerformanceMeasure {
    /// Measure name
    pub name: String,

    /// Start marker name
    pub start_mark: String,

    /// End marker name
    pub end_mark: String,

    /// Duration in milliseconds
    pub duration: f64,

    /// Timestamp when measure was created
    pub timestamp: f64,
}

/// Performance monitor state and metrics collector
pub struct PerformanceMonitor {
    /// Whether monitoring is active
    monitoring: bool,

    /// Core Web Vitals metrics
    core_web_vitals: CoreWebVitals,

    /// Navigation timing
    navigation_timing: Option<NavigationTiming>,

    /// Resource timing entries
    resource_timings: Vec<ResourceTiming>,

    /// JavaScript profiles
    js_profiles: Vec<JavaScriptProfile>,

    /// Current active profile
    active_profile: Option<JavaScriptProfile>,

    /// Memory snapshots
    memory_snapshots: Vec<MemoryMetrics>,

    /// Custom markers
    markers: Vec<PerformanceMarker>,

    /// Custom measures
    measures: Vec<PerformanceMeasure>,

    /// Maximum number of resource entries to keep
    max_resource_entries: usize,
}

impl PerformanceMonitor {
    pub fn new() -> Self {
        Self {
            monitoring: false,
            core_web_vitals: CoreWebVitals::new(),
            navigation_timing: None,
            resource_timings: Vec::new(),
            js_profiles: Vec::new(),
            active_profile: None,
            memory_snapshots: Vec::new(),
            markers: Vec::new(),
            measures: Vec::new(),
            max_resource_entries: 500,
        }
    }

    /// Start performance monitoring
    pub fn start_monitoring(&mut self) {
        info!("Starting performance monitoring");
        self.monitoring = true;
        self.reset();
    }

    /// Stop performance monitoring
    pub fn stop_monitoring(&mut self) {
        info!("Stopping performance monitoring");
        self.monitoring = false;
    }

    /// Check if monitoring is active
    pub fn is_monitoring(&self) -> bool {
        self.monitoring
    }

    /// Reset all metrics
    pub fn reset(&mut self) {
        debug!("Resetting performance metrics");
        self.core_web_vitals = CoreWebVitals::new();
        self.navigation_timing = None;
        self.resource_timings.clear();
        self.js_profiles.clear();
        self.active_profile = None;
        self.memory_snapshots.clear();
        self.markers.clear();
        self.measures.clear();
    }

    /// Update Core Web Vitals
    pub fn update_core_web_vitals(&mut self, vitals: CoreWebVitals) {
        debug!("Updating Core Web Vitals: {vitals}");
        self.core_web_vitals = vitals;
    }

    /// Set navigation timing
    pub fn set_navigation_timing(&mut self, timing: NavigationTiming) {
        debug!("Setting navigation timing");
        self.navigation_timing = Some(timing);
    }

    /// Add resource timing entry
    pub fn add_resource_timing(&mut self, timing: ResourceTiming) {
        debug!("Adding resource timing for: {}", timing.name);

        // Keep only the most recent entries
        if self.resource_timings.len() >= self.max_resource_entries {
            self.resource_timings.remove(0);
        }

        self.resource_timings.push(timing);
    }

    /// Start JavaScript profiling
    pub fn start_js_profile(&mut self, script_url: String) -> String {
        let id = format!("profile_{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis());

        // debug: the script's URL (the engine logs the id at info).
        debug!("Starting JavaScript profile {} for {}", id, script_url);
        let profile = JavaScriptProfile::new(id.clone(), script_url);
        self.active_profile = Some(profile);

        id
    }

    /// Stop JavaScript profiling
    pub fn stop_js_profile(&mut self) -> Option<JavaScriptProfile> {
        if let Some(mut profile) = self.active_profile.take() {
            profile.finish();
            info!("Stopped JavaScript profile: {} ({}ms)",
                  profile.id, profile.duration);
            self.js_profiles.push(profile.clone());
            Some(profile)
        } else {
            warn!("No active JavaScript profile to stop");
            None
        }
    }

    /// Add memory snapshot
    pub fn add_memory_snapshot(&mut self, metrics: MemoryMetrics) {
        debug!("Adding memory snapshot: {metrics}");

        if let Some(percent) = metrics.heap_usage_percentage().filter(|_| metrics.is_high_memory_usage()) {
            warn!("High memory usage detected: {percent:.1}%");
        }

        self.memory_snapshots.push(metrics);
    }

    /// Add custom marker
    pub fn add_marker(&mut self, name: String, metadata: Option<HashMap<String, String>>) {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as f64;

        debug!("Adding performance marker: {}", name);
        self.markers.push(PerformanceMarker {
            name,
            timestamp,
            metadata,
        });
    }

    /// Add custom measure between two markers
    pub fn add_measure(&mut self, name: String, start_mark: String, end_mark: String) -> Result<()> {
        // The latest of each name, as performance.measure does: markers named
        // again for the next round measure that round.
        let start = self.markers.iter()
            .rfind(|m| m.name == start_mark)
            .ok_or_else(|| anyhow::anyhow!("Start marker '{}' not found", start_mark))?;

        let end = self.markers.iter()
            .rfind(|m| m.name == end_mark)
            .ok_or_else(|| anyhow::anyhow!("End marker '{}' not found", end_mark))?;

        let duration = end.timestamp - start.timestamp;
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as f64;

        debug!("Adding performance measure: {} ({}ms)", name, duration);
        self.measures.push(PerformanceMeasure {
            name,
            start_mark,
            end_mark,
            duration,
            timestamp,
        });

        Ok(())
    }

    /// Get all metrics as a summary
    pub fn get_summary(&self) -> PerformanceSummary {
        PerformanceSummary {
            core_web_vitals: self.core_web_vitals.clone(),
            navigation_timing: self.navigation_timing.clone(),
            resource_count: self.resource_timings.len(),
            total_resource_size: self.resource_timings.iter()
                .map(|r| r.transfer_size)
                .sum(),
            js_profile_count: self.js_profiles.len(),
            memory_snapshots: self.memory_snapshots.len(),
            latest_memory: self.memory_snapshots.last().cloned(),
            marker_count: self.markers.len(),
            measure_count: self.measures.len(),
        }
    }

    /// Get Core Web Vitals
    pub fn get_core_web_vitals(&self) -> &CoreWebVitals {
        &self.core_web_vitals
    }

    /// Get navigation timing
    pub fn get_navigation_timing(&self) -> Option<&NavigationTiming> {
        self.navigation_timing.as_ref()
    }

    /// Get all resource timings
    pub fn get_resource_timings(&self) -> &[ResourceTiming] {
        &self.resource_timings
    }

    /// Get resource timings by type
    pub fn get_resource_timings_by_type(&self, resource_type: &str) -> Vec<&ResourceTiming> {
        self.resource_timings.iter()
            .filter(|r| r.initiator_type == resource_type)
            .collect()
    }

    /// Get all JavaScript profiles
    pub fn get_js_profiles(&self) -> &[JavaScriptProfile] {
        &self.js_profiles
    }

    /// Get latest memory snapshot
    pub fn get_latest_memory(&self) -> Option<&MemoryMetrics> {
        self.memory_snapshots.last()
    }

    /// Get all memory snapshots
    pub fn get_memory_snapshots(&self) -> &[MemoryMetrics] {
        &self.memory_snapshots
    }

    /// Get all markers
    pub fn get_markers(&self) -> &[PerformanceMarker] {
        &self.markers
    }

    /// Get all measures
    pub fn get_measures(&self) -> &[PerformanceMeasure] {
        &self.measures
    }

    /// Generate JavaScript code to collect performance metrics
    pub fn generate_collection_script(&self) -> String {
        include_str!("../../templates/performance_collection.js").to_string()
    }
}

impl Default for PerformanceMonitor {
    fn default() -> Self {
        Self::new()
    }
}

/// Performance summary for quick overview
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PerformanceSummary {
    pub core_web_vitals: CoreWebVitals,
    pub navigation_timing: Option<NavigationTiming>,
    pub resource_count: usize,
    pub total_resource_size: u64,
    pub js_profile_count: usize,
    pub memory_snapshots: usize,
    pub latest_memory: Option<MemoryMetrics>,
    pub marker_count: usize,
    pub measure_count: usize,
}

/// Which part of a page's performance report (performance_collection.js) a
/// caller asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PerformanceView {
    CoreWebVitals,
    Memory,
    Summary,
}

/// Pick `view` out of what the collection script reported.
pub fn performance_view(metrics: &serde_json::Value, view: PerformanceView) -> serde_json::Value {
    match view {
        PerformanceView::CoreWebVitals => metrics["coreWebVitals"].clone(),
        PerformanceView::Memory => metrics["memory"].clone(),
        PerformanceView::Summary => serde_json::json!({
            "coreWebVitals": metrics["coreWebVitals"],
            "navigationTiming": metrics["navigationTiming"],
            "paintTimings": metrics["paintTimings"],
            "memory": metrics["memory"],
            "resourceCount": metrics["resourceTimings"].as_array().map_or(0, |r| r.len()),
            "longTaskCount": metrics["longTasks"].as_array().map_or(0, |t| t.len()),
            "timestamp": metrics["timestamp"],
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_measure_spans_the_latest_markers_of_its_names() {
        let mut monitor = PerformanceMonitor::new();
        monitor.add_marker("start".to_string(), None);
        monitor.add_marker("end".to_string(), None);
        std::thread::sleep(std::time::Duration::from_millis(60));
        monitor.add_marker("start".to_string(), None);
        monitor.add_marker("end".to_string(), None);
        monitor.add_measure("round".to_string(), "start".to_string(), "end".to_string()).unwrap();
        let measured = monitor.measures.last().unwrap().duration;
        assert!(measured < 50.0, "the second round's markers, not the first start to the last end: {measured} ms");
    }

    #[test]
    fn performance_views_pick_from_the_page_report() {
        let report = serde_json::json!({
            "coreWebVitals": { "lcp": 812.5, "cls": 0.01 },
            "memory": { "used_js_heap_size": 1024 },
            "navigationTiming": { "dom_content_loaded": 265 },
            "resourceTimings": [{}, {}, {}],
            "longTasks": [{}],
            "timestamp": 1,
        });
        assert_eq!(performance_view(&report, PerformanceView::CoreWebVitals)["lcp"], 812.5);
        assert_eq!(performance_view(&report, PerformanceView::Memory)["used_js_heap_size"], 1024);
        let summary = performance_view(&report, PerformanceView::Summary);
        assert_eq!(summary["resourceCount"], 3);
        assert_eq!(summary["longTaskCount"], 1);
        assert_eq!(summary["navigationTiming"]["dom_content_loaded"], 265);
    }

    #[test]
    fn test_core_web_vitals_score() {
        let mut vitals = CoreWebVitals::new();
        vitals.lcp = Some(2000.0);  // Good
        vitals.fid = Some(80.0);     // Good
        vitals.cls = Some(0.05);     // Good

        assert!(vitals.is_good());
        assert_eq!(vitals.get_score(), Some(100));
    }

    #[test]
    fn test_core_web_vitals_poor_score() {
        let mut vitals = CoreWebVitals::new();
        vitals.lcp = Some(5000.0);  // Poor
        vitals.fid = Some(400.0);    // Poor
        vitals.cls = Some(0.5);      // Poor

        assert!(!vitals.is_good());
        assert_eq!(vitals.get_score(), Some(0));
    }

    #[test]
    fn test_memory_metrics_percentage() {
        let metrics = MemoryMetrics {
            js_heap_size_limit: Some(1000),
            total_js_heap_size: Some(900),
            used_js_heap_size: Some(850),
            dom_node_count: 100,
            event_listener_count: Some(50),
            detached_node_count: Some(5),
            timestamp: 0,
        };

        assert_eq!(metrics.heap_usage_percentage(), Some(85.0));
        assert!(metrics.is_high_memory_usage());
    }

    /// What performance_collection.js sends from an engine with none of the
    /// observer-only entry types and no `performance.memory`.
    fn report_without_them() -> serde_json::Value {
        serde_json::json!({
            "coreWebVitals": { "lcp": null, "fid": null, "cls": null, "inp": null, "ttfb": 120.5, "fcp": 340.5 },
            "memory": {
                "js_heap_size_limit": null, "total_js_heap_size": null, "used_js_heap_size": null,
                "dom_node_count": 812, "event_listener_count": null, "detached_node_count": null,
                "timestamp": 1798831079868u64,
            },
        })
    }

    /// ...and from one with all of them (Chromium). INP arrives as a whole number.
    fn report_with_them() -> serde_json::Value {
        serde_json::json!({
            "coreWebVitals": { "lcp": 900.5, "fid": 12.5, "cls": 0.05, "inp": 120, "ttfb": 120.5, "fcp": 340.5 },
            "memory": {
                "js_heap_size_limit": 4294705152u64, "total_js_heap_size": 50000000, "used_js_heap_size": 30000000,
                "dom_node_count": 812, "event_listener_count": null, "detached_node_count": null,
                "timestamp": 1798831079867u64,
            },
        })
    }

    fn parse<T: serde::de::DeserializeOwned>(value: &serde_json::Value) -> T {
        serde_json::from_value(value.clone()).unwrap()
    }

    #[test]
    fn metrics_the_engine_lacks_parse_as_not_reported() {
        let report = report_without_them();
        let vitals: CoreWebVitals = parse(&report["coreWebVitals"]);
        assert_eq!(vitals, CoreWebVitals { ttfb: Some(120.5), fcp: Some(340.5), ..CoreWebVitals::new() });

        let memory: MemoryMetrics = parse(&report["memory"]);
        assert_eq!(memory, MemoryMetrics {
            js_heap_size_limit: None,
            total_js_heap_size: None,
            used_js_heap_size: None,
            dom_node_count: 812,
            event_listener_count: None,
            detached_node_count: None,
            timestamp: 1798831079868,
        });

        // A report without the keys at all, as the collection script used to
        // send for metrics it couldn't find, reads the same.
        let sparse: CoreWebVitals = parse(&serde_json::json!({ "ttfb": 120.5, "fcp": 340.5 }));
        assert_eq!(sparse, vitals);
    }

    #[test]
    fn reported_metrics_parse_as_values() {
        let report = report_with_them();
        let vitals: CoreWebVitals = parse(&report["coreWebVitals"]);
        assert_eq!(vitals, CoreWebVitals {
            lcp: Some(900.5),
            fid: Some(12.5),
            cls: Some(0.05),
            inp: Some(120.0),
            ttfb: Some(120.5),
            fcp: Some(340.5),
        });

        let memory: MemoryMetrics = parse(&report["memory"]);
        assert_eq!(memory.js_heap_size_limit, Some(4294705152));
        assert_eq!(memory.total_js_heap_size, Some(50000000));
        assert_eq!(memory.used_js_heap_size, Some(30000000));
        assert_eq!(memory.dom_node_count, 812);
        assert_eq!(memory.event_listener_count, None);
    }

    #[test]
    fn metrics_not_reported_print_as_not_reported_rather_than_zero() {
        let report = report_without_them();
        let vitals: CoreWebVitals = parse(&report["coreWebVitals"]);
        assert_eq!(
            vitals.to_string(),
            "LCP not reported, FID not reported, CLS not reported, INP not reported, TTFB 120.5 ms, FCP 340.5 ms"
        );
        let memory: MemoryMetrics = parse(&report["memory"]);
        assert_eq!(
            memory.to_string(),
            "heap used not reported, 812 DOM nodes, event listeners not reported, detached nodes not reported"
        );
    }

    #[test]
    fn reported_metrics_print_their_values() {
        let report = report_with_them();
        let vitals: CoreWebVitals = parse(&report["coreWebVitals"]);
        assert_eq!(
            vitals.to_string(),
            "LCP 900.5 ms, FID 12.5 ms, CLS 0.050, INP 120.0 ms, TTFB 120.5 ms, FCP 340.5 ms"
        );
        let memory = MemoryMetrics {
            event_listener_count: Some(120),
            detached_node_count: Some(5),
            ..parse(&report["memory"])
        };
        assert_eq!(memory.to_string(), "heap used 28 MB, 812 DOM nodes, event listeners 120, detached nodes 5");
    }

    #[test]
    fn a_heap_that_isnt_reported_has_no_usage_and_is_never_high() {
        let memory: MemoryMetrics = parse(&report_without_them()["memory"]);
        assert_eq!(memory.heap_usage_percentage(), None);
        assert!(!memory.is_high_memory_usage());

        let no_limit = MemoryMetrics { used_js_heap_size: Some(850), js_heap_size_limit: Some(0), ..memory };
        assert_eq!(no_limit.heap_usage_percentage(), None);
    }

    #[test]
    fn a_score_needs_a_reported_metric() {
        assert_eq!(CoreWebVitals::new().get_score(), None);
        // TTFB and FCP alone aren't scored.
        let vitals: CoreWebVitals = parse(&report_without_them()["coreWebVitals"]);
        assert_eq!(vitals.get_score(), None);
        assert_eq!(CoreWebVitals { lcp: Some(3000.0), ..vitals }.get_score(), Some(50));
    }

    #[test]
    fn a_summary_carries_what_isnt_reported_as_null() {
        let report = report_without_them();
        let mut monitor = PerformanceMonitor::new();
        monitor.update_core_web_vitals(parse(&report["coreWebVitals"]));
        monitor.add_memory_snapshot(parse(&report["memory"]));

        let summary = serde_json::to_value(monitor.get_summary()).unwrap();
        assert!(summary["core_web_vitals"]["lcp"].is_null());
        assert!(summary["core_web_vitals"]["cls"].is_null());
        assert_eq!(summary["core_web_vitals"]["fcp"], 340.5);
        assert!(summary["latest_memory"]["used_js_heap_size"].is_null());
        assert!(summary["latest_memory"]["event_listener_count"].is_null());
        assert_eq!(summary["latest_memory"]["dom_node_count"], 812);
    }

    #[test]
    fn views_pass_a_metric_the_engine_lacks_through_as_null() {
        let report = report_without_them();
        let vitals = performance_view(&report, PerformanceView::CoreWebVitals);
        for metric in ["lcp", "fid", "cls", "inp"] {
            assert!(vitals[metric].is_null(), "{metric} should be null");
        }
        assert_eq!(vitals["ttfb"], 120.5);
        let memory = performance_view(&report, PerformanceView::Memory);
        assert!(memory["used_js_heap_size"].is_null());
        assert!(memory["event_listener_count"].is_null());
        let summary = performance_view(&report, PerformanceView::Summary);
        assert!(summary["coreWebVitals"]["inp"].is_null());
        assert!(summary["memory"]["js_heap_size_limit"].is_null());
    }

    /// content_init.js keeps the observer-only vitals and the collection
    /// script only reads them: a rename on one side alone would turn LCP, CLS
    /// and INP null on every page, silently.
    #[test]
    fn the_collection_script_reads_the_vitals_every_page_keeps() {
        let content_init = include_str!("../templates/content_init.js");
        assert!(content_init.contains("defineProperty(window, '__tinkerVitals'"));
        let collection = PerformanceMonitor::new().generate_collection_script();
        assert!(collection.contains("window.__tinkerVitals"));
    }

    /// Observers are handed their entries a task late, so without the flush a
    /// read soon after load reports an LCP the engine already has as null, the
    /// same as an engine without LCP. The collection script guards the call,
    /// so losing it on either side would go unnoticed.
    #[test]
    fn the_collection_script_flushes_the_observers_before_reading_the_vitals() {
        let content_init = include_str!("../templates/content_init.js");
        assert!(content_init.contains("defineProperty(vitals, 'flush'"));
        assert!(content_init.contains(".takeRecords()"));
        let collection = PerformanceMonitor::new().generate_collection_script();
        let flush = collection.find("observed.flush()").expect("the collection script flushes");
        for metric in ["lcp", "fid", "cls", "inp"] {
            let read = collection.find(&format!("observed.{metric}")).expect("the collection script reads it");
            assert!(flush < read, "{metric} is read before the flush");
        }
    }

    #[test]
    fn test_performance_monitor() {
        let mut monitor = PerformanceMonitor::new();

        assert!(!monitor.is_monitoring());

        monitor.start_monitoring();
        assert!(monitor.is_monitoring());

        monitor.add_marker("start".to_string(), None);
        std::thread::sleep(std::time::Duration::from_millis(10));
        monitor.add_marker("end".to_string(), None);

        let result = monitor.add_measure(
            "test_measure".to_string(),
            "start".to_string(),
            "end".to_string()
        );

        assert!(result.is_ok());
        assert_eq!(monitor.get_measures().len(), 1);
    }

    #[test]
    fn test_js_profiling() {
        let mut monitor = PerformanceMonitor::new();

        let profile_id = monitor.start_js_profile("test.js".to_string());
        assert!(monitor.active_profile.is_some());

        std::thread::sleep(std::time::Duration::from_millis(10));

        let profile = monitor.stop_js_profile();
        assert!(profile.is_some());
        assert!(profile.unwrap().duration > 0.0);
        assert_eq!(monitor.get_js_profiles().len(), 1);
    }
}
