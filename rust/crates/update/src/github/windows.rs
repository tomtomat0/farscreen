//! The download of an installer into the pending folder.

use super::{GitHub, Release};
use crate::error::UpdateError;
use crate::manifest::Manifest;
use aws_lc_rs::digest::{Context, SHA512};
use bytes::BytesMut;
use semver::Version;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// Pieces of the download are written in blocks of this size.
const WRITE_BLOCK: usize = 1024 * 1024;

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

/// The installer that `latest.yml` names. `releases` is the releases page.
pub(super) fn release(
    manifest: &Manifest,
    releases: &str,
    version: Version,
    tag: String,
) -> Result<Release, UpdateError> {
    let installer = manifest.installer()?;
    let url = format!("{releases}/download/{tag}/{}", installer.url);
    Ok(Release {
        version,
        tag,
        file: installer.url,
        url,
        sha512: installer.sha512,
        size: installer.size,
    })
}

impl GitHub {
    /// `%LOCALAPPDATA%\farscreen-updater\pending`, the folder electron-updater used.
    pub fn default_pending_dir() -> Option<PathBuf> {
        let local = std::env::var_os("LOCALAPPDATA")?;
        Some(Path::new(&local).join("farscreen-updater").join("pending"))
    }

    /// The pending folder.
    pub fn pending_dir(&self) -> &Path {
        &self.pending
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
