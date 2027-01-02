use std::fs;
use std::path::{Path, PathBuf};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

/// A single saved tab entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedTab {
    pub url: String,
    pub title: String,
    /// The tab's cookie jar, when it isn't the window's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jar: Option<String>,
}

/// Where a window was: its top-left corner and inner size, in logical points.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SavedFrame {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// One window's tabs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedWindow {
    pub tabs: Vec<SavedTab>,
    /// Index into `tabs` of its active tab.
    pub active_index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<SavedFrame>,
}

/// The full session state written to / read from disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    /// Every tab, in order (all windows'). What a Tinker from before windows
    /// reads: it opens them all in one window.
    pub tabs: Vec<SavedTab>,
    /// Index into `tabs` of the active tab at save time.
    pub active_index: usize,
    /// The windows, the focused one first. Empty in sessions saved before
    /// windows: then `tabs` is the one window.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub windows: Vec<SavedWindow>,
}

impl Default for Session {
    fn default() -> Self {
        Session {
            tabs: Vec::new(),
            active_index: 0,
            windows: Vec::new(),
        }
    }
}

impl Session {
    /// The windows to open: `windows`, or for an older session its tabs as
    /// one window.
    pub fn windows(&self) -> Vec<SavedWindow> {
        if !self.windows.is_empty() {
            return self.windows.clone();
        }
        if self.tabs.is_empty() {
            return Vec::new();
        }
        vec![SavedWindow { tabs: self.tabs.clone(), active_index: self.active_index, frame: None }]
    }
}

/// Returns the default path for the session file: `~/.tinker/session.json`.
/// Falls back to `./session.json` if the home directory cannot be determined.
pub fn default_session_path() -> PathBuf {
    let base = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."));
    base.join(".tinker").join("session.json")
}

/// Save session to the given path, creating parent directories as needed.
pub fn save_session(session: &Session, path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(session)?;
    fs::write(path, json)?;
    info!("Session saved: {} tab(s) to {}", session.tabs.len(), path.display());
    Ok(())
}

/// Load session from the given path. Returns `None` if the file does not exist.
pub fn load_session(path: &Path) -> Option<Session> {
    if !path.exists() {
        debug!("No session file at {}", path.display());
        return None;
    }
    match fs::read_to_string(path) {
        Ok(contents) => match serde_json::from_str::<Session>(&contents) {
            Ok(session) => {
                info!("Session loaded: {} tab(s) from {}", session.tabs.len(), path.display());
                Some(session)
            }
            // Where, not serde's message: that quotes the value it choked on, a saved URL or title.
            Err(e) => {
                warn!("Failed to parse session file {} ({:?} error at line {}, column {})", path.display(), e.classify(), e.line(), e.column());
                None
            }
        },
        Err(e) => {
            warn!("Failed to read session file: {}", e);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    #[test]
    fn test_save_and_load_roundtrip() {
        let dir = env::temp_dir().join("tinker_session_test");
        let path = dir.join("session.json");

        let session = Session {
            tabs: vec![
                SavedTab { url: "https://example.com".to_string(), title: "Example".to_string(), jar: None },
                SavedTab { url: "https://rust-lang.org".to_string(), title: "Rust".to_string(), jar: Some("wos31".to_string()) },
            ],
            active_index: 1,
            windows: Vec::new(),
        };

        save_session(&session, &path).expect("save failed");
        let loaded = load_session(&path).expect("load returned None");

        assert_eq!(loaded.tabs.len(), 2);
        assert_eq!(loaded.tabs[0].url, "https://example.com");
        assert_eq!(loaded.tabs[1].title, "Rust");
        assert_eq!(loaded.tabs[0].jar, None);
        assert_eq!(loaded.tabs[1].jar.as_deref(), Some("wos31"));
        assert_eq!(loaded.active_index, 1);

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_session_saved_before_jars_loads_into_the_windows_jar() {
        let session: Session = serde_json::from_str(
            r#"{"tabs":[{"url":"https://example.com","title":"Example"}],"active_index":0}"#,
        ).expect("old session parses");
        assert_eq!(session.tabs[0].jar, None);
        let written = serde_json::to_string(&session).unwrap();
        assert!(!written.contains("jar"), "no jar key for a tab in the window's jar: {}", written);
    }

    #[test]
    fn an_older_session_is_one_window_and_a_newer_keeps_its_windows() {
        let old: Session = serde_json::from_str(
            r#"{"tabs":[{"url":"https://a.example","title":"A"},{"url":"https://b.example","title":"B"}],"active_index":1}"#,
        ).unwrap();
        let windows = old.windows();
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].tabs.len(), 2);
        assert_eq!(windows[0].active_index, 1);

        let tab = |url: &str| SavedTab { url: url.to_string(), title: String::new(), jar: None };
        let new = Session {
            tabs: vec![tab("https://a.example"), tab("https://b.example"), tab("https://c.example")],
            active_index: 0,
            windows: vec![
                SavedWindow { tabs: vec![tab("https://a.example")], active_index: 0, frame: Some(SavedFrame { x: 10.0, y: 20.0, width: 800.0, height: 600.0 }) },
                SavedWindow { tabs: vec![tab("https://b.example"), tab("https://c.example")], active_index: 1, frame: None },
            ],
        };
        let back: Session = serde_json::from_str(&serde_json::to_string(&new).unwrap()).unwrap();
        let windows = back.windows();
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[1].tabs[1].url, "https://c.example");
        assert_eq!(windows[0].frame, Some(SavedFrame { x: 10.0, y: 20.0, width: 800.0, height: 600.0 }));
        assert_eq!(back.tabs.len(), 3, "older Tinkers still find every tab");
    }

    #[test]
    fn a_session_file_that_doesnt_parse_is_logged_without_its_urls_or_titles() {
        let dir = env::temp_dir().join(format!("tinker_session_bad_{}", std::process::id()));
        let path = dir.join("session.json");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&path, r#"{"tabs":[{"url":"https://x.test/?token=s3cret","title":"Acme Freezer 3"}],"active_index":"Acme Freezer 3"}"#).unwrap();

        let mut parsed = true;
        let out = crate::logging::capture_logs(Some("trace"), || parsed = load_session(&path).is_some());

        assert!(!parsed);
        assert!(out.contains("Failed to parse session file") && out.contains("error at line 1"), "{out}");
        assert!(!out.contains("s3cret") && !out.contains("x.test") && !out.contains("Acme"), "{out}");
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn test_load_missing_file_returns_none() {
        let path = PathBuf::from("/nonexistent/path/session.json");
        assert!(load_session(&path).is_none());
    }

    #[test]
    fn test_default_session_path_has_correct_suffix() {
        let path = default_session_path();
        assert!(path.ends_with(".tinker/session.json") || path.ends_with(".tinker\\session.json"));
    }
}
