//! A small reader for the `latest.yml` that electron-builder writes beside an installer, for the
//! fields we use. No YAML crate (section 7.2). electron-builder 26 writes, through js-yaml:
//!
//! ```yaml
//! version: 0.2.0-alpha.1
//! files:
//!   - url: Farscreen-Setup-0.2.0-alpha.1.exe
//!     sha512: <base64>
//!     size: 104857600
//! path: Farscreen-Setup-0.2.0-alpha.1.exe
//! sha512: <base64>
//! releaseDate: '2026-12-01T10:00:00.000Z'
//! ```
//!
//! Only `files` carries the size, so only `files` is used: `path` and the `sha512` beside it are
//! for electron-updater 1.x.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use semver::Version;

/// The file of a release that names what it has for this system.
#[cfg(windows)]
pub const MANIFEST: &str = "latest.yml";
/// The file of a release that names what it has for this system. `scripts/release-linux.mjs`
/// writes it in the form of `latest.yml`, with one entry of `files` for each package.
#[cfg(target_os = "linux")]
pub const MANIFEST: &str = "latest-linux.yml";

/// How the names of our packages end.
#[cfg(target_os = "linux")]
const PACKAGES: [&str; 3] = [".deb", ".rpm", ".tar.gz"];

/// Largest installer we download. Today's is about 100 MB.
#[cfg(windows)]
pub const MAX_INSTALLER: u64 = 1024 * 1024 * 1024;

/// One file of `files`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestFile {
    /// As written, before spaces become `-` (electron-updater does that for the URL).
    pub url: String,
    /// 64 bytes.
    pub sha512: Vec<u8>,
    /// In bytes.
    pub size: u64,
}

/// What [`MANIFEST`] says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// Of the release.
    pub version: Version,
    /// Files that have a name, a hash and a size, in order.
    pub files: Vec<ManifestFile>,
}

/// Why a [`MANIFEST`] is not usable.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ManifestError {
    /// `version` is missing or no semver.
    #[error("{} has no usable version", MANIFEST)]
    Version,
    /// No `.exe` in `files` with all three fields; on Linux no `.deb`, `.rpm` or `.tar.gz`.
    #[cfg_attr(
        windows,
        error("{} lists no installer with a name, SHA-512 and size", MANIFEST)
    )]
    #[cfg_attr(
        target_os = "linux",
        error("{} lists no package with a name, SHA-512 and size", MANIFEST)
    )]
    NoInstaller,
    /// A path, a URL or odd characters instead of a file name.
    #[cfg(windows)]
    #[error("the installer name {0:?} is not a plain file name")]
    BadName(String),
    /// A size no installer of ours comes near; it would be written to disk before the hash.
    #[cfg(windows)]
    #[error("latest.yml gives the installer {0} bytes")]
    TooLarge(u64),
}

impl Manifest {
    /// Reads the text of a [`MANIFEST`]. Entries of `files` without a usable hash or size are
    /// left out.
    pub fn parse(text: &str) -> Result<Self, ManifestError> {
        let mut version = None;
        let mut files = Vec::new();
        let mut in_files = false;
        let mut current: Option<PartialFile> = None;
        for line in text.lines() {
            let indented = line.starts_with([' ', '\t', '-']);
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if !indented {
                in_files = false;
                files.extend(current.take().and_then(PartialFile::finish));
                let Some((key, value)) = pair(trimmed) else {
                    continue;
                };
                match key {
                    "version" => version = Version::parse(&value).ok(),
                    "files" => in_files = true,
                    _ => {}
                }
                continue;
            }
            if !in_files {
                continue;
            }
            let item = trimmed
                .strip_prefix("- ")
                .or_else(|| trimmed.strip_prefix('-'));
            if let Some(item) = item {
                files.extend(current.take().and_then(PartialFile::finish));
                current = Some(PartialFile::default());
                if let (Some(file), Some((key, value))) = (&mut current, pair(item.trim())) {
                    file.set(key, value);
                }
            } else if let (Some(file), Some((key, value))) = (&mut current, pair(trimmed)) {
                file.set(key, value);
            }
        }
        files.extend(current.take().and_then(PartialFile::finish));
        let version = version.ok_or(ManifestError::Version)?;
        Ok(Self { version, files })
    }

    /// The installer: the first `.exe` of `files`, with its name and size checked and spaces
    /// turned into `-` as electron-updater does for the download.
    #[cfg(windows)]
    pub fn installer(&self) -> Result<ManifestFile, ManifestError> {
        let file = self
            .files
            .iter()
            .find(|f| f.url.to_ascii_lowercase().ends_with(".exe"))
            .ok_or(ManifestError::NoInstaller)?;
        if file.size > MAX_INSTALLER {
            return Err(ManifestError::TooLarge(file.size));
        }
        let name = file.url.replace(' ', "-");
        if !plain_file_name(&name) {
            return Err(ManifestError::BadName(file.url.clone()));
        }
        Ok(ManifestFile {
            url: name,
            ..file.clone()
        })
    }

    /// Whether the release has at least one package for Linux. Which one this copy came from is
    /// not known; the release page offers them all.
    #[cfg(target_os = "linux")]
    pub fn check_packages(&self) -> Result<(), ManifestError> {
        let package = |file: &ManifestFile| {
            plain_file_name(&file.url) && PACKAGES.iter().any(|end| file.url.ends_with(end))
        };
        if self.files.iter().any(package) {
            Ok(())
        } else {
            Err(ManifestError::NoInstaller)
        }
    }
}

/// A name that can only mean a file in one folder: no path, no drive, no URL, no query, nothing
/// Windows treats specially.
pub fn plain_file_name(name: &str) -> bool {
    let usable =
        |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+' | '(' | ')');
    !name.is_empty()
        && name.len() <= 200
        && name.chars().all(usable)
        && !name.starts_with('.')
        && !name.ends_with('.')
        && !name.contains("..")
}

#[derive(Default)]
struct PartialFile {
    url: Option<String>,
    sha512: Option<Vec<u8>>,
    size: Option<u64>,
}

impl PartialFile {
    fn set(&mut self, key: &str, value: String) {
        match key {
            "url" => self.url = Some(value),
            "sha512" => self.sha512 = STANDARD.decode(value.as_bytes()).ok(),
            "size" => self.size = value.parse().ok(),
            _ => {}
        }
    }

    fn finish(self) -> Option<ManifestFile> {
        let sha512 = self.sha512.filter(|h| h.len() == 64)?;
        Some(ManifestFile {
            url: self.url?,
            sha512,
            size: self.size?,
        })
    }
}

/// `key: value` with the value unquoted. `None` for a line without a colon.
fn pair(line: &str) -> Option<(&str, String)> {
    let (key, value) = line.split_once(':')?;
    Some((key.trim(), unquote(value.trim())))
}

fn unquote(value: &str) -> String {
    let quoted = |q: char| value.len() >= 2 && value.starts_with(q) && value.ends_with(q);
    if quoted('\'') {
        value[1..value.len() - 1].replace("''", "'")
    } else if quoted('"') {
        value[1..value.len() - 1].replace("\\\"", "\"")
    } else {
        // A comment after a plain value.
        value.split(" #").next().unwrap_or(value).trim().to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(byte: u8) -> String {
        STANDARD.encode([byte; 64])
    }

    #[test]
    fn reads_what_electron_builder_writes() {
        let text = format!(
            "version: 0.2.0-alpha.1\r\nfiles:\r\n  - url: Farscreen-Setup-0.2.0-alpha.1.exe\r\n    \
             sha512: {h}\r\n    size: 104857600\r\npath: Farscreen-Setup-0.2.0-alpha.1.exe\r\n\
             sha512: {h}\r\nreleaseDate: '2026-12-01T10:00:00.000Z'\r\n",
            h = hash(7)
        );
        let manifest = Manifest::parse(&text).expect("usable");
        assert_eq!(manifest.version.to_string(), "0.2.0-alpha.1");
        #[cfg(windows)]
        let installer = manifest.installer().expect("an installer");
        #[cfg(target_os = "linux")]
        let installer = &manifest.files[0];
        assert_eq!(installer.url, "Farscreen-Setup-0.2.0-alpha.1.exe");
        assert_eq!(installer.sha512, vec![7; 64]);
        assert_eq!(installer.size, 104_857_600);
    }

    /// As `scripts/release-linux.mjs` writes it, in one form or the other.
    #[cfg(target_os = "linux")]
    #[test]
    fn one_package_for_linux_is_enough() {
        let text = |file: &str| {
            let hash = hash(3);
            format!("version: 0.2.0\nfiles:\n  - url: {file}\n    sha512: {hash}\n    size: 9\n")
        };
        for file in [
            "farscreen_0.2.0_amd64.deb",
            "farscreen-0.2.0-1.x86_64.rpm",
            "farscreen-0.2.0-linux-x86_64.tar.gz",
        ] {
            let manifest = Manifest::parse(&text(file)).expect("readable");
            assert_eq!(manifest.check_packages(), Ok(()), "{file}");
        }
        for file in [
            "Farscreen-Setup-0.2.0.exe",
            "farscreen_0.2.0_amd64.deb.asc",
            "https://evil.example/farscreen_0.2.0_amd64.deb",
        ] {
            let manifest = Manifest::parse(&text(file)).expect("readable");
            let refused = Err(ManifestError::NoInstaller);
            assert_eq!(manifest.check_packages(), refused, "{file}");
        }
        assert_eq!(
            ManifestError::NoInstaller.to_string(),
            "latest-linux.yml lists no package with a name, SHA-512 and size"
        );
    }

    #[cfg(windows)]
    #[test]
    fn the_installer_is_the_first_exe_and_spaces_become_dashes() {
        let text = format!(
            "version: '1.0.0'\nfiles:\n  - url: Farscreen-1.0.0.zip\n    sha512: {a}\n    size: 5\n  \
             - url: \"Farscreen Setup 1.0.0.exe\"\n    sha512: {b}\n    size: 9\n    blockMapSize: 3\n",
            a = hash(1),
            b = hash(2)
        );
        let manifest = Manifest::parse(&text).expect("usable");
        assert_eq!(manifest.files.len(), 2);
        let installer = manifest.installer().expect("an installer");
        assert_eq!(installer.url, "Farscreen-Setup-1.0.0.exe");
        assert_eq!((installer.size, installer.sha512[0]), (9, 2));
    }

    #[test]
    fn refuses_what_it_cannot_check() {
        let no_size = format!(
            "version: 1.0.0\nfiles:\n  - url: a.exe\n    sha512: {}\n",
            hash(1)
        );
        let short_hash = "version: 1.0.0\nfiles:\n  - url: a.exe\n    sha512: AAAA\n    size: 1\n";
        // Only the old fields, which carry no size.
        let old = format!("version: 1.0.0\npath: a.exe\nsha512: {}\n", hash(1));
        for text in [no_size.as_str(), short_hash, old.as_str()] {
            let manifest = Manifest::parse(text).expect("readable");
            #[cfg(windows)]
            assert_eq!(
                manifest.installer(),
                Err(ManifestError::NoInstaller),
                "{text}"
            );
            assert!(manifest.files.is_empty(), "{text}");
        }
        assert_eq!(Manifest::parse("files:\n"), Err(ManifestError::Version));
        assert_eq!(
            Manifest::parse("version: soon\n"),
            Err(ManifestError::Version)
        );
    }

    #[cfg(windows)]
    #[test]
    fn an_installer_name_with_a_path_or_host_is_refused() {
        for name in [
            "https://evil.example/Farscreen-Setup.exe",
            "../Farscreen-Setup.exe",
            "sub/Farscreen-Setup.exe",
            "sub\\Farscreen-Setup.exe",
            "C:Farscreen-Setup.exe",
            "Farscreen-Setup.exe?x=1.exe",
            "Farscreen%2FSetup.exe",
        ] {
            let text = format!(
                "version: 1.0.0\nfiles:\n  - url: '{name}'\n    sha512: {}\n    size: 1\n",
                hash(1)
            );
            let manifest = Manifest::parse(&text).expect("readable");
            assert!(
                matches!(manifest.installer(), Err(ManifestError::BadName(_))),
                "{name}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn an_installer_above_the_ceiling_is_refused() {
        let text = |size: u64| {
            format!(
                "version: 1.0.0\nfiles:\n  - url: a.exe\n    sha512: {}\n    size: {size}\n",
                hash(1)
            )
        };
        let at = Manifest::parse(&text(MAX_INSTALLER)).expect("readable");
        assert_eq!(at.installer().map(|f| f.size), Ok(MAX_INSTALLER));
        let above = Manifest::parse(&text(MAX_INSTALLER + 1)).expect("readable");
        assert_eq!(
            above.installer(),
            Err(ManifestError::TooLarge(MAX_INSTALLER + 1))
        );
    }

    #[test]
    fn plain_names() {
        assert!(plain_file_name("Farscreen-Setup-0.2.0-alpha.1.exe"));
        assert!(!plain_file_name(""));
        assert!(!plain_file_name(".exe"));
        assert!(!plain_file_name("a..exe"));
        assert!(!plain_file_name("a b.exe"));
    }
}
