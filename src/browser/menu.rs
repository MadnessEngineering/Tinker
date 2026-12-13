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

#[cfg(target_os = "macos")]
pub fn set_macos_menu_commands(tx: Sender<TabCommand>) {
    if let Ok(mut slot) = MENU_COMMANDS.lock() {
        *slot = Some(tx);
    }
}

// NSMenuItem tags of the items Tinker handles itself.
#[cfg(target_os = "macos")]
mod tag {
    pub const SETTINGS: isize = 1;
    pub const NEW_TAB: isize = 2;
    pub const CLOSE_TAB: isize = 3;
    pub const RELOAD: isize = 4;
    pub const BACK: isize = 5;
    pub const FORWARD: isize = 6;
    /// Tab 1..9 (Cmd+1..9) are TAB_1..TAB_1 + 8.
    pub const TAB_1: isize = 10;
}

#[cfg(target_os = "macos")]
fn command_for_tag(t: isize) -> Option<TabCommand> {
    Some(match t {
        tag::SETTINGS => TabCommand::OpenSettings,
        tag::NEW_TAB => TabCommand::Create { url: String::new() },
        tag::CLOSE_TAB => TabCommand::CloseActive,
        tag::RELOAD => TabCommand::Reload,
        tag::BACK => TabCommand::Back,
        tag::FORWARD => TabCommand::Forward,
        t if (tag::TAB_1..tag::TAB_1 + 9).contains(&t) => TabCommand::SelectIndex { index: (t - tag::TAB_1) as usize },
        _ => return None,
    })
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

/// Install the native macOS menu bar. tao creates none, and AppKit only
/// delivers Cmd shortcuts to a focused WKWebView as menu key equivalents: the
/// page gets the key first, and what it leaves goes to the menu. So without a
/// menu item Cmd+C is dead in pages and Cmd+T never reaches Tinker.
/// Edit items have no target and go to whichever webview is first responder;
/// Tinker's own items (Settings, File, View) go to the toolbar's queue.
/// Call after the tao EventLoop exists (it creates NSApp).
#[cfg(target_os = "macos")]
pub fn install_macos_menu() {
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

    unsafe fn submenu(menubar: id, title: &str, items: &[id]) {
        let menu = NSMenu::alloc(nil).initWithTitle_(ns_string(title)).autorelease();
        for &entry in items {
            menu.addItem_(entry);
        }
        let holder = NSMenuItem::new(nil).autorelease();
        holder.setSubmenu_(menu);
        menubar.addItem_(holder);
    }

    unsafe fn command(target: id, title: &str, key: &str, t: isize) -> id {
        let item = item(title, "performTinkerCommand:", key, None);
        let _: () = msg_send![item, setTarget: target];
        let _: () = msg_send![item, setTag: t];
        item
    }

    unsafe {
        let pool = NSAutoreleasePool::new(nil);
        let cmd_shift = NSEventModifierFlags::NSCommandKeyMask | NSEventModifierFlags::NSShiftKeyMask;
        let cmd_alt = NSEventModifierFlags::NSCommandKeyMask | NSEventModifierFlags::NSAlternateKeyMask;
        let target = menu_target();

        let menubar = NSMenu::new(nil).autorelease();
        // The first submenu is the application menu; macOS titles it with the process name.
        submenu(menubar, "Tinker", &[
            command(target, "Settings…", ",", tag::SETTINGS),
            NSMenuItem::separatorItem(nil),
            item("Hide Tinker", "hide:", "h", None),
            item("Hide Others", "hideOtherApplications:", "h", Some(cmd_alt)),
            NSMenuItem::separatorItem(nil),
            item("Quit Tinker", "terminate:", "q", None),
        ]);
        submenu(menubar, "File", &[
            command(target, "New Tab", "t", tag::NEW_TAB),
            NSMenuItem::separatorItem(nil),
            command(target, "Close Tab", "w", tag::CLOSE_TAB),
        ]);
        submenu(menubar, "Edit", &[
            item("Undo", "undo:", "z", None),
            item("Redo", "redo:", "z", Some(cmd_shift)),
            NSMenuItem::separatorItem(nil),
            item("Cut", "cut:", "x", None),
            item("Copy", "copy:", "c", None),
            item("Paste", "paste:", "v", None),
            item("Select All", "selectAll:", "a", None),
        ]);
        // Cmd+[ / Cmd+] as in Safari: the keyboard table's Alt+arrows would,
        // as menu keys, take word-by-word moves away from every text field.
        submenu(menubar, "View", &[
            command(target, "Reload Page", "r", tag::RELOAD),
            NSMenuItem::separatorItem(nil),
            command(target, "Back", "[", tag::BACK),
            command(target, "Forward", "]", tag::FORWARD),
        ]);
        let mut window_items = vec![
            item("Minimize", "performMiniaturize:", "m", None),
            item("Zoom", "performZoom:", "", None),
            NSMenuItem::separatorItem(nil),
        ];
        for n in 1..=9 {
            window_items.push(command(target, &format!("Tab {}", n), &n.to_string(), tag::TAB_1 + n - 1));
        }
        submenu(menubar, "Window", &window_items);

        NSApp().setMainMenu_(menubar);
        pool.drain();
    }
    debug!("Installed macOS menu bar (Tinker / File / Edit / View / Window)");
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn every_menu_tag_has_a_command() {
        for t in [tag::SETTINGS, tag::NEW_TAB, tag::CLOSE_TAB, tag::RELOAD, tag::BACK, tag::FORWARD] {
            assert!(command_for_tag(t).is_some(), "tag {} has no command", t);
        }
        assert!(command_for_tag(0).is_none());
        assert!(matches!(command_for_tag(tag::NEW_TAB), Some(TabCommand::Create { url }) if url.is_empty()));
        assert!(matches!(command_for_tag(tag::TAB_1), Some(TabCommand::SelectIndex { index: 0 })));
        assert!(matches!(command_for_tag(tag::TAB_1 + 8), Some(TabCommand::SelectIndex { index: 8 })));
        assert!(command_for_tag(tag::TAB_1 + 9).is_none());
    }
}

pub fn create_application_menu(_window: &Window, command_tx: Sender<MenuCommand>) -> Option<()> {
    // For now, we'll return None since we need to implement platform-specific menus
    // This will be implemented in a future update
    debug!("Menu system will be implemented in a future update");
    None
}
