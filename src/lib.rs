// The API's endpoint listing (api::browser_info) is one big json! literal.
#![recursion_limit = "256"]

pub mod api;
pub mod browser;
pub mod display;
pub mod event;
pub mod logging;
pub mod mcp;
pub mod templates;

// Version information
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const NAME: &str = env!("CARGO_PKG_NAME");

// Feature flags
#[cfg(feature = "transparent")]
pub const TRANSPARENT_WINDOWS: bool = true;
#[cfg(not(feature = "transparent"))]
pub const TRANSPARENT_WINDOWS: bool = false;

/// Initialize the browser with default configuration
pub fn init() -> Result<browser::BrowserEngine, Box<dyn std::error::Error>> {
    Ok(browser::BrowserEngine::new(false, None, None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_version() {
        assert!(!VERSION.is_empty());
        assert!(!NAME.is_empty());
    }

    #[test]
    fn test_init() {
        let result = init();
        assert!(result.is_ok());
    }
}
