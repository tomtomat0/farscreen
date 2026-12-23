//! One page per window: what every web engine has to be told, and the engine of the system.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub use self::linux::*;
#[cfg(windows)]
pub use self::windows::*;

/// The policy of src/ui/index.html, sent as a header too so that it does not depend on the page.
/// `frame-ancestors` only works in a header.
const POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
    img-src http://127.0.0.1:* data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
const BRIDGE: &str = include_str!("bridge.js");

pub enum PageEvent {
    /// JSON of a message from bridge.js, with the paths of the files sent along.
    Message {
        json: String,
        files: Vec<String>,
    },
    Failed {
        kind: i32,
    },
    /// index.html could not be loaded.
    NotLoaded {
        status: i32,
    },
    /// The user starts to move the window. WebView2 does that by itself.
    #[cfg(target_os = "linux")]
    Drag(Press),
}

fn is_own_page(url: &str) -> bool {
    url.strip_prefix(ORIGIN)
        .is_some_and(|rest| rest.split(['?', '#']).next() == Some("index.html"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_header_allows_what_the_page_allows() {
        let page = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../src/ui/index.html");
        let html = std::fs::read_to_string(page).unwrap_or_default();
        let own = POLICY.trim_end_matches("; frame-ancestors 'none'");
        assert!(html.contains(&format!("content=\"{own}\"")), "{own}");
    }
}
