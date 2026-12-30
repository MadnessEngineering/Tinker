//! User settings that outlive a run: ~/.tinker/settings.json, next to the
//! session file. Missing or unreadable settings fall back to defaults.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// macOS: the traffic lights sit in Tinker's toolbar instead of a separate
    /// title bar, and the empty toolbar drags the window.
    pub unified_titlebar: bool,
    /// MQTT broker for shared displays (`mqtt://host:port`). The app doesn't
    /// see shell variables like AWSIP, so it reads the broker from here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broker: Option<String>,
    /// A MadnessThemes palette id (`lab-neon`) the chrome wears instead of
    /// following madnessinteractive.cc's scheme. None: follow the site.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub palette: Option<String>,
    /// Cookie rules: a default policy and per-domain ones (cookies.rs).
    /// Left out of the file until something is set.
    #[serde(skip_serializing_if = "super::cookies::CookieSettings::is_default")]
    pub cookies: super::cookies::CookieSettings,
    /// Mirror mode sends the leader's pointer moves too (hover menus,
    /// tooltips). Off: only presses, drags and the wheel, all a canvas game
    /// needs. Left out of the file while on.
    #[serde(skip_serializing_if = "is_true")]
    pub mirror_hover: bool,
    /// Mirror mode staggers the followers: each takes the leader's clicks
    /// this many milliseconds after the pane before it (0: all at once).
    #[serde(skip_serializing_if = "is_zero")]
    pub mirror_delay_ms: u32,
    /// Mirror mode spreads each follower's press up to this many CSS pixels
    /// off the leader's spot (inside the same element), and waits up to
    /// `mirror_spread_ms` more: for testing hit areas and timing. 0: exact.
    #[serde(skip_serializing_if = "is_zero")]
    pub mirror_spread_px: u32,
    #[serde(skip_serializing_if = "is_zero")]
    pub mirror_spread_ms: u32,
}

fn is_true(on: &bool) -> bool {
    *on
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl Default for Settings {
    fn default() -> Self {
        Settings { unified_titlebar: cfg!(target_os = "macos"), broker: None, palette: None, cookies: Default::default(), mirror_hover: true, mirror_delay_ms: 0, mirror_spread_px: 0, mirror_spread_ms: 0 }
    }
}

pub fn default_settings_path() -> PathBuf {
    super::session::default_session_path().with_file_name("settings.json")
}

pub fn load(path: &Path) -> Settings {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

pub fn save(path: &Path, settings: &Settings) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let json = serde_json::to_string_pretty(settings).map_err(std::io::Error::other)?;
    std::fs::write(path, json)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("tinker-settings-{}-{}", name, std::process::id())).join("settings.json")
    }

    #[test]
    fn missing_or_garbage_file_gives_defaults() {
        assert_eq!(load(&temp_path("missing")), Settings::default());
        let path = temp_path("garbage");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(load(&path), Settings::default());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn unknown_and_missing_fields_are_tolerated() {
        let parsed: Settings = serde_json::from_str(r#"{ "someday_setting": 1 }"#).unwrap();
        assert_eq!(parsed, Settings::default());
    }

    #[test]
    fn save_then_load_round_trips() {
        let path = temp_path("roundtrip");
        let settings = Settings {
            unified_titlebar: !Settings::default().unified_titlebar,
            broker: Some("mqtt://broker.example:4140".to_string()),
            palette: Some("templar-light".to_string()),
            cookies: super::super::cookies::CookieSettings {
                default_policy: super::super::cookies::Policy::Session,
                rules: vec![super::super::cookies::CookieRule {
                    domain: "madnessinteractive.cc".to_string(),
                    policy: super::super::cookies::Policy::Keep,
                    scope: "profile:agent-a".to_string(),
                }],
                scope_defaults: [("ephemeral".to_string(), super::super::cookies::Policy::Block)].into(),
                admin_profiles: vec!["agent-a".to_string()],
            },
            mirror_hover: false,
            mirror_delay_ms: 500,
            mirror_spread_px: 4,
            mirror_spread_ms: 150,
        };
        save(&path, &settings).unwrap();
        assert_eq!(load(&path), settings);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn mirror_hover_is_on_unless_the_file_says_off() {
        assert!(Settings::default().mirror_hover);
        let written = serde_json::to_string(&Settings::default()).unwrap();
        assert!(!written.contains("mirror_hover"), "the default stays out of the file: {written}");
        let off: Settings = serde_json::from_str(r#"{ "mirror_hover": false }"#).unwrap();
        assert!(!off.mirror_hover);
    }
}
