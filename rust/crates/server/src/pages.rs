//! The pages for other devices: a fixed list of files from `dist/`, never anything else.
//!
//! Where the bytes come from is app's choice (ARCHITECTURE 4.1): a release build embeds `dist/`
//! with `include_bytes!` and hands them over as [`StaticAssets`]; a debug build reads the folder
//! with [`FolderAssets`].

use crate::files::{Content, Source, headers, serve, text_reply};
use bytes::Bytes;
use farscreen_core::{HttpReply, HttpRequest, Task};
use http::{HeaderMap, HeaderValue, StatusCode};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

/// One file of `dist/`.
#[derive(Debug, Clone)]
pub struct Asset {
    /// The content.
    pub data: Bytes,
    /// With quotes.
    pub etag: String,
    /// For `Last-Modified`, in ms since 1970.
    pub modified_ms: u64,
}

/// Files of `dist/` by their path below it, such as `web/receiver.html`.
pub trait Assets {
    /// `None` when the file does not exist.
    fn get(&self, path: &str) -> Task<Option<Asset>>;
}

/// Files that are part of the program.
pub struct StaticAssets {
    files: HashMap<&'static str, Asset>,
}

impl StaticAssets {
    /// `files`: path below `dist/` and content. The ETags are made here from SHA-256.
    pub fn new(files: &[(&'static str, &'static [u8])]) -> Self {
        let modified_ms = now_ms();
        let asset = |data: &'static [u8]| Asset {
            data: Bytes::from_static(data),
            etag: etag_of(data),
            modified_ms,
        };
        let files = files.iter().map(|(path, data)| (*path, asset(data)));
        Self {
            files: files.collect(),
        }
    }
}

impl Assets for StaticAssets {
    fn get(&self, path: &str) -> Task<Option<Asset>> {
        let found = self.files.get(path).cloned();
        Box::pin(async move { found })
    }
}

/// Files read from a `dist/` folder at every request, for debug builds and tests.
pub struct FolderAssets {
    root: PathBuf,
}

impl FolderAssets {
    /// `root` is the `dist` folder.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

impl Assets for FolderAssets {
    fn get(&self, path: &str) -> Task<Option<Asset>> {
        let file = self.root.join(path);
        Box::pin(async move {
            let read = farscreen_core::blocking(move || {
                let Ok(data) = std::fs::read(&file) else {
                    return Ok(None);
                };
                let modified = std::fs::metadata(&file).and_then(|m| m.modified());
                let since = modified.unwrap_or(UNIX_EPOCH).duration_since(UNIX_EPOCH);
                Ok(Some(Asset {
                    etag: etag_of(&data),
                    data: Bytes::from(data),
                    modified_ms: since.map_or(0, |d| d.as_millis() as u64),
                }))
            });
            read.await.ok().flatten()
        })
    }
}

/// `"` and 32 hex digits of the SHA-256 of `data`, and `"`.
pub fn etag_of(data: &[u8]) -> String {
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, data);
    let hex: String = digest.as_ref()[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("\"{hex}\"")
}

/// A page of the list, and whether it is a document (as opposed to a script or a picture).
pub struct Page {
    pub file: &'static str,
    pub mime: &'static str,
    pub document: bool,
}

/// The only files that are ever served from `dist/`.
pub fn page(path: &str) -> Option<Page> {
    let (file, mime, document) = match path {
        "/" => ("web/receiver.html", "text/html; charset=utf-8", true),
        "/receiver.js" => ("web/receiver.js", "text/javascript; charset=utf-8", false),
        "/receiver.css" => ("web/receiver.css", "text/css; charset=utf-8", false),
        "/remote" => ("web/remote.html", "text/html; charset=utf-8", true),
        "/remote.js" => ("web/remote.js", "text/javascript; charset=utf-8", false),
        "/remote.css" => ("web/remote.css", "text/css; charset=utf-8", false),
        "/favicon.png" | "/favicon.ico" => ("assets/favicon.png", "image/png", false),
        _ => return None,
    };
    Some(Page {
        file,
        mime,
        document,
    })
}

/// Headers of every page, with `frame-ancestors 'none'` and `X-Frame-Options: DENY`.
pub fn page_headers() -> HeaderMap {
    headers(&[
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
        ("x-frame-options", "DENY"),
        (
            "content-security-policy",
            "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src * data: blob:; \
             media-src * data: blob: mediastream:; connect-src 'self' ws:; object-src 'none'; \
             base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        ),
    ])
}

/// Serves `page` from `asset`, or 404 when it has not been built.
pub fn serve_page(request: &HttpRequest, page: &Page, asset: Option<Asset>) -> HttpReply {
    let Some(asset) = asset else {
        return text_reply(StatusCode::NOT_FOUND, "Not found", HeaderMap::new());
    };
    let source = Source {
        size: asset.data.len() as u64,
        modified_ms: asset.modified_ms,
        mime: HeaderValue::from_static(page.mime),
        etag: asset.etag,
        content: Content::Bytes(asset.data),
    };
    serve(request, &source, page_headers(), CancellationToken::new())
}

fn now_ms() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |d| d.as_millis() as u64)
}
