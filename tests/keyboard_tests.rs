//! Tinker's shortcuts, resolved through madness_keys: the same key presses the
//! old hand-written table covered, now per platform.

use madness_keys::{Binding, Keymap, Overrides, Platform};
use tinker::browser::keymap::{actions, command_for, load};
use tinker::browser::TabCommand;

fn keymap(platform: Platform) -> Keymap {
    let (keymap, problems) = Keymap::new(actions(), &Overrides::new(), platform);
    assert!(problems.is_empty(), "{problems:?}");
    keymap
}

/// The command a key press sends on `platform`.
fn pressed(platform: Platform, binding: &str) -> Option<TabCommand> {
    let keystroke = binding.parse::<Binding>().unwrap().on(platform);
    let action = keymap(platform).action_for(&keystroke, madness_keys::GLOBAL)?.id.clone();
    command_for(&action)
}

#[test]
fn navigation_shortcuts() {
    assert!(matches!(pressed(Platform::Linux, "Alt+Left"), Some(TabCommand::Back)));
    assert!(matches!(pressed(Platform::Windows, "Alt+Right"), Some(TabCommand::Forward)));
    // Safari's keys on a Mac; Alt+arrows stay word moves in text fields there.
    assert!(matches!(pressed(Platform::Mac, "Cmd+["), Some(TabCommand::Back)));
    assert!(matches!(pressed(Platform::Mac, "Cmd+]"), Some(TabCommand::Forward)));
    assert!(pressed(Platform::Mac, "Alt+Left").is_none());
}

#[test]
fn tab_shortcuts() {
    for (platform, primary) in [(Platform::Mac, "Cmd"), (Platform::Windows, "Ctrl"), (Platform::Linux, "Ctrl")] {
        assert!(matches!(pressed(platform, &format!("{primary}+T")), Some(TabCommand::Create { url, jar: None }) if url.is_empty()));
        assert!(matches!(pressed(platform, &format!("{primary}+W")), Some(TabCommand::CloseActive)));
        assert!(matches!(pressed(platform, &format!("{primary}+R")), Some(TabCommand::Reload)));
        assert!(matches!(pressed(platform, &format!("{primary}+,")), Some(TabCommand::OpenSettings)));
    }
    // Ctrl+T is not Cmd+T on a Mac, and a bare t is nothing anywhere.
    assert!(pressed(Platform::Mac, "Ctrl+T").is_none());
    assert!(pressed(Platform::Linux, "T").is_none());
}

#[test]
fn tab_switching() {
    assert!(matches!(pressed(Platform::Windows, "Ctrl+1"), Some(TabCommand::SelectIndex { index: 0 })));
    assert!(matches!(pressed(Platform::Mac, "Cmd+9"), Some(TabCommand::SelectIndex { index: 8 })));
    // 0 is Actual Size, not a tab.
    assert!(matches!(pressed(Platform::Linux, "Ctrl+0"), Some(TabCommand::ZoomReset)));
}

#[test]
fn browser_shortcuts() {
    for (platform, primary) in [(Platform::Mac, "Cmd"), (Platform::Windows, "Ctrl")] {
        assert!(matches!(pressed(platform, &format!("{primary}+L")), Some(TabCommand::FocusAddress)));
        assert!(matches!(pressed(platform, &format!("{primary}+Shift+T")), Some(TabCommand::ReopenClosed)));
        assert!(matches!(pressed(platform, &format!("{primary}+=")), Some(TabCommand::ZoomIn)));
        assert!(matches!(pressed(platform, &format!("{primary}+-")), Some(TabCommand::ZoomOut)));
    }
    assert!(matches!(pressed(Platform::Mac, "Cmd+Alt+I"), Some(TabCommand::ToggleDevTools)));
    assert!(matches!(pressed(Platform::Linux, "Ctrl+Shift+I"), Some(TabCommand::ToggleDevTools)));
}

#[test]
fn every_action_has_a_command() {
    for action in actions() {
        assert!(command_for(&action.id).is_some(), "{} has no command", action.id);
    }
}

#[test]
fn user_file_overrides_and_reports() {
    let dir = std::env::temp_dir().join(format!("tinker-keys-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("keybindings.json");

    // No file: the defaults, nothing to report.
    let (keymap, problems) = load(&path, Platform::Mac);
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(keymap.display("new-tab").as_deref(), Some("⌘T"));

    // Desktop's export format, Warp spelling allowed, one bad line and one
    // reserved key reported without losing the rest.
    std::fs::write(
        &path,
        r#"{ "new-tab": "cmdorctrl-shift-n", "close-tab": null, "refresh": "Ctrl+Banana", "back": "CmdOrCtrl+Q" }"#,
    )
    .unwrap();
    let (keymap, problems) = load(&path, Platform::Mac);
    assert_eq!(keymap.display("new-tab").as_deref(), Some("⇧⌘N"));
    assert_eq!(keymap.binding("close-tab"), None);
    assert_eq!(keymap.display("refresh").as_deref(), Some("⌘R"));
    assert_eq!(keymap.display("back").as_deref(), Some("⌘["));
    assert_eq!(problems.len(), 2, "{problems:?}");

    // Not JSON at all: defaults, and one line saying so.
    std::fs::write(&path, "new-tab = cmd-n").unwrap();
    let (keymap, problems) = load(&path, Platform::Windows);
    assert_eq!(keymap.display("new-tab").as_deref(), Some("Ctrl+T"));
    assert_eq!(problems.len(), 1, "{problems:?}");

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn shortcuts_json_lists_every_action() {
    let shortcuts = tinker::browser::keymap::Shortcuts::default();
    let json = shortcuts.to_json();
    let list = json["shortcuts"].as_array().unwrap();
    assert_eq!(list.len(), actions().len());
    let new_tab = list.iter().find(|s| s["id"] == "new-tab").unwrap();
    assert_eq!(new_tab["binding"], "CmdOrCtrl+T");
    assert_eq!(new_tab["changed"], false);
    let expected = if cfg!(target_os = "macos") { "⌘T" } else { "Ctrl+T" };
    assert_eq!(new_tab["keys"], expected);
    assert!(json["problems"].as_array().unwrap().is_empty());
    assert!(json["file"].as_str().unwrap().ends_with("keybindings.json"));
}

#[test]
fn shortcuts_notice_when_the_file_changes() {
    use tinker::browser::keymap::Shortcuts;
    let dir = std::env::temp_dir().join(format!("tinker-keys-stale-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("keybindings.json");

    let none = Shortcuts::load(&path);
    assert!(!none.is_stale(&path), "no file then, no file now");

    std::fs::write(&path, r#"{ "new-tab": "CmdOrCtrl+Shift+N" }"#).unwrap();
    assert!(none.is_stale(&path), "a file appeared");
    let loaded = Shortcuts::load(&path);
    assert!(!loaded.is_stale(&path));
    assert!(loaded.keymap.is_overridden("new-tab"));

    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&path, r#"{ "new-tab": null }"#).unwrap();
    assert!(loaded.is_stale(&path), "edited");

    std::fs::remove_file(&path).unwrap();
    assert!(loaded.is_stale(&path), "removed");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn cookies_shortcut_is_a_registry_action() {
    // Its defaults, each platform's own, colliding with nothing.
    assert!(matches!(pressed(Platform::Mac, "Cmd+Shift+Backspace"), Some(TabCommand::OpenCookies)));
    assert!(matches!(pressed(Platform::Windows, "Ctrl+Shift+Delete"), Some(TabCommand::OpenCookies)));
    assert!(matches!(pressed(Platform::Linux, "Ctrl+Shift+Delete"), Some(TabCommand::OpenCookies)));
    assert!(pressed(Platform::Mac, "Ctrl+Shift+Delete").is_none());

    // Rebound and unbound through keybindings.json like the shared actions,
    // and a collision is reported.
    let dir = std::env::temp_dir().join(format!("tinker-keys-cookies-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("keybindings.json");
    std::fs::write(&path, r#"{ "open-cookies": "CmdOrCtrl+Alt+K" }"#).unwrap();
    let (keymap, problems) = load(&path, Platform::Mac);
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(keymap.display("open-cookies").as_deref(), Some("⌥⌘K"));
    assert!(keymap.is_overridden("open-cookies"));

    std::fs::write(&path, r#"{ "open-cookies": null }"#).unwrap();
    let (keymap, _) = load(&path, Platform::Mac);
    assert_eq!(keymap.binding("open-cookies"), None);

    std::fs::write(&path, r#"{ "open-cookies": "CmdOrCtrl+T" }"#).unwrap();
    let (_, problems) = load(&path, Platform::Mac);
    assert!(problems.iter().any(|p| p.contains("open-cookies") && p.contains("new-tab")), "{problems:?}");

    // Listed with the rest (control center, GET /api/keys, tinker ctl keys).
    let json = tinker::browser::keymap::Shortcuts::default().to_json();
    assert!(json["shortcuts"].as_array().unwrap().iter().any(|s| s["id"] == "open-cookies"));
    std::fs::remove_dir_all(&dir).ok();
}


#[test]
fn tinkers_file_wins_over_the_shared_one_which_wins_over_defaults() {
    use tinker::browser::keymap::load_layered;
    let dir = std::env::temp_dir().join(format!("tinker-layered-keys-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let shared = dir.join("shared.json");
    let mine = dir.join("keybindings.json");
    std::fs::write(&shared, r#"{"new-tab": "CmdOrCtrl+Shift+N", "next-tab": "CmdOrCtrl+Alt+Right", "show-history": "CmdOrCtrl+2"}"#).unwrap();
    std::fs::write(&mine, r#"{"new-tab": "CmdOrCtrl+Alt+T"}"#).unwrap();

    let (keymap, problems) = load_layered(&mine, Some(&shared), Platform::Mac);
    assert!(problems.is_empty(), "another app's action in the shared file isn't Tinker's problem: {problems:?}");
    assert_eq!(keymap.display("new-tab").as_deref(), Some("⌥⌘T"), "Tinker's own file wins");
    assert_eq!(keymap.source("new-tab").map(|s| s.name()), Some("app"));
    assert_eq!(keymap.display("next-tab").as_deref(), Some("⌥⌘→"), "the shared file's");
    assert_eq!(keymap.source("next-tab").map(|s| s.name()), Some("shared"));
    assert_eq!(keymap.display("previous-tab").as_deref(), Some("⌃⇧⇥"), "the default");
    assert_eq!(keymap.display("new-window").as_deref(), Some("⌘N"));

    // A shared file that isn't JSON: its problem names it, the rest stands.
    std::fs::write(&shared, "not json").unwrap();
    let (keymap, problems) = load_layered(&mine, Some(&shared), Platform::Mac);
    assert_eq!(keymap.display("new-tab").as_deref(), Some("⌥⌘T"));
    assert!(problems.iter().any(|p| p.contains("shared.json")), "{problems:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
