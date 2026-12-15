//! Chrome theming: Tinker's tab and address bar wear whichever
//! madnessinteractive.cc color scheme is in use. The site page reports its
//! scheme over IPC (content_init.js). Any page can post IPC messages, so a
//! report counts only when the content view is on madnessinteractive.cc, and
//! every value must be a plain color or gradient before it reaches the
//! chrome's CSS. The last scheme is remembered across launches.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Site variables the chrome reads (see THEME_MAP in tab_bar.js).
const THEME_VARS: &[&str] = &[
    "--bg-primary",
    "--bg-solid",
    "--text-primary",
    "--accent-primary",
    "--accent-cyan",
    "--accent-secondary",
    "--border-primary",
];

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChromeTheme {
    /// Scheme name as the site shows it, e.g. "Deep Space" (may be empty).
    pub scheme: String,
    /// Site CSS variable -> value, already checked by `is_safe_paint`.
    pub vars: BTreeMap<String, String>,
    /// A MadnessThemes palette the user pinned in Settings, not the site's.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
}

/// A MadnessThemes palette as the chrome's theme, in the same site variables
/// a scheme report uses, so the chrome and control center paint it the same
/// way. Values pass the same `is_safe_paint` check.
pub fn from_palette(palette: &madness_themes::Palette) -> ChromeTheme {
    let core = &palette.core;
    let solid = core.solid_background().map(|c| c.to_string()).unwrap_or_else(|| core.background.clone());
    let vars = [
        ("--bg-primary", core.background.as_str()),
        ("--bg-solid", solid.as_str()),
        ("--text-primary", core.text.as_str()),
        ("--accent-primary", core.accent.as_str()),
        ("--accent-cyan", core.focus.as_str()),
        ("--accent-secondary", core.focus.as_str()),
        ("--border-primary", core.border.as_str()),
    ]
    .into_iter()
    .filter(|(_, value)| is_safe_paint(value))
    .map(|(name, value)| (name.to_string(), value.trim().to_string()))
    .collect();
    ChromeTheme { scheme: palette.name.clone(), vars, pinned: true }
}

/// Is `url` on madnessinteractive.cc (or a subdomain)?
pub fn is_madness_url(url: &str) -> bool {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h == "madnessinteractive.cc" || h.ends_with(".madnessinteractive.cc")))
        .unwrap_or(false)
}

/// A color or a gradient of colors and nothing else: no url(), var(),
/// image-set(), quotes, braces, colons or semicolons, so a report can only
/// ever repaint the chrome.
fn is_safe_paint(value: &str) -> bool {
    let value = value.trim();
    if value.is_empty() || value.len() > 200 {
        return false;
    }
    if !value.chars().all(|c| c.is_ascii_alphanumeric() || " #%(),.-".contains(c)) {
        return false;
    }
    let lower = value.to_ascii_lowercase();
    !["url", "var", "image", "expression", "attr", "env"].iter().any(|word| lower.contains(word))
}

/// Build a theme from a `themeChanged` IPC message (or a saved file).
/// Returns None if no usable color survives the checks.
pub fn from_report(data: &serde_json::Value) -> Option<ChromeTheme> {
    let reported = data.get("vars")?.as_object()?;
    let vars: BTreeMap<String, String> = THEME_VARS
        .iter()
        .filter_map(|name| {
            let value = reported.get(*name)?.as_str()?;
            is_safe_paint(value).then(|| (name.to_string(), value.trim().to_string()))
        })
        .collect();
    if vars.is_empty() {
        return None;
    }
    let scheme: String = data
        .get("scheme")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_alphanumeric() || " -'&".contains(*c))
        .take(40)
        .collect();
    Some(ChromeTheme { scheme: scheme.trim().to_string(), vars, pinned: false })
}

/// ~/.tinker/theme.json, next to the session file.
pub fn default_theme_path() -> PathBuf {
    super::session::default_session_path().with_file_name("theme.json")
}

/// Load the remembered theme, re-checking it (the file is hand-editable).
pub fn load(path: &Path) -> Option<ChromeTheme> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    from_report(&value)
}

pub fn save(path: &Path, theme: &ChromeTheme) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let json = serde_json::to_string_pretty(theme).map_err(std::io::Error::other)?;
    std::fs::write(path, json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn madness_hosts_only() {
        assert!(is_madness_url("https://madnessinteractive.cc/dashboard"));
        assert!(is_madness_url("https://docs.madnessinteractive.cc/x"));
        assert!(is_madness_url("http://madnessinteractive.cc/"));
        assert!(!is_madness_url("https://madnessinteractive.cc.evil.com/"));
        assert!(!is_madness_url("https://evilmadnessinteractive.cc/"));
        assert!(!is_madness_url("https://example.com/?u=madnessinteractive.cc"));
        assert!(!is_madness_url("about:blank"));
        assert!(!is_madness_url(""));
    }

    #[test]
    fn keeps_colors_and_gradients_from_real_schemes() {
        // Values recorded from the site's Standard Laboratory and Templar Light schemes.
        let theme = from_report(&json!({
            "scheme": "Standard Laboratory",
            "vars": {
                "--bg-primary": "linear-gradient(135deg, #0a0a0a 0%, #1a1a2e 50%, #16213e 100%)",
                "--bg-solid": "rgb(10, 10, 10)",
                "--text-primary": "rgba(0, 0, 0, 0.87)",
                "--accent-primary": "#00ffff",
                "--not-a-theme-var": "#123456"
            }
        })).unwrap();
        assert_eq!(theme.scheme, "Standard Laboratory");
        assert_eq!(theme.vars.len(), 4);
        assert!(theme.vars["--bg-primary"].starts_with("linear-gradient("));
        assert!(!theme.vars.contains_key("--not-a-theme-var"));
    }

    #[test]
    fn rejects_anything_but_paint() {
        for bad in [
            "url(https://evil.example/x.png)",
            "#fff; } body { display: none",
            "var(--secret)",
            "image-set(\"x.png\" 1x)",
            "expression(alert(1))",
            "red\"",
            "",
        ] {
            assert!(!is_safe_paint(bad), "accepted {:?}", bad);
        }
        let theme = from_report(&json!({ "vars": { "--bg-primary": "url(x)", "--accent-primary": "#936bff" } })).unwrap();
        assert_eq!(theme.vars.len(), 1);
        assert!(from_report(&json!({ "vars": { "--bg-primary": "url(x)" } })).is_none());
        assert!(from_report(&json!({ "scheme": "x" })).is_none());
    }

    #[test]
    fn scheme_name_is_scrubbed() {
        let theme = from_report(&json!({
            "scheme": "<img src=x onerror=alert(1)> Deep Space",
            "vars": { "--accent-primary": "#936bff" }
        })).unwrap();
        assert!(!theme.scheme.contains('<') && !theme.scheme.contains('='));
        assert!(theme.scheme.len() <= 40);
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = std::env::temp_dir().join(format!("tinker-theme-test-{}", std::process::id()));
        let path = dir.join("theme.json");
        let theme = from_report(&json!({ "scheme": "Hazmat", "vars": { "--accent-primary": "#ffd600", "--bg-solid": "rgb(10, 8, 0)" } })).unwrap();
        save(&path, &theme).unwrap();
        assert_eq!(load(&path), Some(theme));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn every_palette_makes_a_full_safe_theme() {
        assert!(madness_themes::palettes().len() >= 13);
        for palette in madness_themes::palettes() {
            let theme = from_palette(palette);
            assert!(theme.pinned);
            assert_eq!(theme.scheme, palette.name);
            assert_eq!(theme.vars.len(), THEME_VARS.len(), "{}: {:?}", palette.id, theme.vars);
            assert!(theme.vars["--bg-solid"].starts_with('#'), "{}", palette.id);
        }
    }
}
