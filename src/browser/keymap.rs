//! Tinker's shortcuts: one list of actions, resolved through madness_keys
//! (github.com/MadnessEngineering/madness-sdk) with the user's changes in two
//! layers: ~/.madness/keybindings.json, which every Madness app reads, under
//! ~/.tinker/keybindings.json, Tinker's own. The macOS menu and the window's
//! key handler both read the result, so a binding means the same thing in
//! both.
//!
//! Shared actions (new-tab, refresh, …) take their ids, labels and defaults
//! from the SDK's spec, so they match Madness Desktop and Inventorium.

use std::path::{Path, PathBuf};

use madness_keys::{ActionDef, Key, Keymap, Keystroke, Overrides, Platform, APP_LAYER, SHARED_LAYER};

use super::tab_ui::TabCommand;

/// Tinker's actions, in the order a key press is matched.
pub fn actions() -> Vec<ActionDef> {
    let shared = |id: &str| ActionDef::shared(id).unwrap_or_else(|| panic!("`{id}` is not in madness-sdk's spec"));
    let mut list = vec![
        shared("open-settings"),
        // Tinker's own (not in madness-sdk's shared spec): Chrome's Clear
        // Browsing Data key, Ctrl+Shift+Delete, and ⇧⌘⌫ on a Mac. Rebind or
        // unbind it in keybindings.json like any other action.
        ActionDef::new("open-cookies", "Cookies & Site Data", "settings")
            .with_binding("Ctrl+Shift+Delete".parse().expect("a valid binding"))
            .with_darwin_binding(Some("CmdOrCtrl+Shift+Backspace".parse().expect("a valid binding"))),
        shared("new-tab"),
        shared("new-window"),
        shared("focus-address"),
        shared("close-tab"),
        shared("reopen-closed-tab"),
        shared("refresh").with_label("Reload Page"),
        shared("zoom-in"),
        shared("zoom-out"),
        shared("zoom-reset"),
        shared("back"),
        shared("forward"),
        shared("toggle-dev-tools"),
        shared("next-tab"),
        shared("previous-tab"),
        // Tinker's own. Bound on a Mac only: elsewhere Ctrl+Alt is AltGr on
        // many layouts, which types characters in pages.
        ActionDef::new("split-view-2", "Split View: Two Panes", "view")
            .with_darwin_binding(Some("CmdOrCtrl+Alt+2".parse().expect("a valid binding"))),
        ActionDef::new("split-view-3", "Split View: Three Panes", "view")
            .with_darwin_binding(Some("CmdOrCtrl+Alt+3".parse().expect("a valid binding"))),
        ActionDef::new("single-view", "Single View", "view")
            .with_darwin_binding(Some("CmdOrCtrl+Alt+1".parse().expect("a valid binding"))),
        ActionDef::new("toggle-mirror", "Mirror Input Across Panes", "view")
            .with_darwin_binding(Some("CmdOrCtrl+Shift+M".parse().expect("a valid binding"))),
    ];
    list.extend((1..=9).map(|n| shared(&format!("select-tab-{n}"))));
    list
}

/// The command an action sends to the engine, the same one its toolbar
/// button or menu item sends.
pub fn command_for(action: &str) -> Option<TabCommand> {
    Some(match action {
        "open-settings" => TabCommand::OpenSettings,
        "open-cookies" => TabCommand::OpenCookies,
        "new-tab" => TabCommand::Create { url: String::new(), jar: None },
        "new-window" => TabCommand::NewWindow,
        "next-tab" => TabCommand::NextTab,
        "previous-tab" => TabCommand::PreviousTab,
        "focus-address" => TabCommand::FocusAddress,
        "close-tab" => TabCommand::CloseActive,
        "reopen-closed-tab" => TabCommand::ReopenClosed,
        "refresh" => TabCommand::Reload,
        "zoom-in" => TabCommand::ZoomIn,
        "zoom-out" => TabCommand::ZoomOut,
        "zoom-reset" => TabCommand::ZoomReset,
        "back" => TabCommand::Back,
        "forward" => TabCommand::Forward,
        "toggle-dev-tools" => TabCommand::ToggleDevTools,
        "split-view-2" => TabCommand::SplitView { count: 2, rows: false },
        "split-view-3" => TabCommand::SplitView { count: 3, rows: false },
        "single-view" => TabCommand::SplitView { count: 0, rows: false },
        "toggle-mirror" => TabCommand::ToggleMirror,
        other => {
            let n: usize = other.strip_prefix("select-tab-")?.parse().ok()?;
            TabCommand::SelectIndex { index: n.checked_sub(1)? }
        }
    })
}

/// ~/.tinker/keybindings.json: the flat object Madness Desktop exports as
/// madness-keybindings.json (action id to binding, null to unbind).
pub fn default_keybindings_path() -> PathBuf {
    super::session::default_session_path().with_file_name("keybindings.json")
}

/// The keymap in use, and what was wrong with the user's file (one line each,
/// for the log and the control center).
#[derive(Clone, Debug)]
pub struct Shortcuts {
    pub keymap: Keymap,
    pub problems: Vec<String>,
    /// The file's modification time when it was read; None: there was none.
    pub read_mtime: Option<std::time::SystemTime>,
    /// The shared layer every Madness app reads, and its time when read.
    pub shared_path: Option<PathBuf>,
    pub shared_mtime: Option<std::time::SystemTime>,
}

impl Default for Shortcuts {
    /// The defaults, before (or without) the user's file.
    fn default() -> Self {
        let (keymap, problems) = Keymap::new(actions(), &Overrides::new(), Platform::current());
        Shortcuts { keymap, problems: problems.iter().map(ToString::to_string).collect(), read_mtime: None, shared_path: None, shared_mtime: None }
    }
}

fn modified(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

impl Shortcuts {
    /// Tinker's file over the shared one (~/.madness/keybindings.json).
    pub fn load(path: &Path) -> Shortcuts {
        Shortcuts::load_with(path, madness_keys::shared_overrides_path())
    }

    /// The same, with the shared layer at `shared` (None: no shared layer).
    pub fn load_with(path: &Path, shared: Option<PathBuf>) -> Shortcuts {
        let read_mtime = modified(path);
        let shared_mtime = shared.as_deref().and_then(modified);
        let (keymap, problems) = load_layered(path, shared.as_deref(), Platform::current());
        Shortcuts { keymap, problems, read_mtime, shared_path: shared, shared_mtime }
    }

    /// Has either file changed (or appeared, or gone) since it was read?
    pub fn is_stale(&self, path: &Path) -> bool {
        modified(path) != self.read_mtime
            || self.shared_path.as_deref().and_then(modified) != self.shared_mtime
    }

    /// The command for a key press, if it's bound.
    pub fn command_for_keystroke(&self, keystroke: &Keystroke) -> Option<TabCommand> {
        let action = self.keymap.action_for(keystroke, madness_keys::GLOBAL)?;
        command_for(&action.id)
    }

    /// Every action with its keys as this platform shows them, and the
    /// problems: for the control center, `GET /api/keys` and `tinker ctl keys`.
    pub fn to_json(&self) -> serde_json::Value {
        let shortcuts: Vec<serde_json::Value> = self
            .keymap
            .actions()
            .map(|(action, binding)| {
                serde_json::json!({
                    "id": action.id,
                    "label": action.label,
                    "category": action.category,
                    "binding": binding.map(ToString::to_string),
                    "keys": self.keymap.display(&action.id),
                    "changed": self.keymap.is_overridden(&action.id),
                    // default, shared (every Madness app) or app (Tinker's own).
                    "source": self.keymap.source(&action.id).map(|s| s.name().to_string()),
                })
            })
            .collect();
        serde_json::json!({
            "platform": self.keymap.platform().electron_name(),
            "file": default_keybindings_path().to_string_lossy(),
            "shared_file": self.shared_path.as_ref().map(|p| p.to_string_lossy().to_string()),
            "shortcuts": shortcuts,
            "problems": self.problems,
        })
    }
}

/// Tinker's keymap with the shared layer (`shared`, every Madness app's
/// changes) under Tinker's own file. Each layer's problems name the file.
pub fn load_layered(path: &Path, shared: Option<&Path>, platform: Platform) -> (Keymap, Vec<String>) {
    let mut problems = Vec::new();
    let shared_overrides = match shared {
        Some(file) => {
            let (overrides, bad) = madness_keys::read_overrides(file);
            problems.extend(bad.iter().map(|p| match p {
                madness_keys::Problem::Unreadable { .. } => p.to_string(),
                _ => format!("{}: {}", file.display(), p),
            }));
            overrides
        }
        None => Overrides::new(),
    };
    let (app, bad) = read_app_file(path);
    problems.extend(bad);
    let (keymap, more) = Keymap::with_layers(
        actions(),
        &[(SHARED_LAYER, &shared_overrides), (APP_LAYER, &app)],
        platform,
        madness_keys::spec::shared(),
    );
    problems.extend(more.iter().map(ToString::to_string));
    (keymap, problems)
}

/// Tinker's own file: its overrides, and what was wrong with it.
fn read_app_file(path: &Path) -> (Overrides, Vec<String>) {
    let mut problems = Vec::new();
    let overrides = match std::fs::read_to_string(path) {
        Ok(text) => match Overrides::parse(&text) {
            Ok((overrides, bad)) => {
                problems.extend(bad.iter().map(ToString::to_string));
                overrides
            }
            Err(e) => {
                problems.push(format!("{}: not a JSON object of bindings ({e}); using the defaults", path.display()));
                Overrides::new()
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Overrides::new(),
        Err(e) => {
            problems.push(format!("{}: {e}; using the defaults", path.display()));
            Overrides::new()
        }
    };
    (overrides, problems)
}

/// Tinker's keymap for `platform` with the user's overrides. A missing file
/// means no overrides; everything wrong with the file comes back as a line to
/// log and show, never as a failure.
pub fn load(path: &Path, platform: Platform) -> (Keymap, Vec<String>) {
    let mut problems = Vec::new();
    let overrides = match std::fs::read_to_string(path) {
        Ok(text) => match Overrides::parse(&text) {
            Ok((overrides, bad)) => {
                problems.extend(bad.iter().map(ToString::to_string));
                overrides
            }
            Err(e) => {
                problems.push(format!("{}: not a JSON object of bindings ({e}); using the defaults", path.display()));
                Overrides::new()
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Overrides::new(),
        Err(e) => {
            problems.push(format!("{}: {e}; using the defaults", path.display()));
            Overrides::new()
        }
    };
    let (keymap, more) = Keymap::new(actions(), &overrides, platform);
    problems.extend(more.iter().map(ToString::to_string));
    (keymap, problems)
}

/// A key press from tao as a madness_keys keystroke. Physical keys, so the
/// letter is the same whatever is held. `None` for keys no binding can name.
pub fn keystroke_from_tao(key: tao::keyboard::KeyCode, held: tao::keyboard::ModifiersState) -> Option<Keystroke> {
    use tao::keyboard::KeyCode as K;
    let name = match key {
        K::KeyA => "A", K::KeyB => "B", K::KeyC => "C", K::KeyD => "D", K::KeyE => "E",
        K::KeyF => "F", K::KeyG => "G", K::KeyH => "H", K::KeyI => "I", K::KeyJ => "J",
        K::KeyK => "K", K::KeyL => "L", K::KeyM => "M", K::KeyN => "N", K::KeyO => "O",
        K::KeyP => "P", K::KeyQ => "Q", K::KeyR => "R", K::KeyS => "S", K::KeyT => "T",
        K::KeyU => "U", K::KeyV => "V", K::KeyW => "W", K::KeyX => "X", K::KeyY => "Y",
        K::KeyZ => "Z",
        K::Digit0 => "0", K::Digit1 => "1", K::Digit2 => "2", K::Digit3 => "3", K::Digit4 => "4",
        K::Digit5 => "5", K::Digit6 => "6", K::Digit7 => "7", K::Digit8 => "8", K::Digit9 => "9",
        K::F1 => "F1", K::F2 => "F2", K::F3 => "F3", K::F4 => "F4", K::F5 => "F5", K::F6 => "F6",
        K::F7 => "F7", K::F8 => "F8", K::F9 => "F9", K::F10 => "F10", K::F11 => "F11", K::F12 => "F12",
        K::Enter | K::NumpadEnter => "Enter",
        K::Escape => "Escape",
        K::Tab => "Tab",
        K::Space => "Space",
        K::Backspace => "Backspace",
        K::Delete => "Delete",
        K::Insert => "Insert",
        K::ArrowUp => "Up",
        K::ArrowDown => "Down",
        K::ArrowLeft => "Left",
        K::ArrowRight => "Right",
        K::Home => "Home",
        K::End => "End",
        K::PageUp => "PageUp",
        K::PageDown => "PageDown",
        K::Minus => "-",
        K::Equal => "=",
        K::Comma => ",",
        K::Period => ".",
        K::Slash => "/",
        K::Semicolon => ";",
        K::Quote => "'",
        K::Backquote => "`",
        K::BracketLeft => "[",
        K::BracketRight => "]",
        K::Backslash => "\\",
        _ => return None,
    };
    Some(Keystroke {
        meta: held.super_key(),
        ctrl: held.control_key(),
        alt: held.alt_key(),
        shift: held.shift_key(),
        key: Key::parse(name).ok()?,
    })
}
