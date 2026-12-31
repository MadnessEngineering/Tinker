//! Turning page data into keys that compare across users and runs, and
//! keeping secrets out of what a run writes: URLs without query values, API
//! paths with their ids collapsed, names and messages with the numbers taken
//! out.

use std::sync::LazyLock;

use regex::Regex;

/// A URL as a run records it: scheme, host and port, path, and the query's
/// keys sorted (`?a&b`), with every query value, the fragment and any
/// user:password dropped. `data:`, `blob:`, `javascript:` and `about:` URLs
/// become their scheme alone (`data:`); `tinker://` keeps its path.
/// Something that doesn't parse as a URL becomes an empty string.
///
/// `https://u:p@app.example.com:8443/devices/42?org=7&token=x#top` →
/// `https://app.example.com:8443/devices/42?org&token`
pub fn redact_url(url: &str) -> String {
    let Ok(parsed) = url::Url::parse(url.trim()) else {
        return String::new();
    };
    match parsed.scheme() {
        "data" | "blob" | "javascript" | "about" => return format!("{}:", parsed.scheme()),
        _ => {}
    }
    let (origin, path, keys) = parts(&parsed);
    if keys.is_empty() {
        format!("{origin}{path}")
    } else {
        format!("{origin}{path}?{}", keys.join("&"))
    }
}

/// A URL's origin (`https://app.example.com:8443`), path (`/devices/42`, `/`
/// when empty) and sorted query keys. A URL that doesn't parse, or has no
/// origin (`data:`), gives `("", "", [])`.
pub fn split_url(url: &str) -> (String, String, Vec<String>) {
    match url::Url::parse(url.trim()) {
        Ok(parsed) if !matches!(parsed.scheme(), "data" | "blob" | "javascript" | "about") => parts(&parsed),
        _ => (String::new(), String::new(), Vec::new()),
    }
}

fn parts(url: &url::Url) -> (String, String, Vec<String>) {
    let host = url.host_str().unwrap_or("");
    let origin = match url.port() {
        Some(port) => format!("{}://{}:{}", url.scheme(), host, port),
        None => format!("{}://{}", url.scheme(), host),
    };
    let path = if url.path().is_empty() { "/".to_string() } else { url.path().to_string() };
    let mut keys: Vec<String> = url.query_pairs().map(|(key, _)| key.into_owned()).filter(|key| !key.is_empty()).collect();
    keys.sort();
    keys.dedup();
    (origin, path, keys)
}

static UUID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").expect("valid regex"));
static HEX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^[0-9a-f]{12,}$").expect("valid regex"));
static TOKEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{16,}$").expect("valid regex"));

/// Is a path segment one record's id rather than part of the route?
fn is_id_segment(segment: &str) -> bool {
    if !segment.is_empty() && segment.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    if UUID.is_match(segment) || HEX.is_match(segment) {
        return true;
    }
    TOKEN.is_match(segment)
        && segment.bytes().any(|b| b.is_ascii_digit())
        && segment.bytes().any(|b| b.is_ascii_alphabetic())
}

/// A path with its per-record parts collapsed to `:id`, so the same endpoint
/// matches across users and orgs: segments that are all digits, uuids, hex
/// strings of 12 or more, and token-like segments (16 or more characters of
/// [A-Za-z0-9_-] containing at least one digit and one letter). Repeated
/// slashes collapse and a trailing slash goes (except the root `/`).
///
/// `/api/orgs/9f1c2b3a-0d4e-4f5a-8b6c-7d8e9f0a1b2c/devices/1234/` →
/// `/api/orgs/:id/devices/:id`
pub fn path_template(path: &str) -> String {
    let path = path.split(['?', '#']).next().unwrap_or("");
    let segments: Vec<&str> = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(|segment| if is_id_segment(segment) { ":id" } else { segment })
        .collect();
    format!("/{}", segments.join("/"))
}

static DIGITS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[0-9]+").expect("valid regex"));

/// A control's name as a comparison key: trimmed, whitespace collapsed to one
/// space, lowercased, every run of digits replaced by `#` (so "Devices (12)"
/// and "Devices (15)" match).
pub fn name_key(name: &str) -> String {
    DIGITS.replace_all(&collapse_whitespace(name).to_lowercase(), "#").into_owned()
}

static MSG_URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[a-zA-Z][a-zA-Z0-9+.-]*://\S+").expect("valid regex"));
static MSG_UUID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b").expect("valid regex"));
static MSG_HEX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(0x[0-9a-f]+|[0-9a-f]{12,})\b").expect("valid regex"));
static MSG_NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d+(\.\d+)?").expect("valid regex"));

/// A console message as a comparison key: URLs become `<url>`, uuids
/// `<uuid>`, hex (`0x1f`, or 12+ hex digits) `<hex>`, other numbers `<n>`,
/// whitespace collapsed, at most 300 characters.
pub fn normalize_message(text: &str) -> String {
    let text = MSG_URL.replace_all(text, "<url>");
    let text = MSG_UUID.replace_all(&text, "<uuid>");
    let text = MSG_HEX.replace_all(&text, "<hex>");
    let text = MSG_NUMBER.replace_all(&text, "<n>");
    truncate_chars(&collapse_whitespace(&text), 300)
}

/// At most `max` characters (not bytes), ending in `…` when cut.
pub fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut cut: String = text.chars().take(max - 1).collect();
    cut.push('…');
    cut
}

/// Whitespace collapsed to single spaces and trimmed.
pub fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_keep_their_shape_but_not_their_values() {
        assert_eq!(
            redact_url("https://u:p@app.example.com:8443/devices/42?org=7&token=x#top"),
            "https://app.example.com:8443/devices/42?org&token"
        );
        assert_eq!(redact_url("https://app.example.com"), "https://app.example.com/");
        assert_eq!(redact_url("http://localhost:3000/a?b=1&a=2&b=3"), "http://localhost:3000/a?a&b");
        assert_eq!(redact_url("https://example.com:443/x"), "https://example.com/x", "default port dropped");
    }

    #[test]
    fn opaque_and_broken_urls_give_nothing_away() {
        assert_eq!(redact_url("data:text/html,<secret>"), "data:");
        assert_eq!(redact_url("blob:https://a.example/uuid"), "blob:");
        assert_eq!(redact_url("javascript:alert(1)"), "javascript:");
        assert_eq!(redact_url("about:blank"), "about:");
        assert_eq!(redact_url("not a url"), "");
        assert_eq!(redact_url("tinker://newtab/cookies?x=1"), "tinker://newtab/cookies?x");
    }

    #[test]
    fn split_url_gives_origin_path_and_keys() {
        assert_eq!(
            split_url("https://app.example.com/api/devices?limit=5&org=1"),
            ("https://app.example.com".to_string(), "/api/devices".to_string(), vec!["limit".to_string(), "org".to_string()])
        );
        assert_eq!(split_url("data:,x"), (String::new(), String::new(), Vec::new()));
    }

    #[test]
    fn templates_collapse_record_ids() {
        assert_eq!(path_template("/api/orgs/9f1c2b3a-0d4e-4f5a-8b6c-7d8e9f0a1b2c/devices/1234/"), "/api/orgs/:id/devices/:id");
        assert_eq!(path_template("/a//b///"), "/a/b");
        assert_eq!(path_template(""), "/");
        assert_eq!(path_template("/"), "/");
        assert_eq!(path_template("/files/5f2a9c0b1d3e/raw"), "/files/:id/raw", "12+ hex");
        assert_eq!(path_template("/s/AbC9xYz_12-QwErTy"), "/s/:id", "token with letters and digits");
        assert_eq!(path_template("/settings/notifications"), "/settings/notifications", "plain words stay");
        assert_eq!(path_template("/v2/users"), "/v2/users", "short mixed segments stay");
        assert_eq!(path_template("/averyveryverylongword"), "/averyveryverylongword", "letters only stay");
        assert_eq!(path_template("/a/b?c=1#d"), "/a/b");
    }

    #[test]
    fn name_keys_ignore_case_spacing_and_counts() {
        assert_eq!(name_key("  Devices   (12) "), "devices (#)");
        assert_eq!(name_key("Devices (15)"), name_key("devices (3)"));
        assert_eq!(name_key("Save"), "save");
    }

    #[test]
    fn messages_lose_their_specifics() {
        assert_eq!(
            normalize_message("Failed to load https://api.example.com/x?id=9 for device 9f1c2b3a-0d4e-4f5a-8b6c-7d8e9f0a1b2c at 0x1F after 12.5 ms"),
            "Failed to load <url> for device <uuid> at <hex> after <n> ms"
        );
        assert_eq!(normalize_message("a\n\n  b"), "a b");
        assert_eq!(normalize_message(&"x".repeat(400)).chars().count(), 300);
    }

    #[test]
    fn truncation_counts_characters() {
        assert_eq!(truncate_chars("héllo", 10), "héllo");
        assert_eq!(truncate_chars("héllo wörld", 6), "héllo…");
        assert_eq!(truncate_chars("abc", 0), "");
        assert_eq!(collapse_whitespace("  a \t b\n"), "a b");
    }
}
