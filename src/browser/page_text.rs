//! Text a page hands WebKit, read without counting on it being UTF-8 (macOS). A JavaScript string
//! can hold an unpaired surrogate, which UTF-8 can't, and for one an NSString answers UTF8String
//! with NULL. wry read a page's messages (window.ipc) and its title through that pointer, and
//! either took all of Tinker down: `postMessage('\uD800')` from any page or frame did it, release
//! builds too. So Tinker takes the messages itself, and gives wry's view class a title that never
//! holds one.

use std::ffi::CStr;
use std::panic::AssertUnwindSafe;

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Imp, NSObject, ProtocolObject, Sel};
use objc2::{define_class, msg_send, sel, ClassType, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_foundation::{ns_string, NSObjectProtocol, NSString};
use objc2_web_kit::{WKScriptMessage, WKScriptMessageHandler, WKUserContentController, WKWebView};
use tracing::{debug, warn};
use wry::http::Request;
use wry::{WebView, WebViewExtMacOS, WryWebView};

/// The name of wry's handler: window.ipc posts to it, and wry removes the handler by this name
/// when its view goes, Tinker's in its place.
const HANDLER: &str = "ipc";

pub struct MessageIvars {
    deliver: Box<dyn Fn(Request<String>)>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; no Drop impl.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "TinkerPageMessages"]
    #[ivars = MessageIvars]
    struct PageMessages;

    unsafe impl NSObjectProtocol for PageMessages {}

    unsafe impl WKScriptMessageHandler for PageMessages {
        #[unsafe(method(userContentController:didReceiveScriptMessage:))]
        unsafe fn did_receive(&self, _controller: &WKUserContentController, message: &WKScriptMessage) {
            if let Some(request) = request_from(message) {
                (self.ivars().deliver)(request);
            }
        }
    }
);

/// `message` as wry would hand it over: the sending frame's URL and the text. None from a frame,
/// which every one of them can post from and Tinker's scripts never do, and for a message that
/// isn't text UTF-8 can hold.
fn request_from(message: &WKScriptMessage) -> Option<Request<String>> {
    // SAFETY: getters on the message WebKit is delivering, on the main thread.
    let (frame, body) = unsafe { (message.frameInfo(), message.body()) };
    // SAFETY: as above.
    if !unsafe { frame.isMainFrame() } {
        debug!("Ignoring a page message from a frame");
        return None;
    }
    let body = body.downcast::<NSString>().ok()?;
    let Some(body) = utf8(&body) else {
        debug!("Ignoring a page message UTF-8 can't hold ({} UTF-16 units)", body.length());
        return None;
    };
    // SAFETY: as above.
    let url = unsafe { frame.request() }.URL()?.absoluteString()?;
    Request::builder().uri(utf8(&url)?).body(body).ok()
}

/// Take tab view `view`'s page messages in place of wry's handler, handing each to `deliver`.
pub fn take_messages(view: &WebView, deliver: impl Fn(Request<String>) + 'static) -> Result<(), String> {
    let mtm = MainThreadMarker::new().ok_or("not on the main thread")?;
    // SAFETY: getters on a live view, on the main thread.
    let controller = unsafe { view.webview().configuration().userContentController() };
    let handler = PageMessages::alloc(mtm).set_ivars(MessageIvars { deliver: Box::new(deliver) });
    // SAFETY: NSObject's init on a freshly allocated instance.
    let handler: Retained<PageMessages> = unsafe { msg_send![super(handler), init] };
    // SAFETY: main thread; the controller keeps the handler. A name that's taken raises, hence
    // wry's goes first.
    objc2::exception::catch(AssertUnwindSafe(|| unsafe {
        controller.removeScriptMessageHandlerForName(ns_string!(HANDLER));
        controller.addScriptMessageHandler_name(ProtocolObject::from_ref(&*handler), ns_string!(HANDLER));
    }))
    .map_err(|_| "WebKit refused the handler".to_string())
}

/// Give wry's view class a `title` that never holds an unpaired surrogate (U+FFFD in its place)
/// and is never nil: wry's title observer reads it through UTF8String. Once; the rest find it
/// there.
pub fn guard_titles() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // SAFETY: the function matches the selector's types (@@:), and class_addMethod leaves a
        // method of WryWebView's own alone: it has none, and inherits WKWebView's.
        let added = unsafe {
            let imp = std::mem::transmute::<unsafe extern "C-unwind" fn(*mut AnyObject, Sel) -> *mut NSString, Imp>(title);
            objc2::ffi::class_addMethod(WryWebView::class() as *const AnyClass as *mut AnyClass, sel!(title), imp, c"@@:".as_ptr())
        };
        if !added.as_bool() {
            warn!("A page title with an unpaired surrogate will stop Tinker: WryWebView has a title of its own");
        }
    });
}

unsafe extern "C-unwind" fn title(this: *mut AnyObject, _cmd: Sel) -> *mut NSString {
    // SAFETY: `this` is a live WryWebView (a WKWebView), and title is WKWebView's getter.
    let title: Option<Retained<NSString>> = unsafe { msg_send![super(&*this, WKWebView::class()), title] };
    let title = match title {
        Some(title) if !title.UTF8String().is_null() => title,
        Some(title) => NSString::from_str(&lossy(&title)),
        None => NSString::from_str(""),
    };
    Retained::autorelease_return(title)
}

/// `string` as UTF-8, or None when it holds an unpaired surrogate.
pub fn utf8(string: &NSString) -> Option<String> {
    let bytes = string.UTF8String();
    if bytes.is_null() {
        return None;
    }
    // SAFETY: NUL-terminated, and alive as long as `string` or the autorelease pool it's in.
    unsafe { CStr::from_ptr(bytes) }.to_str().ok().map(str::to_string)
}

/// `string` with U+FFFD for each unpaired surrogate.
pub fn lossy(string: &NSString) -> String {
    utf8(string).unwrap_or_else(|| {
        let units: Vec<u16> = (0..string.length()).map(|at| string.characterAtIndex(at)).collect();
        String::from_utf16_lossy(&units)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2::AnyThread;
    use std::ptr::NonNull;

    /// An NSString of UTF-16 units as a page's JavaScript can make them.
    fn units(units: &[u16]) -> Retained<NSString> {
        let mut units = units.to_vec();
        // SAFETY: a valid buffer of that many units, copied by NSString.
        unsafe { NSString::initWithCharacters_length(NSString::alloc(), NonNull::new(units.as_mut_ptr()).unwrap(), units.len()) }
    }

    #[test]
    fn a_string_utf_8_can_t_hold_is_read_without_its_null() {
        objc2::rc::autoreleasepool(|_| {
            // 'T', half an emoji, 'T': what `postMessage('T\uD800T')` hands WebKit.
            let lone = units(&[0x54, 0xD800, 0x54]);
            assert!(lone.UTF8String().is_null(), "WebKit's NSString has a UTF-8 form for it after all");
            assert_eq!(utf8(&lone), None);
            assert_eq!(lossy(&lone), "T\u{FFFD}T");
            assert_eq!(lossy(&units(&[0xDC00])), "\u{FFFD}");
            let fine = units(&[0x54, 0xD83E, 0xDDEA, 0x54]);
            assert_eq!((utf8(&fine).as_deref(), lossy(&fine).as_str()), (Some("T🧪T"), "T🧪T"));
            assert_eq!(utf8(&NSString::from_str("")).as_deref(), Some(""));
        });
    }
}
