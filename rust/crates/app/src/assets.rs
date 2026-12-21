//! The files of `dist/` (4.1): built into a release build by `build.rs`, read from disk in a
//! development copy.

use crate::profile::Profile;
use std::borrow::Cow;
use std::rc::Rc;

// `static FILES: &[(&str, &[u8])]`, empty unless the build embeds the files.
include!(concat!(env!("OUT_DIR"), "/assets.rs"));

/// Icons and the pages of the panel and the settings window.
pub enum ShellFiles {
    Embedded(farscreen_shell::EmbeddedAssets),
    Folder(farscreen_shell::FolderAssets),
}

impl ShellFiles {
    /// Embedded in a release build, otherwise read from `dist/`.
    pub fn new(profile: &Profile) -> Self {
        match &profile.dist {
            Some(dist) if FILES.is_empty() => {
                Self::Folder(farscreen_shell::FolderAssets(dist.clone()))
            }
            _ => Self::Embedded(farscreen_shell::EmbeddedAssets(FILES)),
        }
    }
}

impl farscreen_shell::Assets for ShellFiles {
    fn read(&self, path: &str) -> Option<Cow<'static, [u8]>> {
        match self {
            Self::Embedded(files) => files.read(path),
            Self::Folder(folder) => folder.read(path),
        }
    }
}

/// The pages other devices open.
pub fn server_files(profile: &Profile) -> Rc<dyn farscreen_server::Assets> {
    match &profile.dist {
        Some(dist) if FILES.is_empty() => Rc::new(farscreen_server::FolderAssets::new(dist)),
        _ => Rc::new(farscreen_server::StaticAssets::new(FILES)),
    }
}
