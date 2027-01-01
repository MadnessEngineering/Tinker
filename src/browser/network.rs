//! Network request/response monitoring and analysis

use serde::{Serialize, Deserialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{debug, info};
use anyhow::Result;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkRequest {
    /// Unique request ID
    pub id: String,
    /// Request method (GET, POST, etc.)
    pub method: String,
    /// Request URL
    pub url: String,
    /// Request headers
    pub headers: HashMap<String, String>,
    /// Request body (base64 encoded if binary)
    pub body: Option<String>,
    /// Request timestamp
    pub timestamp: u64,
    /// Request initiator (script, document, etc.)
    pub initiator: String,
    /// Resource type (document, stylesheet, script, xhr, etc.)
    pub resource_type: String,
    /// Whether request was blocked
    pub blocked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkResponse {
    /// Request ID this response belongs to
    pub request_id: String,
    /// Response status code
    pub status_code: u16,
    /// Response status text
    pub status_text: String,
    /// Response headers
    pub headers: HashMap<String, String>,
    /// Response body (base64 encoded if binary)
    pub body: Option<String>,
    /// Response timestamp
    pub timestamp: u64,
    /// Response size in bytes
    pub size: u64,
    /// Whether response was from cache
    pub from_cache: bool,
    /// MIME type
    pub mime_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkEvent {
    /// Event type
    pub event_type: NetworkEventType,
    /// Request information
    pub request: Option<NetworkRequest>,
    /// Response information
    pub response: Option<NetworkResponse>,
    /// Timing information
    pub timing: Option<NetworkTiming>,
    /// Error information
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum NetworkEventType {
    RequestStarted,
    RequestBlocked,
    ResponseReceived,
    ResponseFinished,
    RequestFailed,
    LoadingFinished,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkTiming {
    /// DNS lookup time in milliseconds
    pub dns_lookup: Option<f64>,
    /// Connection time in milliseconds
    pub connect: Option<f64>,
    /// SSL handshake time in milliseconds
    pub ssl: Option<f64>,
    /// Time to first byte in milliseconds
    pub ttfb: Option<f64>,
    /// Download time in milliseconds
    pub download: Option<f64>,
    /// Total request time in milliseconds
    pub total: f64,
}

/// Conditions a request must all meet. With filters added, the monitor keeps only the requests
/// that meet every condition of at least one of them. URL, method and resource type are checked
/// when a request starts, status and failure when it ends, and a request that ends outside every
/// filter is dropped from the monitor then. A request that fails has no status, so a status bound
/// drops it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
// A client names only the conditions it wants, and the engine drops a filter that fails to parse
// without a word.
#[serde(default)]
pub struct NetworkFilter {
    /// Filter by URL pattern
    pub url_pattern: Option<String>,
    /// Filter by method
    pub method: Option<String>,
    /// Filter by resource type
    pub resource_type: Option<String>,
    /// Lowest status kept, inclusive
    pub status_code_min: Option<u16>,
    /// Highest status kept, inclusive
    pub status_code_max: Option<u16>,
    /// Only include requests that failed without a response (network error, CORS, aborted); an
    /// error status is still a response
    pub failed_only: bool,
}

/// How a request ended, for the conditions checked then.
#[derive(Debug, Clone, Copy)]
enum Outcome {
    Answered(u16),
    Failed,
}

impl NetworkFilter {
    /// The conditions known when a request starts.
    fn matches_request(&self, request: &NetworkRequest) -> bool {
        self.url_pattern.as_ref().is_none_or(|pattern| request.url.contains(pattern.as_str()))
            && self.method.as_ref().is_none_or(|method| request.method.eq_ignore_ascii_case(method))
            && self.resource_type.as_ref().is_none_or(|kind| request.resource_type.eq_ignore_ascii_case(kind))
    }

    /// The conditions known only when it ends.
    fn matches_outcome(&self, outcome: Outcome) -> bool {
        match outcome {
            Outcome::Answered(status) => {
                !self.failed_only
                    && self.status_code_min.is_none_or(|min| status >= min)
                    && self.status_code_max.is_none_or(|max| status <= max)
            }
            Outcome::Failed => self.status_code_min.is_none() && self.status_code_max.is_none(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkStats {
    /// Total number of requests
    pub total_requests: u32,
    /// Total number of failed requests
    pub failed_requests: u32,
    /// Total bytes transferred
    pub total_bytes: u64,
    /// Average response time in milliseconds
    pub avg_response_time: f64,
    /// Fastest response time in milliseconds
    pub fastest_response: f64,
    /// Slowest response time in milliseconds
    pub slowest_response: f64,
    /// Requests by resource type
    pub by_resource_type: HashMap<String, u32>,
    /// Requests by status code
    pub by_status_code: HashMap<u16, u32>,
    /// Top domains by request count
    pub top_domains: Vec<(String, u32)>,
}

pub struct NetworkMonitor {
    /// Active network requests
    requests: HashMap<String, NetworkRequest>,
    /// Completed network transactions
    completed: Vec<NetworkEvent>,
    /// Network statistics
    stats: NetworkStats,
    /// Responses counted in the response-time figures
    timed_responses: u32,
    /// Request filters
    filters: Vec<NetworkFilter>,
    /// Whether monitoring is enabled
    enabled: bool,
    /// Maximum number of completed requests to keep
    max_history: usize,
}

impl NetworkMonitor {
    pub fn new() -> Self {
        Self {
            requests: HashMap::new(),
            completed: Vec::new(),
            stats: NetworkStats::default(),
            timed_responses: 0,
            filters: Vec::new(),
            enabled: true,
            max_history: 1000,
        }
    }

    /// Start monitoring network requests
    pub fn start_monitoring(&mut self) {
        info!("🌐 Starting network monitoring");
        self.enabled = true;
        self.requests.clear();
        self.completed.clear();
        self.stats = NetworkStats::default();
        self.timed_responses = 0;
    }

    /// Stop monitoring network requests
    pub fn stop_monitoring(&mut self) {
        info!("🛑 Stopping network monitoring");
        self.enabled = false;
    }

    /// Record a new network request
    pub fn record_request(&mut self, request: NetworkRequest) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }

        debug!("📤 Recording network request {}", request.id);

        // Apply filters
        if self.should_record(&request) {
            self.stats.total_requests += 1;
            let event = NetworkEvent {
                event_type: NetworkEventType::RequestStarted,
                request: Some(request.clone()),
                response: None,
                timing: None,
                error: None,
            };
            
            self.requests.insert(request.id.clone(), request);
            self.add_event(event);
        }

        Ok(())
    }

    /// Record a network response
    pub fn record_response(&mut self, response: NetworkResponse) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }

        debug!("📥 Recording network response for {}", response.request_id);

        let outcome = Outcome::Answered(response.status_code);
        if let Some(request) = self.end_request(&response.request_id, outcome) {
            let timing = Self::calculate_timing(request.timestamp, response.timestamp);
            self.update_stats(&request, &response, &timing);
            self.add_event(NetworkEvent {
                event_type: NetworkEventType::ResponseReceived,
                request: Some(request),
                response: Some(response),
                timing: Some(timing),
                error: None,
            });
        }

        Ok(())
    }

    /// Record a failed network request
    pub fn record_failure(&mut self, request_id: &str, error: &str) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }

        debug!("❌ Recording network failure for {}", request_id);

        if let Some(request) = self.end_request(request_id, Outcome::Failed) {
            // A failure comes without a timestamp; it is stamped on arrival, as the engine stamps
            // requests and responses.
            let timing = Self::calculate_timing(request.timestamp, now_millis());
            self.stats.failed_requests += 1;
            self.add_event(NetworkEvent {
                event_type: NetworkEventType::RequestFailed,
                request: Some(request),
                response: None,
                timing: Some(timing),
                error: Some(error.to_string()),
            });
        }

        Ok(())
    }

    /// Add a network filter
    pub fn add_filter(&mut self, filter: NetworkFilter) {
        self.filters.push(filter);
        debug!("🔍 Added a network filter ({} in all)", self.filters.len());
    }

    /// Clear all network filters
    pub fn clear_filters(&mut self) {
        debug!("🧹 Clearing all network filters");
        self.filters.clear();
    }

    /// Get network statistics
    pub fn get_stats(&self) -> &NetworkStats {
        &self.stats
    }

    /// Get recent network events
    pub fn get_recent_events(&self, limit: Option<usize>) -> Vec<&NetworkEvent> {
        let limit = limit.unwrap_or(50);
        self.completed.iter().rev().take(limit).collect()
    }

    /// Get events matching a filter
    pub fn get_filtered_events(&self, filter: &NetworkFilter) -> Vec<&NetworkEvent> {
        self.completed.iter()
            .filter(|event| self.event_matches_filter(event, filter))
            .collect()
    }

    /// Export network data as HAR (HTTP Archive) format: HAR 1.2, with an entry for each request
    /// that got a response or failed.
    pub fn export_har(&self) -> Result<String> {
        // Events come in the order requests ended; HAR readers prefer the order they started.
        let mut events: Vec<&NetworkEvent> = self.completed.iter().collect();
        events.sort_by_key(|event| event.request.as_ref().map_or(0, |request| request.timestamp));
        let har = json!({
            "log": {
                "version": "1.2",
                "creator": {
                    "name": "Tinker",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "entries": events.into_iter().filter_map(har_entry).collect::<Vec<_>>()
            }
        });

        Ok(serde_json::to_string_pretty(&har)?)
    }


    fn should_record(&self, request: &NetworkRequest) -> bool {
        self.filters.is_empty() || self.filters.iter().any(|filter| filter.matches_request(request))
    }

    /// Whether to keep `request`, now that it ended with `outcome`.
    fn should_keep(&self, request: &NetworkRequest, outcome: Outcome) -> bool {
        self.filters.is_empty()
            || self.filters.iter().any(|filter| {
                filter.matches_request(request) && filter.matches_outcome(outcome)
            })
    }

    /// Take request `id` off the active ones as it ends with `outcome`, and return it if it's
    /// kept. One that isn't leaves the monitor.
    fn end_request(&mut self, id: &str, outcome: Outcome) -> Option<NetworkRequest> {
        let request = self.requests.remove(id)?;
        if self.should_keep(&request, outcome) {
            return Some(request);
        }
        debug!("Network request {} ended outside every filter; dropped", id);
        self.completed.retain(|event| event.request.as_ref().map(|request| request.id.as_str()) != Some(id));
        // It was counted when it started.
        self.stats.total_requests = self.stats.total_requests.saturating_sub(1);
        None
    }

    fn event_matches_filter(&self, event: &NetworkEvent, filter: &NetworkFilter) -> bool {
        // Implementation for filtering events
        if let Some(request) = &event.request {
            return self.should_record(request);
        }
        true
    }

    fn calculate_timing(started: u64, ended: u64) -> NetworkTiming {
        NetworkTiming {
            dns_lookup: None,  // Would need browser API access
            connect: None,     // Would need browser API access
            ssl: None,         // Would need browser API access
            ttfb: None,        // Would need browser API access
            download: None,    // Would need browser API access
            // The system clock can step back between the two stamps.
            total: ended.saturating_sub(started) as f64,
        }
    }

    fn update_stats(&mut self, request: &NetworkRequest, response: &NetworkResponse, timing: &NetworkTiming) {
        self.stats.total_bytes += response.size;

        let response_time = timing.total;
        self.timed_responses += 1;
        if self.timed_responses == 1 {
            self.stats.avg_response_time = response_time;
            self.stats.fastest_response = response_time;
            self.stats.slowest_response = response_time;
        } else {
            self.stats.avg_response_time =
                (self.stats.avg_response_time * (self.timed_responses - 1) as f64 + response_time)
                / self.timed_responses as f64;

            if response_time < self.stats.fastest_response {
                self.stats.fastest_response = response_time;
            }
            if response_time > self.stats.slowest_response {
                self.stats.slowest_response = response_time;
            }
        }

        // Update resource type counts
        *self.stats.by_resource_type.entry(request.resource_type.clone()).or_insert(0) += 1;
        
        // Update status code counts
        *self.stats.by_status_code.entry(response.status_code).or_insert(0) += 1;

        // Update domain stats
        if let Ok(url) = url::Url::parse(&request.url) {
            if let Some(domain) = url.host_str() {
                let entry = self.stats.top_domains.iter_mut()
                    .find(|(d, _)| d == domain);
                
                if let Some((_, count)) = entry {
                    *count += 1;
                } else {
                    self.stats.top_domains.push((domain.to_string(), 1));
                }
                
                // Keep only top 10 domains
                self.stats.top_domains.sort_by(|a, b| b.1.cmp(&a.1));
                self.stats.top_domains.truncate(10);
            }
        }
    }

    fn add_event(&mut self, event: NetworkEvent) {
        self.completed.push(event);
        
        // Maintain history limit
        if self.completed.len() > self.max_history {
            self.completed.remove(0);
        }
    }
}

fn now_millis() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

/// The HAR 1.2 entry for a request that got a response or failed; None for an event from before
/// its request ended.
fn har_entry(event: &NetworkEvent) -> Option<Value> {
    let request = event.request.as_ref()?;
    let response = match event.event_type {
        NetworkEventType::ResponseReceived => har_response(event.response.as_ref()?),
        NetworkEventType::RequestFailed => har_failure(event.error.as_deref().unwrap_or_default()),
        NetworkEventType::RequestStarted
        | NetworkEventType::RequestBlocked
        | NetworkEventType::ResponseFinished
        | NetworkEventType::LoadingFinished => return None,
    };
    let time = event.timing.as_ref().map_or(0.0, |timing| timing.total);
    Some(json!({
        "startedDateTime": har_date_time(request.timestamp),
        "time": time,
        "request": har_request(request),
        "response": response,
        "cache": {},
        // The page reports only when a request starts and ends, so the whole span counts as
        // waiting: HAR wants time to be the sum of the timings, and send, wait and receive can't
        // be -1.
        "timings": {
            "blocked": -1,
            "dns": -1,
            "connect": -1,
            "ssl": -1,
            "send": 0,
            "wait": time,
            "receive": 0
        }
    }))
}

/// The page reports no cookies, body, headers or HTTP version, so HAR gets them empty or -1.
fn har_request(request: &NetworkRequest) -> Value {
    let (url, query_string) = match url::Url::parse(&request.url) {
        Ok(mut url) => {
            // HAR's url leaves out the fragment.
            url.set_fragment(None);
            let query: Vec<Value> =
                url.query_pairs().map(|(name, value)| json!({ "name": name, "value": value })).collect();
            (url.to_string(), query)
        }
        Err(_) => (request.url.clone(), Vec::new()),
    };
    json!({
        "method": request.method,
        "url": url,
        "httpVersion": "",
        "cookies": [],
        "headers": har_headers(&request.headers),
        "queryString": query_string,
        "headersSize": -1,
        "bodySize": -1
    })
}

fn har_response(response: &NetworkResponse) -> Value {
    json!({
        "status": response.status_code,
        "statusText": response.status_text,
        "httpVersion": "",
        "cookies": [],
        "headers": har_headers(&response.headers),
        "content": {
            "size": response.size,
            "mimeType": response.mime_type
        },
        // fetch and XHR follow redirects without showing them to the page.
        "redirectURL": "",
        "headersSize": -1,
        "bodySize": response.size
    })
}

/// The response a failed request never got, as Chrome writes it: status 0 and the failure in
/// `_error`.
fn har_failure(error: &str) -> Value {
    json!({
        "status": 0,
        "statusText": "",
        "httpVersion": "",
        "cookies": [],
        "headers": [],
        "content": {
            "size": 0,
            "mimeType": ""
        },
        "redirectURL": "",
        "headersSize": -1,
        "bodySize": -1,
        "_error": error
    })
}

/// Headers as HAR lists them, sorted by name because a map's order changes from run to run.
fn har_headers(headers: &HashMap<String, String>) -> Vec<Value> {
    let mut pairs: Vec<_> = headers.iter().collect();
    pairs.sort();
    pairs.into_iter().map(|(name, value)| json!({ "name": name, "value": value })).collect()
}

/// Epoch milliseconds in the ISO 8601 form HAR wants.
fn har_date_time(millis: u64) -> String {
    i64::try_from(millis)
        .ok()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

impl Default for NetworkStats {
    fn default() -> Self {
        Self {
            total_requests: 0,
            failed_requests: 0,
            total_bytes: 0,
            avg_response_time: 0.0,
            fastest_response: 0.0,
            slowest_response: 0.0,
            by_resource_type: HashMap::new(),
            by_status_code: HashMap::new(),
            top_domains: Vec::new(),
        }
    }
}

impl Default for NetworkMonitor {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_filter_matches_method_and_kind_in_any_case() {
        let filter = NetworkFilter { method: Some("get".to_string()), resource_type: Some("FETCH".to_string()), ..NetworkFilter::default() };
        assert!(filter.matches_request(&request("1", URL, 0)), "pages report GET and fetch; a filter may say get or FETCH");
        let post = NetworkFilter { method: Some("post".to_string()), ..NetworkFilter::default() };
        assert!(!post.matches_request(&request("2", URL, 0)));
    }

    #[test]
    fn test_network_monitor_creation() {
        let monitor = NetworkMonitor::new();
        assert!(monitor.enabled);
        assert_eq!(monitor.stats.total_requests, 0);
    }

    #[test]
    fn test_request_recording() {
        let mut monitor = NetworkMonitor::new();
        let request = NetworkRequest {
            id: "test_123".to_string(),
            method: "GET".to_string(),
            url: "https://example.com".to_string(),
            headers: HashMap::new(),
            body: None,
            timestamp: 1234567890,
            initiator: "fetch".to_string(),
            resource_type: "xhr".to_string(),
            blocked: false,
        };

        monitor.record_request(request).unwrap();
        assert_eq!(monitor.stats.total_requests, 1);
        assert_eq!(monitor.requests.len(), 1);
    }

    /// 2027-01-01T00:00:00Z in epoch milliseconds.
    const NEW_YEAR: u64 = 1_798_761_600_000;
    const URL: &str = "https://example.com/api/items";

    fn request(id: &str, url: &str, timestamp: u64) -> NetworkRequest {
        NetworkRequest {
            id: id.to_string(),
            method: "GET".to_string(),
            url: url.to_string(),
            headers: HashMap::new(),
            body: None,
            timestamp,
            initiator: "fetch".to_string(),
            resource_type: "fetch".to_string(),
            blocked: false,
        }
    }

    fn response(id: &str, status: u16, timestamp: u64) -> NetworkResponse {
        NetworkResponse {
            request_id: id.to_string(),
            status_code: status,
            status_text: String::new(),
            headers: HashMap::new(),
            body: None,
            timestamp,
            size: 100,
            from_cache: false,
            mime_type: "application/json".to_string(),
        }
    }

    fn filtered(filter: Value) -> NetworkMonitor {
        let mut monitor = NetworkMonitor::new();
        monitor.add_filter(serde_json::from_value(filter).unwrap());
        monitor
    }

    /// The requests the monitor holds events for, in the order they started.
    fn kept(monitor: &NetworkMonitor) -> Vec<&str> {
        let mut ids = Vec::new();
        for event in &monitor.completed {
            let id = event.request.as_ref().unwrap().id.as_str();
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        ids
    }

    fn har_entries(monitor: &NetworkMonitor) -> Vec<Value> {
        let har: Value = serde_json::from_str(&monitor.export_har().unwrap()).unwrap();
        har["log"]["entries"].as_array().expect("entries is an array").clone()
    }

    /// Every field HAR 1.2 requires of an entry, with the type it requires.
    fn assert_har_entry(entry: &Value) {
        let started = entry["startedDateTime"].as_str().expect("startedDateTime is a string");
        assert!(chrono::DateTime::parse_from_rfc3339(started).is_ok(), "ISO 8601: {started}");
        let time = entry["time"].as_f64().expect("time is a number");

        let request = &entry["request"];
        for key in ["method", "url", "httpVersion"] {
            assert!(request[key].is_string(), "request.{key} is a string");
        }
        for key in ["cookies", "headers", "queryString"] {
            assert!(request[key].is_array(), "request.{key} is an array");
        }
        for key in ["headersSize", "bodySize"] {
            assert!(request[key].is_i64(), "request.{key} is an integer");
        }

        let response = &entry["response"];
        assert!(response["status"].is_u64(), "response.status is an integer");
        for key in ["statusText", "httpVersion", "redirectURL"] {
            assert!(response[key].is_string(), "response.{key} is a string");
        }
        for key in ["cookies", "headers"] {
            assert!(response[key].is_array(), "response.{key} is an array");
        }
        for key in ["headersSize", "bodySize"] {
            assert!(response[key].is_i64(), "response.{key} is an integer");
        }
        assert!(response["content"]["size"].is_i64(), "response.content.size is an integer");
        assert!(response["content"]["mimeType"].is_string(), "response.content.mimeType is a string");

        assert!(entry["cache"].is_object(), "cache is an object");

        let timings = &entry["timings"];
        let number = |key: &str| timings[key].as_f64().unwrap_or_else(|| panic!("timings.{key} is a number"));
        let mut sum = 0.0;
        for key in ["send", "wait", "receive"] {
            assert!(number(key) >= 0.0, "timings.{key} is never negative");
            sum += number(key);
        }
        // -1 says one doesn't apply; ssl is already counted in connect.
        for key in ["blocked", "dns", "connect", "ssl"] {
            assert!(number(key) >= -1.0, "timings.{key} is -1 or more");
        }
        for key in ["blocked", "dns", "connect"] {
            sum += number(key).max(0.0);
        }
        assert_eq!(time, sum, "time is the sum of the timings that apply");
    }

    #[test]
    fn a_filter_without_failed_only_parses() {
        let filter: NetworkFilter =
            serde_json::from_value(json!({ "url_pattern": "api", "method": "GET" })).unwrap();
        assert_eq!(filter.url_pattern.as_deref(), Some("api"));
        assert_eq!(filter.method.as_deref(), Some("GET"));
        assert!(!filter.failed_only);
        assert_eq!((filter.status_code_min, filter.status_code_max), (None, None));
        assert!(serde_json::from_value::<NetworkFilter>(json!({})).is_ok(), "an empty one too");
    }

    #[test]
    fn a_status_range_keeps_only_the_requests_answered_inside_it() {
        let mut monitor = filtered(json!({ "status_code_min": 400, "status_code_max": 499 }));
        for (id, status, took) in [("ok", 200, 10), ("missing", 404, 50), ("broken", 500, 90)] {
            monitor.record_request(request(id, URL, NEW_YEAR)).unwrap();
            monitor.record_response(response(id, status, NEW_YEAR + took)).unwrap();
        }
        monitor.record_request(request("offline", URL, NEW_YEAR)).unwrap();
        monitor.record_failure("offline", "TypeError: Load failed").unwrap();

        assert_eq!(kept(&monitor), ["missing"]);
        assert_eq!(monitor.completed.len(), 2, "its start and its response");
        let stats = monitor.get_stats();
        assert_eq!(stats.total_requests, 1);
        assert_eq!(stats.failed_requests, 0, "a failure has no status to be in range");
        assert_eq!(stats.total_bytes, 100);
        assert_eq!(stats.by_status_code, HashMap::from([(404, 1)]));
        assert_eq!(stats.by_resource_type, HashMap::from([("fetch".to_string(), 1)]));
        assert_eq!(
            (stats.avg_response_time, stats.fastest_response, stats.slowest_response),
            (50.0, 50.0, 50.0)
        );
        assert!(monitor.requests.is_empty(), "ended requests are no longer active");
    }

    #[test]
    fn a_request_counts_while_in_flight_and_leaves_when_it_ends_outside_the_filter() {
        let mut monitor = filtered(json!({ "status_code_min": 400 }));
        monitor.record_request(request("ok", URL, NEW_YEAR)).unwrap();
        assert_eq!(kept(&monitor), ["ok"], "its status isn't known yet");
        assert_eq!(monitor.get_stats().total_requests, 1);

        monitor.record_response(response("ok", 200, NEW_YEAR + 10)).unwrap();
        assert!(kept(&monitor).is_empty());
        assert_eq!(monitor.get_stats().total_requests, 0);
        assert!(monitor.get_stats().by_status_code.is_empty());
    }

    #[test]
    fn failed_only_keeps_the_failures_and_drops_every_answered_request() {
        let mut monitor = filtered(json!({ "failed_only": true }));
        monitor.record_request(request("ok", URL, NEW_YEAR)).unwrap();
        monitor.record_response(response("ok", 200, NEW_YEAR + 10)).unwrap();
        monitor.record_request(request("missing", URL, NEW_YEAR)).unwrap();
        monitor.record_response(response("missing", 404, NEW_YEAR + 10)).unwrap();
        monitor.record_request(request("offline", URL, NEW_YEAR)).unwrap();
        monitor.record_failure("offline", "TypeError: Load failed").unwrap();

        assert_eq!(kept(&monitor), ["offline"], "an error status is still an answer");
        let stats = monitor.get_stats();
        assert_eq!((stats.total_requests, stats.failed_requests, stats.total_bytes), (1, 1, 0));
        assert!(stats.by_status_code.is_empty());
        assert!(stats.by_resource_type.is_empty());
        assert!(stats.top_domains.is_empty());
    }

    #[test]
    fn a_request_is_kept_only_when_one_filter_takes_it_whole() {
        let mut monitor = filtered(json!({ "url_pattern": "/api/", "failed_only": true }));
        monitor.add_filter(serde_json::from_value(json!({ "url_pattern": "/static/" })).unwrap());
        let calls = [
            ("api-answered", "https://example.com/api/items", Some(200)),
            ("api-failed", "https://example.com/api/items", None),
            ("static", "https://example.com/static/app.js", Some(200)),
            ("other", "https://example.com/other", Some(200)),
        ];
        for (id, url, status) in calls {
            monitor.record_request(request(id, url, NEW_YEAR)).unwrap();
            match status {
                Some(status) => monitor.record_response(response(id, status, NEW_YEAR + 10)).unwrap(),
                None => monitor.record_failure(id, "TypeError: Load failed").unwrap(),
            }
        }

        // The answered API call meets the first filter's URL and the second one's outcome, but
        // neither filter whole.
        assert_eq!(kept(&monitor), ["api-failed", "static"]);
        assert_eq!(monitor.get_stats().total_requests, 2);
    }

    #[test]
    fn response_times_average_over_the_kept_responses() {
        let mut monitor = NetworkMonitor::new();
        monitor.record_request(request("fast", URL, NEW_YEAR)).unwrap();
        monitor.record_request(request("slow", URL, NEW_YEAR)).unwrap();
        monitor.record_request(request("offline", URL, NEW_YEAR)).unwrap();
        monitor.record_failure("offline", "TypeError: Load failed").unwrap();
        monitor.record_response(response("fast", 200, NEW_YEAR + 100)).unwrap();
        monitor.record_response(response("slow", 200, NEW_YEAR + 300)).unwrap();

        let stats = monitor.get_stats();
        assert_eq!(
            (stats.avg_response_time, stats.fastest_response, stats.slowest_response),
            (200.0, 100.0, 300.0),
            "requests in flight together and a failure are not responses"
        );
        assert_eq!((stats.total_requests, stats.failed_requests), (3, 1));

        monitor.start_monitoring();
        monitor.record_request(request("again", URL, NEW_YEAR)).unwrap();
        monitor.record_response(response("again", 200, NEW_YEAR + 40)).unwrap();
        assert_eq!(monitor.get_stats().avg_response_time, 40.0, "starting over starts the average over");
    }

    #[test]
    fn a_response_stamped_before_its_request_took_no_time() {
        let mut monitor = NetworkMonitor::new();
        monitor.record_request(request("a", URL, NEW_YEAR + 50)).unwrap();
        // The system clock stepped back between the two.
        monitor.record_response(response("a", 200, NEW_YEAR)).unwrap();
        assert_eq!(monitor.get_stats().avg_response_time, 0.0);
    }

    #[test]
    fn the_har_export_has_every_field_har_1_2_requires_with_its_type() {
        let mut monitor = NetworkMonitor::new();
        monitor.record_request(request("answered", URL, NEW_YEAR)).unwrap();
        let mut answered = response("answered", 200, NEW_YEAR + 120);
        answered.headers.insert("x-served-by".to_string(), "edge".to_string());
        monitor.record_response(answered).unwrap();
        monitor.record_request(request("offline", URL, NEW_YEAR + 500)).unwrap();
        monitor.record_failure("offline", "TypeError: Load failed").unwrap();
        monitor.record_request(request("in-flight", URL, NEW_YEAR + 600)).unwrap();

        let har: Value = serde_json::from_str(&monitor.export_har().unwrap()).unwrap();
        let log = &har["log"];
        assert_eq!(log["version"], "1.2");
        assert_eq!(log["creator"]["name"], "Tinker");
        assert_eq!(log["creator"]["version"], env!("CARGO_PKG_VERSION"));
        let entries = log["entries"].as_array().expect("entries is an array");
        assert_eq!(entries.len(), 2, "a request still in flight has no entry");
        for entry in entries {
            assert_har_entry(entry);
        }

        let answered = &entries[0];
        assert_eq!(answered["startedDateTime"], "2027-01-01T00:00:00.000Z");
        assert_eq!(answered["time"], 120.0);
        assert_eq!(answered["timings"]["wait"], 120.0);
        assert_eq!(answered["request"]["method"], "GET");
        assert_eq!(answered["request"]["queryString"], json!([]));
        assert_eq!(answered["response"]["status"], 200);
        assert_eq!(answered["response"]["headers"], json!([{ "name": "x-served-by", "value": "edge" }]));
        assert_eq!(answered["response"]["content"], json!({ "size": 100, "mimeType": "application/json" }));
        assert_eq!(answered["response"]["bodySize"], 100);
    }

    #[test]
    fn a_failed_request_is_exported_with_status_0_and_its_error() {
        let mut monitor = NetworkMonitor::new();
        monitor.record_request(request("offline", URL, NEW_YEAR)).unwrap();
        monitor.record_failure("offline", "TypeError: Load failed").unwrap();

        let entries = har_entries(&monitor);
        assert_eq!(entries.len(), 1);
        assert_har_entry(&entries[0]);
        assert_eq!(entries[0]["response"]["status"], 0);
        assert_eq!(entries[0]["response"]["_error"], "TypeError: Load failed");
    }

    #[test]
    fn a_urls_query_becomes_the_entrys_query_string() {
        let mut monitor = NetworkMonitor::new();
        let url = "https://example.com/search?q=tinker%20browser&page=2&raw#results";
        monitor.record_request(request("search", url, NEW_YEAR)).unwrap();
        monitor.record_response(response("search", 200, NEW_YEAR + 30)).unwrap();

        let entries = har_entries(&monitor);
        let sent = &entries[0]["request"];
        assert_eq!(
            sent["queryString"],
            json!([
                { "name": "q", "value": "tinker browser" },
                { "name": "page", "value": "2" },
                { "name": "raw", "value": "" }
            ])
        );
        assert_eq!(
            sent["url"],
            "https://example.com/search?q=tinker%20browser&page=2&raw",
            "HAR's url leaves out the fragment"
        );
    }

    #[test]
    fn har_entries_come_in_the_order_their_requests_started() {
        let mut monitor = NetworkMonitor::new();
        monitor.record_request(request("slow", "https://example.com/slow", NEW_YEAR)).unwrap();
        monitor.record_request(request("fast", "https://example.com/fast", NEW_YEAR + 10)).unwrap();
        monitor.record_response(response("fast", 200, NEW_YEAR + 20)).unwrap();
        monitor.record_response(response("slow", 200, NEW_YEAR + 900)).unwrap();

        let urls: Vec<Value> =
            har_entries(&monitor).iter().map(|entry| entry["request"]["url"].clone()).collect();
        assert_eq!(urls, [json!("https://example.com/slow"), json!("https://example.com/fast")]);
    }
}