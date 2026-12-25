//! The file dialog: the FileChooser portal, which every desktop provides in its own look.

use super::bus::{Bus, NO_ANSWER, PORTAL, is_slow, portal_version, watch_owner};
use crate::seams::Picker;
use ashpd::WindowIdentifier;
use ashpd::desktop::ResponseError;
use ashpd::desktop::file_chooser::{FileFilter, SelectedFiles};
use farscreen_core::Task;
use farscreen_model::{ErrorCode, FarscreenError};
use std::path::PathBuf;
use url::Url;

const VIDEO: &str = "mp4 m4v mov mkv webm avi ts m2ts mts mpg mpeg wmv flv ogv 3gp";
const AUDIO: &str = "mp3 m4a aac flac wav ogg oga opus wma aiff aif ac3";
const IMAGE: &str = "jpg jpeg png gif webp bmp avif";

const NO_PORTAL: &str = "The desktop has no file dialog for Farscreen. Install xdg-desktop-portal and the portal of your desktop, or drop the files onto Farscreen.";
const FAILED: &str = "The desktop did not show the file dialog.";
const NOT_LOCAL: &str = "Farscreen can only send files that are on this computer.";

pub(crate) struct PortalDialog(pub Bus);

impl Picker for PortalDialog {
    fn pick(&self, owner: Option<isize>) -> Task<Result<Vec<PathBuf>, FarscreenError>> {
        let bus = self.0.clone();
        Box::pin(pick(bus, owner))
    }
}

/// Dropping this closes the dialog: the portal ends the requests of a connection that is gone.
async fn pick(bus: Bus, owner: Option<isize>) -> Result<Vec<PathBuf>, FarscreenError> {
    let missing = |e: zbus::Error| {
        tracing::warn!("no portal for a file dialog: {e}");
        let text = if is_slow(&e) { NO_ANSWER } else { NO_PORTAL };
        FarscreenError::new(ErrorCode::Unsupported, text)
    };
    let bus = bus.connect().await.map_err(missing)?;
    portal_version(&bus, "org.freedesktop.portal.FileChooser")
        .await
        .map_err(missing)?;
    let gone = watch_owner(&bus, PORTAL).await.map_err(missing)?;
    let request = SelectedFiles::open_file()
        .identifier(owner.and_then(parent))
        .title("Choose files to send")
        .modal(true)
        .multiple(true)
        .filters(filters())
        .connection(Some(bus))
        .send();
    // The user may take as long as they like, but not when nobody is left to answer.
    let answer = tokio::select! {
        answer = request => answer.and_then(|request| request.response()),
        () = gone => Err(ashpd::Error::NoResponse),
    };
    let files = match answer {
        Ok(files) => files,
        Err(ashpd::Error::Response(ResponseError::Cancelled)) => return Ok(Vec::new()),
        Err(e) => {
            tracing::warn!("file dialog failed: {e}");
            return Err(FarscreenError::new(ErrorCode::Internal, FAILED));
        }
    };
    let uris = files.uris();
    let paths: Vec<PathBuf> = uris.iter().filter_map(|u| local_path(u.as_str())).collect();
    if paths.is_empty() && !uris.is_empty() {
        return Err(FarscreenError::new(ErrorCode::Unsupported, NOT_LOCAL));
    }
    Ok(paths)
}

/// The X window the dialog belongs to.
fn parent(owner: isize) -> Option<WindowIdentifier> {
    let xid = std::ffi::c_ulong::try_from(owner).ok()?;
    (xid != 0).then(|| WindowIdentifier::from_xid(xid))
}

fn local_path(uri: &str) -> Option<PathBuf> {
    let url = Url::parse(uri).ok()?;
    if url.scheme() != "file" {
        return None;
    }
    url.to_file_path().ok()
}

/// The groups of the dialog on Windows, in the same order.
fn filters() -> [FileFilter; 5] {
    let group = |name: &str, extensions: &[&str]| {
        let all = extensions.iter().flat_map(|e| e.split(' '));
        all.fold(FileFilter::new(name), |f, e| f.glob(&any_case(e)))
    };
    [
        group("Video, music and pictures", &[VIDEO, AUDIO, IMAGE]),
        group("Video", &[VIDEO]),
        group("Music", &[AUDIO]),
        group("Pictures", &[IMAGE]),
        FileFilter::new("All files").glob("*"),
    ]
}

/// Portals compare patterns by case, and cameras write `.MP4`.
fn any_case(extension: &str) -> String {
    let mut out = String::from("*.");
    for c in extension.chars() {
        if c.is_ascii_alphabetic() {
            out.extend(['[', c, c.to_ascii_uppercase(), ']']);
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_match_any_case_and_only_local_files_are_taken() {
        assert_eq!(any_case("mp4"), "*.[mM][pP]4");
        assert_eq!(
            local_path("file:///home/a%20b/%C3%A4%23.mp4"),
            Some("/home/a b/ä#.mp4".into())
        );
        assert_eq!(local_path("smb://nas/films/a.mp4"), None);
        assert_eq!(local_path("nonsense"), None);
        assert_eq!(parent(0x1400005).unwrap().to_string(), "x11:1400005");
        assert!(parent(0).is_none());
    }
}
