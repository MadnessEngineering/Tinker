//! Real mouse events for a page on macOS: an NSEvent handed straight to its
//! WKWebView, which WebKit takes as coming from the mouse. The page gets
//! trusted DOM events (isTrusted), CSS :hover follows, and a click count of 2
//! is a double click. The pointer on screen doesn't move, and the view isn't
//! made first responder (that's NSWindow's doing for a real click), so the
//! window's focus stays where the user put it.

use std::sync::atomic::{AtomicIsize, Ordering};

use objc2_app_kit::{NSEvent, NSEventModifierFlags, NSEventType, NSView};
use objc2_core_graphics::{CGDisplayBounds, CGEvent, CGEventFlags, CGMainDisplayID, CGScrollEventUnit};
use objc2_foundation::{NSPoint, NSProcessInfo};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Move,
    Down,
    Drag,
    Up,
}

impl Phase {
    pub fn parse(phase: &str) -> Option<Phase> {
        Some(match phase {
            "move" => Phase::Move,
            "down" => Phase::Down,
            "drag" => Phase::Drag,
            "up" => Phase::Up,
            _ => return None,
        })
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Mods {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub meta: bool,
}

impl Mods {
    pub fn from_json(mods: &serde_json::Value) -> Mods {
        let held = |key: &str| mods[key].as_bool().unwrap_or(false);
        Mods { shift: held("shift"), ctrl: held("ctrl"), alt: held("alt"), meta: held("meta") }
    }

    fn flags(self) -> NSEventModifierFlags {
        let mut flags = NSEventModifierFlags::empty();
        if self.shift {
            flags |= NSEventModifierFlags::Shift;
        }
        if self.ctrl {
            flags |= NSEventModifierFlags::Control;
        }
        if self.alt {
            flags |= NSEventModifierFlags::Option;
        }
        if self.meta {
            flags |= NSEventModifierFlags::Command;
        }
        flags
    }

    fn cg_flags(self) -> CGEventFlags {
        let mut flags = CGEventFlags::empty();
        if self.shift {
            flags |= CGEventFlags::MaskShift;
        }
        if self.ctrl {
            flags |= CGEventFlags::MaskControl;
        }
        if self.alt {
            flags |= CGEventFlags::MaskAlternate;
        }
        if self.meta {
            flags |= CGEventFlags::MaskCommand;
        }
        flags
    }
}

static EVENT_NUMBER: AtomicIsize = AtomicIsize::new(1);

/// Points in a view `view_width` points wide for a CSS pixel position in a
/// page `css_width` CSS pixels wide (page zoom makes them differ).
pub fn to_points(css: f64, view_width: f64, css_width: f64) -> f64 {
    if css_width > 0.0 { css * view_width / css_width } else { css }
}

/// Send `phase` of a left-button gesture to `view`, at (`x`, `y`) CSS pixels
/// from the top-left of a page `css_width` CSS pixels wide.
pub fn send(view: &NSView, phase: Phase, x: f64, y: f64, css_width: f64, clicks: isize, mods: Mods) -> Result<(), String> {
    let window = view.window().ok_or("the page isn't in a window")?;
    let bounds = view.bounds();
    let px = to_points(x, bounds.size.width, css_width);
    let py = to_points(y, bounds.size.width, css_width);
    let local = NSPoint::new(px, if view.isFlipped() { py } else { bounds.size.height - py });
    let location = view.convertPoint_toView(local, None);
    let (kind, pressure, clicks) = match phase {
        Phase::Move => (NSEventType::MouseMoved, 0.0, 0),
        Phase::Down => (NSEventType::LeftMouseDown, 1.0, clicks.max(1)),
        Phase::Drag => (NSEventType::LeftMouseDragged, 1.0, clicks.max(1)),
        Phase::Up => (NSEventType::LeftMouseUp, 0.0, clicks.max(1)),
    };
    let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
        kind,
        location,
        mods.flags(),
        NSProcessInfo::processInfo().systemUptime(),
        window.windowNumber(),
        None,
        EVENT_NUMBER.fetch_add(1, Ordering::Relaxed),
        clicks,
        pressure,
    )
    .ok_or("AppKit wouldn't make the event")?;
    match phase {
        Phase::Move => move_over(view, &event),
        Phase::Down => view.mouseDown(&event),
        Phase::Drag => view.mouseDragged(&event),
        Phase::Up => view.mouseUp(&event),
    }
    Ok(())
}

/// A pointer move over `view`. WebKit drops a mouseMoved handed to a view
/// the real pointer isn't over (a follower's, beside the pane in use), so it
/// goes through WKWebView's testing entry for simulated moves when there is
/// one, which updates hover as a real move does.
fn move_over(view: &NSView, event: &NSEvent) {
    use objc2::runtime::NSObjectProtocol;
    use objc2::{msg_send, sel};
    if view.respondsToSelector(sel!(_simulateMouseMove:)) {
        unsafe {
            let _: () = msg_send![view, _simulateMouseMove: event];
        }
    } else {
        view.mouseMoved(event);
    }
}

/// Turn the scroll wheel over `view` at (`x`, `y`) CSS pixels from the
/// top-left of a page `css_width` CSS pixels wide, by the page's own wheel
/// deltas (`dx`, `dy`: right and down positive), in pixels, or lines when
/// `lines`. NSEvent has no maker for wheel events, so it's a CGEvent given to
/// the view (not posted: the pointer stays put and nothing else sees it).
pub fn wheel(view: &NSView, x: f64, y: f64, css_width: f64, dx: f64, dy: f64, lines: bool, mods: Mods) -> Result<(), String> {
    // CG wheel deltas run the other way to the page's: positive is up and left.
    let (wheel_y, wheel_x) = ((-dy).round() as i32, (-dx).round() as i32);
    if wheel_x == 0 && wheel_y == 0 {
        return Ok(());
    }
    let bounds = view.bounds();
    let px = to_points(x, bounds.size.width, css_width);
    let py = to_points(y, bounds.size.width, css_width);
    let local = NSPoint::new(px, if view.isFlipped() { py } else { bounds.size.height - py });
    let in_window = view.convertPoint_toView(local, None);
    // An NSEvent made from a CGEvent belongs to no window, so its
    // locationInWindow is its screen point, and WebKit reads that as a point
    // in the view's window. Place it on screen where that comes out as the
    // point wanted in the window (CG's screen points grow down from the main
    // display's top, AppKit's up from its bottom). The page's screenX/Y for
    // it are off; clientX/Y and what's under it are right.
    let main_height = CGDisplayBounds(CGMainDisplayID()).size.height;
    let unit = if lines { CGScrollEventUnit::Line } else { CGScrollEventUnit::Pixel };
    let event = CGEvent::new_scroll_wheel_event2(None, unit, 2, wheel_y, wheel_x, 0).ok_or("CoreGraphics wouldn't make the wheel event")?;
    CGEvent::set_location(Some(&event), NSPoint::new(in_window.x, main_height - in_window.y));
    CGEvent::set_flags(Some(&event), mods.cg_flags());
    let event = NSEvent::eventWithCGEvent(&event).ok_or("AppKit wouldn't take the wheel event")?;
    view.scrollWheel(&event);
    Ok(())
}

/// Is the real pointer over `view`? A follower page that took focus with
/// the pointer elsewhere got it from a mirrored click, not the user's.
pub fn pointer_over(view: &NSView) -> bool {
    let Some(window) = view.window() else { return false };
    let frame = window.convertRectToScreen(view.convertRect_toView(view.bounds(), None));
    let at = NSEvent::mouseLocation();
    at.x >= frame.origin.x
        && at.x <= frame.origin.x + frame.size.width
        && at.y >= frame.origin.y
        && at.y <= frame.origin.y + frame.size.height
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn css_pixels_scale_to_points_with_page_zoom() {
        assert_eq!(to_points(100.0, 400.0, 400.0), 100.0);
        assert_eq!(to_points(100.0, 400.0, 200.0), 200.0, "a page zoomed to 200% is 200 CSS px across 400 pt");
        assert_eq!(to_points(100.0, 400.0, 0.0), 100.0);
    }

    #[test]
    fn phases_parse_from_the_page() {
        assert_eq!(Phase::parse("drag"), Some(Phase::Drag));
        assert_eq!(Phase::parse("hover"), None);
    }
}
