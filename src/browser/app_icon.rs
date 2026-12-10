//! Tinker's app icon (assets/icons/tinker.svg, rendered to PNG). Without it a
//! bare `cargo run` binary shows the generic "exec" icon in the macOS Dock.

/// 1024px PNG; regenerate with assets/icons/make_icon.py + rsvg-convert.
pub(crate) const ICON_PNG: &[u8] = include_bytes!("../../assets/icons/tinker-1024.png");

/// Set the Dock / Cmd+Tab icon for this process. Call after the tao EventLoop
/// exists (it creates NSApp). Unbundled binaries can't carry an .icns, so the
/// generic icon still flashes for a moment at launch.
#[cfg(target_os = "macos")]
pub fn set_macos_app_icon() {
    use cocoa::appkit::{NSApp, NSApplication, NSImage};
    use cocoa::base::nil;
    use cocoa::foundation::{NSAutoreleasePool, NSData};
    use tracing::{debug, warn};

    unsafe {
        let pool = NSAutoreleasePool::new(nil);
        let data = NSData::dataWithBytes_length_(nil, ICON_PNG.as_ptr() as *const std::ffi::c_void, ICON_PNG.len() as u64);
        let image = NSImage::initWithData_(NSImage::alloc(nil), data).autorelease();
        if image == nil {
            warn!("Couldn't decode the app icon; keeping the default");
        } else {
            NSApp().setApplicationIconImage_(image);
            debug!("Set the Dock icon");
        }
        pool.drain();
    }
}

/// Window / taskbar icon for platforms that use one (macOS ignores it).
#[cfg(not(target_os = "macos"))]
pub fn window_icon() -> Option<tao::window::Icon> {
    let image = image::load_from_memory(ICON_PNG).ok()?
        .resize(256, 256, image::imageops::FilterType::Lanczos3)
        .to_rgba8();
    let (width, height) = image.dimensions();
    tao::window::Icon::from_rgba(image.into_raw(), width, height).ok()
}

#[cfg(test)]
mod tests {
    #[test]
    fn embedded_icon_is_a_square_png() {
        let image = image::load_from_memory(super::ICON_PNG).expect("icon decodes");
        assert_eq!((image.width(), image.height()), (1024, 1024));
    }
}
