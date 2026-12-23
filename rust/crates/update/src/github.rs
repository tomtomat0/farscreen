//! The walk from `releases.atom` to the newest release for this system, and on Windows on to a
//! verified installer in the pending folder.

use crate::channel::{takes, version_of_tag};
use crate::error::UpdateError;
use crate::feed;
use crate::manifest::{MANIFEST, Manifest};
use farscreen_net::{Client, Request};
use semver::Version;
use std::path::PathBuf;
use std::time::Duration;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
use linux::release;
#[cfg(windows)]
pub use windows::Downloaded;
#[cfg(windows)]
pub(crate) use windows::measure;
#[cfg(windows)]
use windows::release;

/// Where the releases of Farscreen are.
pub const RELEASES: &str = "https://github.com/tomtomat0/farscreen/releases";

/// Largest feed and [`MANIFEST`] we read.
const MAX_FEED: u64 = 4 * 1024 * 1024;
const MAX_MANIFEST: u64 = 64 * 1024;
/// Limit for the feed and for each [`MANIFEST`], redirects included.
const SMALL_LIMIT: Duration = Duration::from_secs(30);
/// GitHub sends release files from another host. A few redirects are enough.
const REDIRECTS: u8 = 5;
/// Releases whose [`MANIFEST`] is asked for in one walk. The feed shows about ten; a longer one
/// must not keep a check busy for hours.
const MAX_TRIED: usize = 10;

/// Where to look and how patiently.
#[derive(Debug, Clone)]
pub struct FeedOptions {
    /// The releases page of the repository, [`RELEASES`]. The feed is this plus `.atom`, files
    /// are below `/download/<tag>/`, and the link of a feed entry must begin with it.
    pub releases: String,
    /// Refuses plain http, also after redirects. Off only for tests on 127.0.0.1.
    pub https_only: bool,
    /// The whole download of the installer.
    #[cfg(windows)]
    pub download_limit: Duration,
    /// Gives up when no answer, or no byte of the installer, came for this long.
    #[cfg(windows)]
    pub stall_limit: Duration,
}

impl Default for FeedOptions {
    fn default() -> Self {
        Self {
            releases: RELEASES.to_owned(),
            https_only: true,
            #[cfg(windows)]
            download_limit: Duration::from_secs(2 * 60 * 60),
            #[cfg(windows)]
            stall_limit: Duration::from_secs(60),
        }
    }
}

/// A release this copy may take, as its [`MANIFEST`] describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// Higher than ours and on a channel we follow.
    pub version: Version,
    /// As in the feed, such as `v0.2.0-alpha.1`.
    pub tag: String,
    /// Its page, for a browser: `https://github.com/tomtomat0/farscreen/releases/tag/<tag>`.
    #[cfg(target_os = "linux")]
    pub page: String,
    /// A plain file name, checked.
    #[cfg(windows)]
    pub file: String,
    /// Below [`FeedOptions::releases`].
    #[cfg(windows)]
    pub url: String,
    /// 64 bytes.
    #[cfg(windows)]
    pub sha512: Vec<u8>,
    /// In bytes.
    #[cfg(windows)]
    pub size: u64,
}

/// Reads the feed and, on Windows, downloads from it. Cheap to clone; lives on the core thread.
#[derive(Clone)]
pub struct GitHub {
    client: Client,
    options: FeedOptions,
    #[cfg(windows)]
    pending: PathBuf,
}

impl GitHub {
    /// `pending` is the folder the installer is downloaded to; it is made when needed and holds
    /// nothing else of ours. Linux downloads nothing and leaves it alone.
    pub fn new(client: Client, options: FeedOptions, pending: PathBuf) -> Self {
        #[cfg(target_os = "linux")]
        drop(pending);
        Self {
            client,
            options,
            #[cfg(windows)]
            pending,
        }
    }

    /// The newest release that a copy of version `current` may take (7.1), or `None`. A release
    /// without [`MANIFEST`] (still being filled, or nothing for this system) is passed over and the
    /// next one tried; any other failure ends the walk.
    pub async fn find(&self, current: &Version) -> Result<Option<Release>, UpdateError> {
        let releases = self.options.releases.trim_end_matches('/');
        let answer = self
            .client
            .send(
                self.request(format!("{releases}.atom"))
                    .header(
                        "Accept",
                        "application/atom+xml, application/xml, text/xml, */*",
                    )
                    .max_body(MAX_FEED)
                    .timeout(SMALL_LIMIT),
            )
            .await
            .map_err(UpdateError::http("releases.atom"))?;
        if answer.status != 200 {
            let status = answer.status.as_u16();
            return Err(UpdateError::Status {
                what: "releases.atom",
                status,
            });
        }
        let mut candidates: Vec<(Version, String)> = feed::tags(&answer.text(), releases)
            .into_iter()
            .filter_map(|tag| Some((version_of_tag(&tag)?, tag)))
            .filter(|(version, _)| takes(current, version))
            .collect();
        // Newest version first, whatever the order of the feed.
        candidates.sort_by(|a, b| b.0.cmp_precedence(&a.0));
        candidates.dedup_by(|a, b| a.0.cmp_precedence(&b.0).is_eq());
        if candidates.len() > MAX_TRIED {
            tracing::warn!(
                "update: {} releases to try, asking only the newest {MAX_TRIED}",
                candidates.len()
            );
        }
        for (version, tag) in candidates.into_iter().take(MAX_TRIED) {
            let answer = self
                .client
                .send(
                    self.request(format!("{releases}/download/{tag}/{MANIFEST}"))
                        .max_body(MAX_MANIFEST)
                        .timeout(SMALL_LIMIT),
                )
                .await
                .map_err(UpdateError::http(MANIFEST))?;
            if answer.status == 404 {
                tracing::info!("update {tag} has no {MANIFEST} yet, trying the one before");
                continue;
            }
            if answer.status != 200 {
                let status = answer.status.as_u16();
                return Err(UpdateError::Status {
                    what: MANIFEST,
                    status,
                });
            }
            let manifest = Manifest::parse(&answer.text())?;
            if manifest.version.cmp_precedence(&version).is_ne() {
                let found = manifest.version.to_string();
                return Err(UpdateError::WrongVersion { tag, found });
            }
            return release(&manifest, releases, version, tag).map(Some);
        }
        Ok(None)
    }

    fn request(&self, url: String) -> Request {
        let request = Request::get(url).redirects(REDIRECTS);
        if self.options.https_only {
            request.https_only()
        } else {
            request
        }
    }
}
