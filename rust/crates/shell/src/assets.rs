//! Where icons and the pages of the UI come from: a folder, or bytes built into the program.

use std::{
    borrow::Cow,
    path::{Component, Path, PathBuf},
};

pub trait Assets: 'static {
    /// `path` is relative with forward slashes, for example `ui/app.js` or `assets/icon.ico`.
    fn read(&self, path: &str) -> Option<Cow<'static, [u8]>>;
}

/// A `dist` folder as scripts/build.mjs writes it.
pub struct FolderAssets(pub PathBuf);

impl Assets for FolderAssets {
    fn read(&self, path: &str) -> Option<Cow<'static, [u8]>> {
        // Page requests end up here: plain names only, nothing that could leave the folder.
        let relative = Path::new(path);
        if path.contains([':', '\\'])
            || !relative
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
        {
            return None;
        }
        std::fs::read(self.0.join(relative)).ok().map(Cow::Owned)
    }
}

/// Pairs of path and content, typically from `include_bytes!`.
pub struct EmbeddedAssets(pub &'static [(&'static str, &'static [u8])]);

impl Assets for EmbeddedAssets {
    fn read(&self, path: &str) -> Option<Cow<'static, [u8]>> {
        self.0
            .iter()
            .find(|(name, _)| *name == path)
            .map(|(_, bytes)| Cow::Borrowed(*bytes))
    }
}

pub(crate) fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("woff2") => "font/woff2",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_stays_inside() {
        let assets = FolderAssets(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src"));
        assert!(assets.read("assets.rs").is_some());
        for bad in [
            "../Cargo.toml",
            "/assets.rs",
            "C:/Windows/win.ini",
            "..\\Cargo.toml",
            "",
            "assets.rs:stream",
        ] {
            assert!(assets.read(bad).is_none(), "{bad}");
        }
    }
}
