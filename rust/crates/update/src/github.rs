//! The walk from `releases.atom` to a verified installer in the pending folder.

use crate::channel::{takes, version_of_tag};
use crate::error::UpdateError;
use crate::feed;
use crate::manifest::Manifest;
use aws_lc_rs::digest::{Context, SHA512};
use bytes::BytesMut;
use farscreen_net::{Client, Request};
use semver::Version;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Where the releases of Farscreen are.
pub const RELEASES: &str = "https://github.com/tomtomat0/farscreen/releases";

/// Largest feed and `latest.yml` we read.
const MAX_FEED: u64 = 4 * 1024 * 1024;
const MAX_MANIFEST: u64 = 64 * 1024;
/// Limit for the feed and for each `latest.yml`, redirects included.
const SMALL_LIMIT: Duration = Duration::from_secs(30);
/// GitHub sends release files from another host. A few redirects are enough.
const REDIRECTS: u8 = 5;
/// Releases whose `latest.yml` is asked for in one walk. The feed shows about ten; a longer one
/// must not keep a check busy for hours.
const MAX_TRIED: usize = 10;
/// Pieces of the download are written in blocks of this size.
const WRITE_BLOCK: usize = 1024 * 1024;

/// Where to look and how patiently.
#[derive(Debug, Clone)]
pub struct FeedOptions {
    /// The releases page of the repository, [`RELEASES`]. The feed is this plus `.atom`, files
    /// are below `/download/<tag>/`, and the link of a feed entry must begin with it.
    pub releases: String,
    /// Refuses plain http, also after redirects. Off only for tests on 127.0.0.1.
    pub https_only: bool,
    /// The whole download of the installer.
    pub download_limit: Duration,
    /// Gives up when no answer, or no byte of the installer, came for this long.
    pub stall_limit: Duration,
}

impl Default for FeedOptions {
    fn default() -> Self {
        Self {
            releases: RELEASES.to_owned(),
            https_only: true,
            download_limit: Duration::from_secs(2 * 60 * 60),
            stall_limit: Duration::from_secs(60),
        }
    }
}

/// A release this copy may install, as its `latest.yml` describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// Higher than ours and on a channel we follow.
    pub version: Version,
    /// As in the feed, such as `v0.2.0-alpha.1`.
    pub tag: String,
    /// A plain file name, checked.
    pub file: String,
    /// Below [`FeedOptions::releases`].
    pub url: String,
    /// 64 bytes.
    pub sha512: Vec<u8>,
    /// In bytes.
    pub size: u64,
}

/// An installer in the pending folder whose size and SHA-512 matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Downloaded {
    /// The version it installs.
    pub version: Version,
    /// In the pending folder.
    pub path: PathBuf,
    /// 64 bytes, from `latest.yml`.
    pub sha512: Vec<u8>,
    /// In bytes, from `latest.yml`.
    pub size: u64,
}

/// Reads the feed and downloads from it. Cheap to clone; lives on the core thread.
#[derive(Clone)]
pub struct GitHub {
    client: Client,
    options: FeedOptions,
    pending: PathBuf,
}

impl GitHub {
    /// `pending` is the folder the installer is downloaded to; it is made when needed and holds
    /// nothing else of ours.
    pub fn new(client: Client, options: FeedOptions, pending: PathBuf) -> Self {
        Self {
            client,
            options,
            pending,
        }
    }

    /// `%LOCALAPPDATA%\farscreen-updater\pending`, the folder electron-updater used.
    pub fn default_pending_dir() -> Option<PathBuf> {
        let local = std::env::var_os("LOCALAPPDATA")?;
        Some(Path::new(&local).join("farscreen-updater").join("pending"))
    }

    /// The pending folder.
    pub fn pending_dir(&self) -> &Path {
        &self.pending
    }

    /// The newest release that a copy of version `current` may take (7.1), or `None`. A release
    /// without `latest.yml` (still being filled) is passed over and the next one tried; any other
    /// failure ends the walk.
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
                    self.request(format!("{releases}/download/{tag}/latest.yml"))
                        .max_body(MAX_MANIFEST)
                        .timeout(SMALL_LIMIT),
                )
                .await
                .map_err(UpdateError::http("latest.yml"))?;
            if answer.status == 404 {
                tracing::info!("update {tag} has no latest.yml yet, trying the one before");
                continue;
            }
            if answer.status != 200 {
                let status = answer.status.as_u16();
                return Err(UpdateError::Status {
                    what: "latest.yml",
                    status,
                });
            }
            let manifest = Manifest::parse(&answer.text())?;
            if manifest.version.cmp_precedence(&version).is_ne() {
                let found = manifest.version.to_string();
                return Err(UpdateError::WrongVersion { tag, found });
            }
            let installer = manifest.installer()?;
            let url = format!("{releases}/download/{tag}/{}", installer.url);
            return Ok(Some(Release {
                version,
                tag,
                file: installer.url,
                url,
                sha512: installer.sha512,
                size: installer.size,
            }));
        }
        Ok(None)
    }

    /// Downloads `release` into the pending folder and checks its size and SHA-512. A file that
    /// is already there and matches is kept; other files in the folder are removed first. Calls
    /// `progress(received, total)` after each block. Dropping the task removes the partial file.
    pub async fn download(
        &self,
        release: &Release,
        progress: &dyn Fn(u64, u64),
    ) -> Result<Downloaded, UpdateError> {
        let target = self.pending.join(&release.file);
        let done = Downloaded {
            version: release.version.clone(),
            path: target.clone(),
            sha512: release.sha512.clone(),
            size: release.size,
        };
        let (pending, keep, expected) = (self.pending.clone(), target.clone(), done.clone());
        let ready = off_thread("preparing the pending folder", move || {
            fs::create_dir_all(&pending)?;
            if matches(&keep, expected.size, &expected.sha512)? {
                return Ok(true);
            }
            for entry in fs::read_dir(&pending)?.flatten() {
                if entry.file_type().is_ok_and(|t| t.is_file()) {
                    // Old installers and electron-updater's notes; a locked one may stay.
                    let _ = fs::remove_file(entry.path());
                }
            }
            Ok(false)
        })
        .await?;
        if ready {
            tracing::info!("update {} was already downloaded", release.version);
            progress(release.size, release.size);
            return Ok(done);
        }

        let part = self.pending.join(format!("{}.part", release.file));
        let guard = RemoveOnDrop(Some(part.clone()));
        let opened = self.client.open(
            self.request(release.url.clone())
                .max_body(release.size)
                .timeout(self.options.download_limit),
        );
        // A host that takes the request and never answers is a stall too, not a 2 h wait.
        let mut answer = tokio::time::timeout(self.options.stall_limit, opened)
            .await
            .map_err(|_| UpdateError::Stalled)?
            .map_err(UpdateError::http("the installer"))?;
        if answer.status != 200 {
            let status = answer.status.as_u16();
            return Err(UpdateError::Status {
                what: "the installer",
                status,
            });
        }
        if let Some(found) = answer.content_length().filter(|&n| n != release.size) {
            let expected = release.size;
            return Err(UpdateError::Size { expected, found });
        }
        let file = {
            let part = part.clone();
            off_thread("creating the download", move || File::create(part)).await?
        };
        let mut sink = Some(Sink {
            file,
            hash: Context::new(&SHA512),
        });
        let mut block = BytesMut::with_capacity(WRITE_BLOCK);
        let mut received = 0u64;
        loop {
            let piece = tokio::time::timeout(self.options.stall_limit, answer.chunk())
                .await
                .map_err(|_| UpdateError::Stalled)?
                .map_err(UpdateError::http("the installer"))?;
            let end = piece.is_none();
            if let Some(piece) = piece {
                received += piece.len() as u64;
                block.extend_from_slice(&piece);
            }
            if block.len() >= WRITE_BLOCK || (end && !block.is_empty()) {
                let data = block.split().freeze();
                let Some(mut taken) = sink.take() else { break };
                sink = Some(
                    off_thread("writing the download", move || {
                        taken.file.write_all(&data)?;
                        taken.hash.update(&data);
                        Ok(taken)
                    })
                    .await?,
                );
                progress(received, release.size);
            }
            if end {
                break;
            }
        }
        if received != release.size {
            let expected = release.size;
            return Err(UpdateError::Size {
                expected,
                found: received,
            });
        }
        let Some(Sink { file, hash }) = sink else {
            return Err(UpdateError::Size {
                expected: release.size,
                found: received,
            });
        };
        if hash.finish().as_ref() != release.sha512.as_slice() {
            return Err(UpdateError::Hash);
        }
        let (from, to) = (part.clone(), target.clone());
        off_thread("finishing the download", move || {
            file.sync_all()?;
            drop(file);
            fs::rename(from, to)
        })
        .await?;
        drop(guard.disarm());
        tracing::info!("update {} downloaded and checked", release.version);
        Ok(done)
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

struct Sink {
    file: File,
    hash: Context,
}

/// Removes a partial download unless disarmed.
struct RemoveOnDrop(Option<PathBuf>);

impl RemoveOnDrop {
    fn disarm(mut self) -> Option<PathBuf> {
        self.0.take()
    }
}

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            // Fails while a write still holds the file; the next download clears the folder.
            let _ = fs::remove_file(path);
        }
    }
}

/// File work on the blocking pool of core.
async fn off_thread<T: Send + 'static>(
    what: &'static str,
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T, UpdateError> {
    match farscreen_core::blocking(move || Ok(work())).await {
        Ok(result) => result.map_err(UpdateError::io(what)),
        Err(broken) => Err(UpdateError::Io {
            what,
            source: io::Error::other(broken),
        }),
    }
}

/// Size and SHA-512 of everything `reader` gives.
pub(crate) fn measure(mut reader: impl Read) -> io::Result<(u64, Vec<u8>)> {
    let mut hash = Context::new(&SHA512);
    let mut buffer = vec![0; 256 * 1024];
    let mut size = 0u64;
    loop {
        let n = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hash.update(&buffer[..n]);
        size += n as u64;
    }
    Ok((size, hash.finish().as_ref().to_vec()))
}

/// Whether `path` exists with this size and SHA-512.
fn matches(path: &Path, size: u64, sha512: &[u8]) -> io::Result<bool> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if file.metadata()?.len() != size {
        return Ok(false);
    }
    let (found, hash) = measure(file)?;
    Ok(found == size && hash == sha512)
}
