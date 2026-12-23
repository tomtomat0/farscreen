//! The program file of this copy. A package or the archive puts a new one in its place while
//! Farscreen runs, and the running copy stays the old one until it ends.

use std::path::{Path, PathBuf};
use std::{env, io, process};

/// What the updater asks about the program, and does with it.
pub trait Program {
    /// Where the new file is, once this copy's own one was replaced.
    fn replaced(&self) -> Option<PathBuf>;
    /// Starts it as the next copy. That one waits for the end of this one, and opens the panel.
    fn start(&self, file: &Path) -> io::Result<()>;
}

/// The one that really runs.
pub struct OwnProgram;

impl Program for OwnProgram {
    fn replaced(&self) -> Option<PathBuf> {
        newer(&env::current_exe().ok()?, Path::is_file)
    }

    fn start(&self, file: &Path) -> io::Result<()> {
        // Those of this start, for a development copy; how it opens was for then.
        let old = ["--hidden", "--show-panel", "--updated"];
        let kept = env::args_os()
            .skip(1)
            .filter(|word| !old.iter().any(|old| word == old));
        process::Command::new(file)
            .args(kept)
            .arg("--show-panel")
            .spawn()
            .map(drop)
    }
}

/// The kernel adds " (deleted)" to the name of a file that is gone, and a new one has the old name.
fn newer(exe: &Path, is_file: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let name = Path::new(exe.to_str()?.strip_suffix(" (deleted)")?);
    (!is_file(exe) && is_file(name)).then(|| name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_file_in_the_place_of_ours_is_seen() {
        let look = |exe: &str, there: &[&str]| {
            newer(Path::new(exe), |p| there.iter().any(|t| p == Path::new(t)))
        };
        let ours = "/usr/bin/farscreen";
        let gone = "/usr/bin/farscreen (deleted)";
        assert_eq!(look(ours, &[ours]), None);
        assert_eq!(look(gone, &[ours]), Some(ours.into()));
        assert_eq!(look(gone, &[]), None, "removed, or not there yet");
        assert_eq!(look(gone, &[gone, ours]), None, "a file really named so");
    }
}
