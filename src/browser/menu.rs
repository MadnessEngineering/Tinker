use tao::window::Window;
use std::sync::mpsc::Sender;
use tracing::debug;
use std::fmt;
#[cfg(target_os = "macos")]
use super::tab_ui::TabCommand;

#[derive(Debug)]
pub enum MenuCommand {
    NewTab,
    NewWindow,
    CloseTab,
    CloseWindow,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    ToggleDevTools,
    StartRecording,
    StopRecording,
    RunTests,
    ViewTestReport,
    SwitchEngine(JsEngine),
    OpenJsConsole,
    OpenPerformanceMonitor,
    OpenDocumentation,
    ReportIssue,
    About,
}

#[derive(Debug)]
pub enum JsEngine {
    V8,
    SpiderMonkey,
    JavaScriptCore,
}

impl fmt::Display for JsEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JsEngine::V8 => write!(f, "V8"),
            JsEngine::SpiderMonkey => write!(f, "SpiderMonkey"),
            JsEngine::JavaScriptCore => write!(f, "JavaScriptCore"),
        }
    }
}

/// Where Tinker's own menu items (New Tab, Settings…) send their commands: the
/// toolbar's queue, so they act exactly like its buttons. The engine sets it
/// once that queue exists; until then the items do nothing.
#[cfg(target_os = "macos")]
static MENU_COMMANDS: std::sync::Mutex<Option<Sender<TabCommand>>> = std::sync::Mutex::new(None);

/// The action id behind each of Tinker's menu items; an item's tag is its
/// index here.
#[cfg(target_os = "macos")]
static MENU_ACTIONS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

#[cfg(target_os = "macos")]
pub fn set_macos_menu_commands(tx: Sender<TabCommand>) {
    if let Ok(mut slot) = MENU_COMMANDS.lock() {
        *slot = Some(tx);
    }
}

/// Where Tinker's actions sit in the menu bar, by action id ("|" is a
/// separator). Titles and keys come from the keymap, so a user's binding
/// shows (and works) here.
#[cfg(target_os = "macos")]
const APP_ITEMS: &[&str] = &["open-settings", "open-cookies"];
#[cfg(target_os = "macos")]
const FILE_ITEMS: &[&str] = &["new-tab", "focus-address", "|", "close-tab", "reopen-closed-tab"];
#[cfg(target_os = "macos")]
const VIEW_ITEMS: &[&str] = &[
    "refresh", "|", "zoom-in", "zoom-out", "zoom-reset", "|", "back", "forward", "|", "toggle-dev-tools",
];
#[cfg(target_os = "macos")]
const WINDOW_ITEMS: &[&str] = &[
    "select-tab-1", "select-tab-2", "select-tab-3", "select-tab-4", "select-tab-5",
    "select-tab-6", "select-tab-7", "select-tab-8", "select-tab-9",
];

/// Tinker's own menu items, outside the shared keymap (no such actions in
/// madness-sdk's spec yet): New Window, and the next/previous tab pairs.
#[cfg(target_os = "macos")]
const NEW_WINDOW_TAG: isize = (1 << 20) - 1;
#[cfg(target_os = "macos")]
const NEXT_TAB_TAG: isize = (1 << 20) - 2;
#[cfg(target_os = "macos")]
const PREVIOUS_TAB_TAG: isize = (1 << 20) - 3;

/// Tags from here up belong to the tab menu: an index into TAB_MENU_COMMANDS.
#[cfg(target_os = "macos")]
const TAB_MENU_TAG: isize = 1 << 20;

/// What each item of the open tab menu sends, taken when it's chosen.
#[cfg(target_os = "macos")]
static TAB_MENU_COMMANDS: std::sync::Mutex<Vec<Option<TabCommand>>> = std::sync::Mutex::new(Vec::new());

#[cfg(target_os = "macos")]
fn command_for_tag(t: isize) -> Option<TabCommand> {
    match t {
        NEW_WINDOW_TAG => return Some(TabCommand::NewWindow),
        NEXT_TAB_TAG => return Some(TabCommand::NextTab),
        PREVIOUS_TAB_TAG => return Some(TabCommand::PreviousTab),
        _ => {}
    }
    if t >= TAB_MENU_TAG {
        let mut commands = TAB_MENU_COMMANDS.lock().ok()?;
        return commands.get_mut(usize::try_from(t - TAB_MENU_TAG).ok()?)?.take();
    }
    let actions = MENU_ACTIONS.lock().ok()?;
    let id = actions.get(usize::try_from(t).ok()?)?;
    super::keymap::command_for(id)
}

/// One line of a tab's right-click menu.
#[cfg(target_os = "macos")]
pub enum TabMenuItem {
    /// A label that does nothing.
    Header(String),
    Separator,
    /// Sends `command` when chosen. `checked` puts a tick by it.
    Action { title: String, command: TabCommand, enabled: bool, checked: bool },
}

/// Pop up a tab's menu at (x, y) in `view` (top-left origin, points), as a
/// native menu: an HTML one would be clipped to the chrome's short webview.
/// Returns once the menu closes; a chosen item's command is queued like any
/// menu item's.
#[cfg(target_os = "macos")]
pub fn show_tab_menu(view: cocoa::base::id, x: f64, y: f64, items: Vec<TabMenuItem>) {
    use cocoa::appkit::{NSMenu, NSMenuItem};
    use cocoa::base::{nil, selector, BOOL, NO, YES};
    use cocoa::foundation::{NSAutoreleasePool, NSPoint, NSRect, NSString};
    use objc::{msg_send, sel, sel_impl};

    unsafe {
        let pool = NSAutoreleasePool::new(nil);
        let title = |s: &str| NSString::alloc(nil).init_str(s).autorelease();
        let menu = NSMenu::alloc(nil).initWithTitle_(title("")).autorelease();
        let _: () = msg_send![menu, setAutoenablesItems: NO];
        let mut commands = Vec::new();
        for item in items {
            let entry = match item {
                TabMenuItem::Separator => NSMenuItem::separatorItem(nil),
                TabMenuItem::Header(text) => {
                    let entry = NSMenuItem::new(nil).autorelease();
                    let _: () = msg_send![entry, setTitle: title(&text)];
                    let _: () = msg_send![entry, setEnabled: NO];
                    entry
                }
                TabMenuItem::Action { title: text, command, enabled, checked } => {
                    let entry = NSMenuItem::alloc(nil)
                        .initWithTitle_action_keyEquivalent_(title(&text), selector("performTinkerCommand:"), title(""))
                        .autorelease();
                    let _: () = msg_send![entry, setTarget: shared_menu_target()];
                    let _: () = msg_send![entry, setTag: TAB_MENU_TAG + commands.len() as isize];
                    let _: () = msg_send![entry, setEnabled: if enabled { YES } else { NO }];
                    let _: () = msg_send![entry, setState: if checked { 1isize } else { 0isize }];
                    commands.push(Some(command));
                    entry
                }
            };
            menu.addItem_(entry);
        }
        if let Ok(mut slot) = TAB_MENU_COMMANDS.lock() {
            *slot = commands;
        }
        let flipped: BOOL = msg_send![view, isFlipped];
        let bounds: NSRect = msg_send![view, bounds];
        let at = NSPoint::new(x, if flipped == YES { y } else { bounds.size.height - y });
        let _: BOOL = msg_send![menu, popUpMenuPositioningItem: nil atLocation: at inView: view];
        pool.drain();
    }
}

/// Modifier keys for an NSMenuItem.
#[cfg(target_os = "macos")]
#[derive(Debug, Default, PartialEq)]
struct Mods {
    cmd: bool,
    ctrl: bool,
    alt: bool,
    shift: bool,
}

/// A keystroke as an NSMenuItem key equivalent: the character AppKit matches
/// and the modifier mask. Named keys use AppKit's function-key characters.
#[cfg(target_os = "macos")]
fn key_equivalent(keystroke: &madness_keys::Keystroke) -> (String, Mods) {
    let name = keystroke.key.name();
    let key = match name {
        "Enter" => "\r".to_string(),
        "Escape" => "\u{1b}".to_string(),
        "Tab" => "\t".to_string(),
        "Backspace" => "\u{8}".to_string(),
        "Space" => " ".to_string(),
        "Plus" => "+".to_string(),
        "Up" => "\u{F700}".to_string(),
        "Down" => "\u{F701}".to_string(),
        "Left" => "\u{F702}".to_string(),
        "Right" => "\u{F703}".to_string(),
        "Insert" => "\u{F727}".to_string(),
        "Delete" => "\u{F728}".to_string(),
        "Home" => "\u{F729}".to_string(),
        "End" => "\u{F72B}".to_string(),
        "PageUp" => "\u{F72C}".to_string(),
        "PageDown" => "\u{F72D}".to_string(),
        f if f.len() > 1 && f.starts_with('F') => match f[1..].parse::<u32>() {
            Ok(n) => char::from_u32(0xF704 + n - 1).map(String::from).unwrap_or_default(),
            Err(_) => String::new(),
        },
        // Letters: uppercase when Shift is part of it, as AppKit spells ⇧⌘T.
        letter if keystroke.shift => letter.to_string(),
        other => other.to_lowercase(),
    };
    let mods = Mods { cmd: keystroke.meta, ctrl: keystroke.ctrl, alt: keystroke.alt, shift: keystroke.shift };
    (key, mods)
}

/// The target of Tinker's own menu items: one action that reads the item's
/// tag. Menu items don't retain their target, so the instance is never
/// released.
#[cfg(target_os = "macos")]
unsafe fn menu_target() -> cocoa::base::id {
    use cocoa::base::id;
    use objc::declare::ClassDecl;
    use objc::runtime::{Class, Object, Sel};
    use objc::{class, msg_send, sel, sel_impl};

    extern "C" fn perform(_this: &Object, _cmd: Sel, sender: id) {
        let t: isize = unsafe { msg_send![sender, tag] };
        let Some(cmd) = command_for_tag(t) else { return };
        debug!("Menu command: {:?}", cmd);
        if let Some(tx) = MENU_COMMANDS.lock().ok().as_ref().and_then(|slot| slot.as_ref()) {
            let _ = tx.send(cmd);
        }
    }

    let class = match ClassDecl::new("TinkerMenuTarget", class!(NSObject)) {
        Some(mut decl) => {
            decl.add_method(sel!(performTinkerCommand:), perform as extern "C" fn(&Object, Sel, id));
            decl.register()
        }
        // A second install in the same process: the class is already there.
        None => Class::get("TinkerMenuTarget").expect("TinkerMenuTarget is registered"),
    };
    msg_send![class, new]
}

/// One menu target for the tab menu, made the first time it's needed.
#[cfg(target_os = "macos")]
unsafe fn shared_menu_target() -> cocoa::base::id {
    thread_local! {
        static TARGET: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }
    TARGET.with(|target| {
        if target.get() == 0 {
            target.set(unsafe { menu_target() } as usize);
        }
        target.get() as cocoa::base::id
    })
}

/// Install the native macOS menu bar. tao creates none, and AppKit only
/// delivers Cmd shortcuts to a focused WKWebView as menu key equivalents: the
/// page gets the key first, and what it leaves goes to the menu. So without a
/// menu item Cmd+C is dead in pages and Cmd+T never reaches Tinker.
/// Edit items have no target and go to whichever webview is first responder;
/// Tinker's own items go to the toolbar's queue, with titles and keys from
/// `keymap` (the user's bindings included).
/// Call after the tao EventLoop exists (it creates NSApp).
#[cfg(target_os = "macos")]
pub fn install_macos_menu(keymap: &madness_keys::Keymap) {
    use cocoa::appkit::{NSApp, NSApplication, NSEventModifierFlags, NSMenu, NSMenuItem};
    use cocoa::base::{id, nil, selector};
    use cocoa::foundation::{NSAutoreleasePool, NSString};
    use objc::{msg_send, sel, sel_impl};

    unsafe fn ns_string(s: &str) -> id {
        NSString::alloc(nil).init_str(s).autorelease()
    }

    unsafe fn item(title: &str, action: &str, key: &str, mask: Option<NSEventModifierFlags>) -> id {
        let item = NSMenuItem::alloc(nil)
            .initWithTitle_action_keyEquivalent_(ns_string(title), selector(action), ns_string(key))
            .autorelease();
        if let Some(mask) = mask {
            item.setKeyEquivalentModifierMask_(mask);
        }
        item
    }

    unsafe fn submenu(menubar: id, title: &str, items: &[id]) -> id {
        let menu = NSMenu::alloc(nil).initWithTitle_(ns_string(title)).autorelease();
        for &entry in items {
            menu.addItem_(entry);
        }
        let holder = NSMenuItem::new(nil).autorelease();
        holder.setSubmenu_(menu);
        menubar.addItem_(holder);
        menu
    }

    let mut ids: Vec<String> = Vec::new();

    // Tinker's own items for `layout`, tagged with their index in `ids`.
    let mut commands = |target: id, layout: &[&str]| -> Vec<id> {
        layout
            .iter()
            .filter_map(|&action| unsafe {
                if action == "|" {
                    return Some(NSMenuItem::separatorItem(nil));
                }
                let label = keymap.actions().find(|(def, _)| def.id == action)?.0.label.clone();
                let (key, mods) = keymap.keystroke(action).map(key_equivalent).unwrap_or_default();
                let mut mask = NSEventModifierFlags::empty();
                for (on, flag) in [
                    (mods.cmd, NSEventModifierFlags::NSCommandKeyMask),
                    (mods.ctrl, NSEventModifierFlags::NSControlKeyMask),
                    (mods.alt, NSEventModifierFlags::NSAlternateKeyMask),
                    (mods.shift, NSEventModifierFlags::NSShiftKeyMask),
                ] {
                    if on {
                        mask |= flag;
                    }
                }
                let title = if matches!(action, "open-settings" | "open-cookies") { format!("{label}…") } else { label };
                let entry = item(&title, "performTinkerCommand:", &key, Some(mask));
                let _: () = msg_send![entry, setTarget: target];
                let _: () = msg_send![entry, setTag: ids.len() as isize];
                ids.push(action.to_string());
                Some(entry)
            })
            .collect()
    };

    unsafe {
        let pool = NSAutoreleasePool::new(nil);
        let cmd_shift = NSEventModifierFlags::NSCommandKeyMask | NSEventModifierFlags::NSShiftKeyMask;
        let cmd_alt = NSEventModifierFlags::NSCommandKeyMask | NSEventModifierFlags::NSAlternateKeyMask;
        let target = menu_target();

        let menubar = NSMenu::new(nil).autorelease();
        // The first submenu is the application menu; macOS titles it with the process name.
        let mut app_items = commands(target, APP_ITEMS);
        app_items.extend([
            NSMenuItem::separatorItem(nil),
            item("Hide Tinker", "hide:", "h", None),
            item("Hide Others", "hideOtherApplications:", "h", Some(cmd_alt)),
            NSMenuItem::separatorItem(nil),
            item("Quit Tinker", "terminate:", "q", None),
        ]);
        submenu(menubar, "Tinker", &app_items);
        // New Window isn't in the shared keymap: Tinker's own item, ⌘N.
        let mut file_items = commands(target, FILE_ITEMS);
        let new_window = item("New Window", "performTinkerCommand:", "n", None);
        let _: () = msg_send![new_window, setTarget: target];
        let _: () = msg_send![new_window, setTag: NEW_WINDOW_TAG];
        file_items.insert(1.min(file_items.len()), new_window);
        submenu(menubar, "File", &file_items);
        submenu(menubar, "Edit", &[
            item("Undo", "undo:", "z", None),
            item("Redo", "redo:", "z", Some(cmd_shift)),
            NSMenuItem::separatorItem(nil),
            item("Cut", "cut:", "x", None),
            item("Copy", "copy:", "c", None),
            item("Paste", "paste:", "v", None),
            item("Select All", "selectAll:", "a", None),
        ]);
        submenu(menubar, "View", &commands(target, VIEW_ITEMS));
        // Next and previous tab, both ways other browsers have them: ⌃⇥ and
        // ⌃⇧⇥, and ⌘⇧] and ⌘⇧[ (written "}" and "{", the characters
        // Shift gives those keys). Checked with real key presses.
        let tab_item = |title: &str, key: &str, mask: NSEventModifierFlags, tag: isize| {
            let entry = item(title, "performTinkerCommand:", key, Some(mask));
            let _: () = msg_send![entry, setTarget: target];
            let _: () = msg_send![entry, setTag: tag];
            entry
        };
        let ctrl = NSEventModifierFlags::NSControlKeyMask;
        let ctrl_shift = NSEventModifierFlags::NSControlKeyMask | NSEventModifierFlags::NSShiftKeyMask;
        let mut window_items = vec![
            item("Minimize", "performMiniaturize:", "m", None),
            item("Zoom", "performZoom:", "", None),
            NSMenuItem::separatorItem(nil),
            // Shift+Tab arrives as the back-tab character, not a tab; unmatched,
            // AppKit takes ⌃⇧⇥ for moving focus between views.
            tab_item("Show Previous Tab", "\u{19}", ctrl_shift, PREVIOUS_TAB_TAG),
            tab_item("Show Next Tab", "\t", ctrl, NEXT_TAB_TAG),
            tab_item("Previous Tab", "{", cmd_shift, PREVIOUS_TAB_TAG),
            tab_item("Next Tab", "}", cmd_shift, NEXT_TAB_TAG),
            NSMenuItem::separatorItem(nil),
        ];
        window_items.extend(commands(target, WINDOW_ITEMS));
        let window_menu = submenu(menubar, "Window", &window_items);
        // AppKit lists the open windows here, by title.
        let _: () = msg_send![NSApp(), setWindowsMenu: window_menu];

        NSApp().setMainMenu_(menubar);
        pool.drain();
    }

    if let Ok(mut actions) = MENU_ACTIONS.lock() {
        *actions = ids;
    }
    debug!("Installed macOS menu bar (Tinker / File / Edit / View / Window)");
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use madness_keys::{Binding, Platform};

    fn equivalent(binding: &str) -> (String, Mods) {
        key_equivalent(&binding.parse::<Binding>().unwrap().on(Platform::Mac))
    }

    #[test]
    fn key_equivalents_follow_appkit() {
        assert_eq!(equivalent("CmdOrCtrl+T"), ("t".into(), Mods { cmd: true, ..Mods::default() }));
        assert_eq!(equivalent("CmdOrCtrl+Shift+T"), ("T".into(), Mods { cmd: true, shift: true, ..Mods::default() }));
        assert_eq!(equivalent("CmdOrCtrl+["), ("[".into(), Mods { cmd: true, ..Mods::default() }));
        assert_eq!(equivalent("CmdOrCtrl+Alt+Left").0, "\u{F702}");
        assert_eq!(equivalent("F5").0, "\u{F708}");
        assert_eq!(equivalent("Ctrl+Enter"), ("\r".into(), Mods { ctrl: true, ..Mods::default() }));
    }

    #[test]
    fn every_menu_item_is_an_action_with_a_command() {
        let ids: Vec<String> = super::super::keymap::actions().into_iter().map(|a| a.id).collect();
        for &action in APP_ITEMS.iter().chain(FILE_ITEMS).chain(VIEW_ITEMS).chain(WINDOW_ITEMS) {
            if action == "|" {
                continue;
            }
            assert!(ids.iter().any(|id| id == action), "{action} is not one of Tinker's actions");
            assert!(super::super::keymap::command_for(action).is_some(), "{action} has no command");
        }
    }
}

pub fn create_application_menu(_window: &Window, command_tx: Sender<MenuCommand>) -> Option<()> {
    // For now, we'll return None since we need to implement platform-specific menus
    // This will be implemented in a future update
    debug!("Menu system will be implemented in a future update");
    None
}
