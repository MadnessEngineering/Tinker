use tao::window::Window;
use std::sync::mpsc::Sender;
use tracing::debug;
use std::fmt;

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

/// Install the native macOS menu bar. tao 0.25 creates none, and AppKit only
/// delivers Cmd+C/V/X/A/Z to a focused WKWebView as menu key equivalents, so
/// without an Edit menu copy/paste is dead in pages and the address bar.
/// Items have no target, so they go to whichever webview is first responder.
/// Call after the tao EventLoop exists (it creates NSApp).
#[cfg(target_os = "macos")]
pub fn install_macos_menu() {
    use cocoa::appkit::{NSApp, NSApplication, NSEventModifierFlags, NSMenu, NSMenuItem};
    use cocoa::base::{id, nil, selector};
    use cocoa::foundation::{NSAutoreleasePool, NSString};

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

    unsafe {
        let pool = NSAutoreleasePool::new(nil);
        let cmd_shift = NSEventModifierFlags::NSCommandKeyMask | NSEventModifierFlags::NSShiftKeyMask;
        let cmd_alt = NSEventModifierFlags::NSCommandKeyMask | NSEventModifierFlags::NSAlternateKeyMask;

        let menubar = NSMenu::new(nil).autorelease();
        // The first submenu is the application menu; macOS titles it with the process name.
        submenu(menubar, "Tinker", &[
            item("Hide Tinker", "hide:", "h", None),
            item("Hide Others", "hideOtherApplications:", "h", Some(cmd_alt)),
            NSMenuItem::separatorItem(nil),
            item("Quit Tinker", "terminate:", "q", None),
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
        submenu(menubar, "Window", &[
            item("Minimize", "performMiniaturize:", "m", None),
            item("Zoom", "performZoom:", "", None),
        ]);

        NSApp().setMainMenu_(menubar);
        pool.drain();
    }
    debug!("Installed macOS menu bar (Tinker / Edit / Window)");
}

pub fn create_application_menu(_window: &Window, command_tx: Sender<MenuCommand>) -> Option<()> {
    // For now, we'll return None since we need to implement platform-specific menus
    // This will be implemented in a future update
    debug!("Menu system will be implemented in a future update");
    None
}
