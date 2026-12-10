//! macOS "unified" title bar: the window content (and so Tinker's toolbar)
//! runs up under a transparent title bar and the traffic lights sit in the
//! address row. Toggled live from the setting. The standard look is restored
//! from the button positions measured before the first change, and the
//! unified position is measured too, then corrected, rather than guessed.

/// Where the traffic lights sit, in tao's terms: `x` is the close button's
/// left edge, `y` the inset that sets the title-bar container's height
/// (button height + y). `spacing` is close -> minimise.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ButtonLayout {
    pub x: f64,
    pub y: f64,
    pub spacing: f64,
    pub width: f64,
    pub height: f64,
}

/// Height of Tinker's address row (tab_bar.html); the lights are centred in it.
#[cfg(target_os = "macos")]
const ROW_HEIGHT: f64 = 36.0;
/// Close button's left edge in unified mode.
#[cfg(target_os = "macos")]
const UNIFIED_X: f64 = 14.0;

#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    use cocoa::appkit::{NSView, NSWindow, NSWindowButton, NSWindowStyleMask, NSWindowTitleVisibility};
    use cocoa::base::{id, nil, NO, YES};
    use cocoa::foundation::NSRect;
    use objc::{msg_send, sel, sel_impl};
    use tao::dpi::LogicalPosition;
    use tao::platform::macos::WindowExtMacOS;
    use tao::window::Window;
    use tracing::debug;

    unsafe fn ns_window(window: &Window) -> id {
        window.ns_window() as id
    }

    /// The traffic lights' current layout, plus the close button's centre
    /// measured from the top of the window.
    pub fn measure(window: &Window) -> Option<(ButtonLayout, f64)> {
        unsafe {
            let ns_window = ns_window(window);
            let close = ns_window.standardWindowButton_(NSWindowButton::NSWindowCloseButton);
            let mini = ns_window.standardWindowButton_(NSWindowButton::NSWindowMiniaturizeButton);
            if close == nil || mini == nil {
                return None;
            }
            let close_frame = NSView::frame(close);
            let titlebar: id = msg_send![close, superview];
            let container: id = msg_send![titlebar, superview];
            if container == nil {
                return None;
            }
            let container_frame = NSView::frame(container);
            let window_frame = NSWindow::frame(ns_window);
            // AppKit's y grows upwards: distance from the window's top edge.
            let centre_from_top = window_frame.size.height
                - (container_frame.origin.y + close_frame.origin.y + close_frame.size.height / 2.0);
            Some((
                ButtonLayout {
                    x: close_frame.origin.x,
                    y: container_frame.size.height - close_frame.size.height,
                    spacing: NSView::frame(mini).origin.x - close_frame.origin.x,
                    width: close_frame.size.width,
                    height: close_frame.size.height,
                },
                centre_from_top,
            ))
        }
    }

    /// Place the traffic lights now. tao's set_traffic_light_inset only records
    /// the inset and applies it on the next drawRect, so measuring right after
    /// it reads stale frames. This does what tao's inset_traffic_lights does,
    /// immediately, and still records the inset so tao's redraws agree.
    fn set_inset(window: &Window, x: f64, y: f64) {
        unsafe {
            let ns_window = ns_window(window);
            let buttons = [
                ns_window.standardWindowButton_(NSWindowButton::NSWindowCloseButton),
                ns_window.standardWindowButton_(NSWindowButton::NSWindowMiniaturizeButton),
                ns_window.standardWindowButton_(NSWindowButton::NSWindowZoomButton),
            ];
            if buttons.iter().all(|b| *b != nil) {
                let titlebar: id = msg_send![buttons[0], superview];
                let container: id = msg_send![titlebar, superview];
                if container != nil {
                    let close_rect = NSView::frame(buttons[0]);
                    let height = close_rect.size.height + y;
                    let mut container_rect: NSRect = NSView::frame(container);
                    container_rect.size.height = height;
                    container_rect.origin.y = NSWindow::frame(ns_window).size.height - height;
                    let _: () = msg_send![container, setFrame: container_rect];
                    let spacing = NSView::frame(buttons[1]).origin.x - close_rect.origin.x;
                    for (i, button) in buttons.iter().enumerate() {
                        let mut origin = NSView::frame(*button).origin;
                        origin.x = x + i as f64 * spacing;
                        NSView::setFrameOrigin(*button, origin);
                    }
                }
            }
        }
        window.set_traffic_light_inset(LogicalPosition::new(x, y));
    }

    /// Switch the window's title bar style. Returns how many points of the
    /// address row's left edge the traffic lights now occupy (0 when standard).
    pub fn apply(window: &Window, unified: bool, standard: ButtonLayout) -> f64 {
        unsafe {
            let ns_window = ns_window(window);
            let mut mask = ns_window.styleMask();
            mask.set(NSWindowStyleMask::NSFullSizeContentViewWindowMask, unified);
            ns_window.setStyleMask_(mask);
            ns_window.setTitlebarAppearsTransparent_(if unified { YES } else { NO });
            ns_window.setTitleVisibility_(if unified {
                NSWindowTitleVisibility::NSWindowTitleHidden
            } else {
                NSWindowTitleVisibility::NSWindowTitleVisible
            });
            // The content view grows/shrinks by the title bar on the next
            // layout pass; do it now so sizes and button frames read after
            // this are current.
            let _: () = msg_send![ns_window, layoutIfNeeded];
        }
        if !unified {
            set_inset(window, standard.x, standard.y);
            return 0.0;
        }
        // Centre the lights in the address row: start from the inset that
        // would do it if AppKit centres them in the container, then measure and
        // correct until they sit within half a point of the row's centre.
        let target = ROW_HEIGHT / 2.0;
        let mut y = target * 2.0 - standard.height;
        for _ in 0..4 {
            set_inset(window, UNIFIED_X, y);
            let Some((_, centre)) = measure(window) else { break };
            debug!("Unified title bar: inset y {:.1} puts the lights {:.1}pt from the top (row centre {:.1})", y, centre, target);
            if (centre - target).abs() < 0.5 {
                break;
            }
            y += target - centre;
        }
        UNIFIED_X + 2.0 * standard.spacing + standard.width + 10.0
    }
}

#[cfg(target_os = "macos")]
pub use mac::{apply, measure};
