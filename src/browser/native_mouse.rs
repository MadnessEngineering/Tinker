//! Real mouse events for a page on macOS: an NSEvent handed straight to its
//! WKWebView, which WebKit takes as coming from the mouse. The page gets
//! trusted DOM events (isTrusted), CSS :hover follows, and a click count of 2
//! is a double click. The pointer on screen doesn't move, and the view isn't
//! made first responder (that's NSWindow's doing for a real click), so the
//! window's focus stays where the user put it.

use std::sync::atomic::{AtomicIsize, Ordering};

use objc2_app_kit::{NSEvent, NSEventModifierFlags, NSEventType, NSView};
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
        Phase::Move => view.mouseMoved(&event),
        Phase::Down => view.mouseDown(&event),
        Phase::Drag => view.mouseDragged(&event),
        Phase::Up => view.mouseUp(&event),
    }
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
