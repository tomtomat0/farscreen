//! Starts that did not last (ARCHITECTURE.md, 7.2). A version that crashes at the start never
//! reaches the normal update check after 30 s, so every start is counted in a small file before
//! anything else happens, and the count is cleared after a minute or at an orderly end. After two
//! such starts in a row, the third looks for an update first.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A start that ran this long counts as one that lasted.
pub const LASTED: Duration = Duration::from_secs(60);
/// Starts in a row that did not last before the check comes first.
pub const CHECK_AFTER: u32 = 2;

/// The count of this start.
#[derive(Debug)]
pub struct Starts {
    path: PathBuf,
    before: u32,
}

impl Starts {
    /// Counts this start. Returns how many starts right before it did not last. A file that
    /// cannot be read counts as none: the check is a way out, never a reason not to start.
    pub fn begin(path: &Path) -> (Self, u32) {
        let before = fs::read_to_string(path)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
            .unwrap_or(0);
        if let Err(error) = write(path, before.saturating_add(1)) {
            tracing::warn!("could not count this start: {error}");
        }
        let starts = Self {
            path: path.to_owned(),
            before,
        };
        (starts, before)
    }

    /// This start gave way to a copy that already runs: the count is as it was, so that copy's
    /// own count is neither raised nor cleared.
    pub fn not_counted(&self) {
        if self.before == 0 {
            self.lasted();
        } else if let Err(error) = write(&self.path, self.before) {
            tracing::warn!("could not take back the count of this start: {error}");
        }
    }

    /// This start lasted: the next one begins from zero.
    pub fn lasted(&self) {
        match fs::remove_file(&self.path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                tracing::warn!("could not clear the count of starts: {error}");
            }
            _ => {}
        }
    }
}

fn write(path: &Path, count: u32) -> io::Result<()> {
    if let Some(folder) = path.parent() {
        // The data folder on Linux: this may be the first to make it, and it is for its owner only.
        let mut new = fs::DirBuilder::new();
        #[cfg(target_os = "linux")]
        std::os::unix::fs::DirBuilderExt::mode(&mut new, 0o700);
        new.recursive(true).create(folder)?;
    }
    fs::write(path, count.to_string())
}

/// Whether this start looks for an update before anything else.
pub fn check_first(before: u32) -> bool {
    before >= CHECK_AFTER
}

/// The update check before everything else, with only log, net and a message box. Release builds
/// of an installed copy only.
#[cfg(windows)]
pub mod rescue {
    use farscreen_net::Client;
    use farscreen_update::channel::version_of_tag;
    use farscreen_update::{FeedOptions, GitHub, SystemLauncher, install};
    use std::time::Duration;

    /// The whole check, the answer of the user included, may take this long before the start
    /// goes on as usual.
    const FIND_LIMIT: Duration = Duration::from_secs(30);

    /// Looks for an update and offers it. Returns true when the installer was started, so this
    /// process should end.
    pub fn offer(version: &str) -> bool {
        let Some(current) = version_of_tag(version) else {
            return false;
        };
        let Some(pending) = GitHub::default_pending_dir() else {
            return false;
        };
        let runtime = match farscreen_core::local_runtime() {
            Ok(runtime) => runtime,
            Err(error) => {
                tracing::warn!("no runtime for the update check: {error}");
                return false;
            }
        };
        runtime.block_on(async move {
            let github = GitHub::new(Client::default(), FeedOptions::default(), pending);
            let found = tokio::time::timeout(FIND_LIMIT, github.find(&current)).await;
            let release = match found {
                Ok(Ok(Some(release))) => release,
                Ok(Ok(None)) => return false,
                Ok(Err(error)) => {
                    tracing::warn!("update check after failed starts: {error}");
                    return false;
                }
                Err(_) => return false,
            };
            let question = format!(
                "Farscreen did not start properly the last times. Version {} is available and may \
                 fix this.\n\nDownload and install it now?",
                release.version
            );
            if !crate::windows::ask(&question) {
                return false;
            }
            match github.download(&release, &|_, _| {}).await {
                Ok(downloaded) => match install(&downloaded, &SystemLauncher, true) {
                    Ok(()) => true,
                    Err(error) => {
                        tracing::warn!("could not start the installer: {error}");
                        false
                    }
                },
                Err(error) => {
                    tracing::warn!("could not download the update: {error}");
                    false
                }
            }
        })
    }
}

/// The same on Linux, where nothing is downloaded or started: it only names the release page.
#[cfg(target_os = "linux")]
pub mod rescue {
    use farscreen_net::Client;
    use farscreen_update::channel::version_of_tag;
    use farscreen_update::{FeedOptions, GitHub, Release};
    use std::path::PathBuf;
    use std::time::Duration;

    /// The start goes on as usual when the check takes longer.
    const FIND_LIMIT: Duration = Duration::from_secs(30);

    /// Looks for a newer version and tells about it, in a message that waits for the user. Always
    /// returns false: the start goes on.
    pub fn offer(version: &str) -> bool {
        let Some(current) = version_of_tag(version) else {
            return false;
        };
        let found = farscreen_core::local_runtime().map(|runtime| {
            // The folder is for downloads, which there are none of.
            let github = GitHub::new(Client::default(), FeedOptions::default(), PathBuf::new());
            let find = async { tokio::time::timeout(FIND_LIMIT, github.find(&current)).await };
            runtime.block_on(find)
        });
        match found {
            Ok(Ok(Ok(Some(release)))) => crate::linux::show_info("Farscreen", &message(&release)),
            Ok(Ok(Err(error))) => tracing::warn!("update check after failed starts: {error}"),
            Err(error) => tracing::warn!("no runtime for the update check: {error}"),
            Ok(Ok(Ok(None)) | Err(_)) => {}
        }
        false
    }

    pub(super) fn message(release: &Release) -> String {
        format!(
            "Farscreen did not start properly the last times. Version {} is available and may fix \
             this. You can download it here:\n\n{}",
            release.version, release.page
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use farscreen_core::testing::TempFolder;

    #[test]
    fn starts_that_did_not_last_are_counted_until_one_lasts() {
        let folder = TempFolder::new();
        let path = folder.path().join("updater").join("starts");
        let counts: Vec<u32> = (0..3).map(|_| Starts::begin(&path).1).collect();
        assert_eq!(counts, [0, 1, 2]);
        assert_eq!(counts.map_check(), [false, false, true]);
        let (starts, before) = Starts::begin(&path);
        assert_eq!(before, 3);
        starts.lasted();
        assert_eq!(Starts::begin(&path).1, 0);
        // A broken file counts as no failed start.
        fs::write(&path, "garbage").unwrap();
        assert_eq!(Starts::begin(&path).1, 0);
        // Clearing twice is fine.
        let (starts, _) = Starts::begin(&path);
        starts.lasted();
        starts.lasted();
    }

    #[test]
    fn a_start_that_gives_way_to_a_running_copy_leaves_the_count_alone() {
        let folder = TempFolder::new();
        let path = folder.path().join("starts");
        let (running, _) = Starts::begin(&path);
        let (second, before) = Starts::begin(&path);
        assert_eq!(before, 1);
        second.not_counted();
        assert_eq!(fs::read_to_string(&path).unwrap(), "1");
        running.lasted();
        let (alone, _) = Starts::begin(&path);
        alone.not_counted();
        assert!(!path.exists());
    }

    /// The folder of the settings may not exist yet when the first start is counted.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_folder_is_made_for_its_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let folder = TempFolder::new();
        let data = folder.path().join("config").join("Farscreen");
        let _ = Starts::begin(&data.join("starts"));
        let mode = fs::metadata(&data).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    /// On Linux Farscreen names the page and installs nothing.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_newer_version_is_told_with_its_page() {
        let page = "https://github.com/tomtomat0/farscreen/releases/tag/v1.2.3";
        let text = rescue::message(&farscreen_update::Release {
            version: farscreen_update::channel::version_of_tag("v1.2.3").unwrap(),
            tag: "v1.2.3".into(),
            page: page.into(),
        });
        assert!(
            text.contains("Version 1.2.3") && text.ends_with(page),
            "{text}"
        );
    }

    trait MapCheck {
        fn map_check(&self) -> Vec<bool>;
    }

    impl MapCheck for Vec<u32> {
        fn map_check(&self) -> Vec<bool> {
            self.iter().map(|&n| check_first(n)).collect()
        }
    }
}
