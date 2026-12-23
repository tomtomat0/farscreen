//! The few calls of app itself to Linux: messages before there is a shell, the installed copy, the
//! signals that end a copy without a shell, and the end of the process.

use crate::app::ToCore;
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::os::fd::IntoRawFd;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicI32, Ordering::Relaxed};
use std::time::Duration;
use tokio::sync::{Notify, mpsc};

/// What the packages and the archive call the program. Cargo calls it `Farscreen`.
const INSTALLED_NAME: &str = "farscreen";
/// The name of this computer.
const HOST_NAME: &str = "/proc/sys/kernel/hostname";

/// Another copy holds the data folder, but not the instance: it was started without a window, or
/// in another session of the same user.
const OTHER_COPY: &str = "Another copy of Farscreen is still running. Quit it, then open \
                          Farscreen again.";

/// The copy that has the instance neither shows its panel nor ends.
pub const NO_ANSWER: &str = "Farscreen is already running, but it does not answer. End it, for \
                             example in the system monitor of your desktop, then open Farscreen \
                             again.";

/// What sessions say when the shell is told that the program has to end: at the end of the session
/// of the user, and also when somebody ends only Farscreen with a signal.
pub const SESSION_ENDS: &str = "Farscreen was closed.";
/// The sign-in entry could not be written.
pub const LOGIN_ITEM_FAILED: &str =
    "Farscreen could not change whether it starts when you sign in.";

/// The windows get their app id from the shell, and there is nothing else to name.
pub fn set_app_id() {}

/// Where the data folder of every profile is. Without a home, [`no_place`] ends the start.
pub fn data_home() -> PathBuf {
    farscreen_platform::config_home().unwrap_or_default()
}

/// What to tell a user without a folder for the settings. `/tmp` would not do: other users could make
/// the folder there first, and the keys of the paired devices are in it.
pub fn no_place(
    release: bool,
    data_dir: Option<&Path>,
    home: Option<&Path>,
) -> Option<&'static str> {
    // Only a development copy listens to `--data-dir`.
    let named = !release && data_dir.is_some();
    (!named && home.is_none()).then_some(
        "Farscreen has no place for its settings: this user has no home folder. Set HOME to a \
         folder that belongs to you, then open Farscreen again.",
    )
}

/// Farscreen was started as root in the home of somebody else.
pub const FOREIGN: &str = "Farscreen was started as the administrator, but its settings belong to \
                           another user, who could not use them afterwards. Start it without sudo.";

/// Whether root would write into the folder of another user, as with `sudo -E`. What root writes there
/// only root can read, so all settings would be gone at the next ordinary start.
pub fn is_foreign(data_dir: &Path, user: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    // It may not be there yet.
    let mut there = data_dir.ancestors().filter_map(|f| f.metadata().ok());
    user == 0 && there.next().is_some_and(|folder| folder.uid() != 0)
}

/// Tells that the settings could not be used and where they are now.
pub fn set_aside(file: &Path) -> String {
    format!(
        "Farscreen could not read its settings and starts with new ones. The old file is kept as {}.",
        file.display()
    )
}

/// The name of this computer as the kernel has it, without a domain.
pub fn computer_name() -> Option<String> {
    short_name(&std::fs::read_to_string(HOST_NAME).ok()?)
}

fn short_name(host: &str) -> Option<String> {
    let name = host.trim().split('.').next().unwrap_or_default();
    // What a computer without a name is called.
    (!matches!(name, "" | "localhost" | "(none)")).then(|| name.to_owned())
}

/// Why the data folder cannot be used.
pub fn lock_failed(data_dir: &Path, error: &std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::WouldBlock {
        return OTHER_COPY.into();
    }
    format!(
        "Farscreen cannot use its folder {}: {error}. The folder must belong to you, and the disk \
         must not be full.",
        data_dir.display()
    )
}

/// An error message that waits for the user. It is also written to standard error, as there may be
/// no display to show it on.
pub fn show_error(title: &str, text: &str) {
    eprintln!("{title}: {text}");
    if let Err(error) = farscreen_shell::show_message(title, text, true) {
        tracing::warn!("the message could not be shown: {error}");
    }
}

/// The same for something that is not an error.
pub fn show_info(title: &str, text: &str) {
    eprintln!("{title}: {text}");
    if let Err(error) = farscreen_shell::show_message(title, text, false) {
        tracing::warn!("the message could not be shown: {error}");
    }
}

/// The folder of this copy when a package or the archive put it there, which gives the program
/// another name than cargo does. Only whether there is one counts: updates are never installed by
/// Farscreen itself.
pub fn install_dir() -> Option<PathBuf> {
    installed(&std::env::current_exe().ok()?)
}

fn installed(exe: &Path) -> Option<PathBuf> {
    (exe.file_name() == Some(OsStr::new(INSTALLED_NAME)))
        .then(|| exe.parent().map(Path::to_owned))
        .flatten()
}

/// Ends the process at once. `exit` would first run what C and C++ libraries leave for the end,
/// while threads of GStreamer and WebKit may still use it.
pub fn end_process(code: i32) -> ! {
    let _ = std::io::stdout().flush();
    // SAFETY: always works.
    unsafe { libc::_exit(code) }
}

/// How glibc shares memory out. By itself it opens a heap for nearly every thread and keeps the
/// buffers of pictures in them, and what is freed there stays in pieces. After fifteen sessions with
/// 1080p60 that were 57 MB that nothing used, and 8 MB like this; sending costs the same processor
/// time. To be called before there is a second thread.
pub fn set_up_memory() {
    const HEAPS: libc::c_int = 2;
    /// A block from this size on is a mapping of its own, which goes back as soon as it is freed.
    const LARGE: libc::c_int = 1024 * 1024;
    // SAFETY: plain settings of the allocator.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, HEAPS);
        libc::mallopt(libc::M_MMAP_THRESHOLD, LARGE);
    }
}

/// When freed memory is given back, counted from the last thing that happened: once what the start or
/// a session needed is gone, again for a slow computer, and once more when the encoder that is kept for
/// a next session and the pages of a hidden window are gone too.
const GIVE_BACK: [Duration; 3] = [
    Duration::from_secs(15),
    Duration::from_secs(40),
    Duration::from_secs(80),
];

/// glibc keeps freed memory for the next time. That is several megabytes after the start and more
/// after a session, for a program that then waits in the tray for days. `news` says that something
/// happened, and `is_busy` that something still goes on. Never ends.
pub async fn give_memory_back(news: Rc<Notify>, is_busy: impl Fn() -> bool) {
    loop {
        news.notified().await;
        let mut waited = Duration::ZERO;
        while let Some(next) = GIVE_BACK.iter().find(|at| **at > waited) {
            let more = tokio::time::timeout(*next - waited, news.notified());
            if more.await.is_ok() {
                waited = Duration::ZERO;
                continue;
            }
            waited = *next;
            if !is_busy() {
                // SAFETY: may be called at any time, by any thread.
                unsafe { libc::malloc_trim(0) };
            }
        }
    }
}

/// The end that [`asked_to_end`] writes to.
static WAKE: AtomicI32 = AtomicI32::new(-1);

/// Only what a signal handler may do: one write, and `errno` as it was.
extern "C" fn asked_to_end(_: libc::c_int) {
    // SAFETY: `write` may be called here, and the byte outlives it. The descriptor stays open.
    unsafe {
        let errno = libc::__errno_location();
        let before = *errno;
        libc::write(WAKE.load(Relaxed), [0u8].as_ptr().cast(), 1);
        *errno = before;
    }
}

/// For a copy without a shell, which would otherwise notice them: SIGTERM, SIGINT and SIGHUP end it
/// in order. One that was ignored when we started, as `nohup` does, stays ignored.
pub fn quit_on_signals(to_core: mpsc::Sender<ToCore>) {
    let started = std::io::pipe().and_then(|(mut asked, wake)| {
        WAKE.store(wake.into_raw_fd(), Relaxed);
        std::thread::Builder::new()
            .name("signals".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                if asked.read_exact(&mut [0]).is_ok() {
                    tracing::info!("a signal asks Farscreen to end");
                    let _ = to_core.blocking_send(ToCore::Quit);
                }
            })
    });
    if let Err(error) = started {
        // They then end the process at once, as they do by default.
        return tracing::warn!("cannot wait for signals: {error}");
    }
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: both structs are plain data and outlive the calls; the handler only does what is
        // allowed in one.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(signal, std::ptr::null(), &mut action) == 0
                && action.sa_sigaction != libc::SIG_IGN
            {
                action = std::mem::zeroed();
                action.sa_sigaction = asked_to_end as *const () as usize;
                action.sa_flags = libc::SA_RESTART;
                libc::sigaction(signal, &action, std::ptr::null_mut());
            }
        }
    }
}

/// After the shell, which listened to the signals, has ended: the shutdown is under way and has a
/// watchdog, so a signal must not cut it off. At the end of a session one comes right behind the
/// word of the session manager. A second Ctrl+C still ends the program at once.
pub fn finish_despite_signals() {
    for signal in [libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: only changes what the signal does to us.
        unsafe { libc::signal(signal, libc::SIG_IGN) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;

    #[test]
    fn only_a_copy_with_the_installed_name_counts_as_installed() {
        let folder = |exe: &str| installed(Path::new(exe));
        assert_eq!(folder("/usr/bin/farscreen"), Some("/usr/bin".into()));
        let home = "/home/u/.local/bin/farscreen";
        assert_eq!(folder(home), Some("/home/u/.local/bin".into()));
        assert_eq!(folder("/home/u/farscreen/target/release/Farscreen"), None);
    }

    #[test]
    fn root_does_not_write_into_the_folder_of_somebody_else() {
        let ours = farscreen_core::testing::TempFolder::new();
        let new = ours.path().join("not/there/yet");
        // SAFETY: always succeeds.
        let user = unsafe { libc::geteuid() };
        assert_eq!(is_foreign(&new, 0), user != 0);
        assert!(!is_foreign(&new, 1000));
        assert!(!is_foreign(Path::new("/none/there"), 0));
        if user == 0 {
            std::os::unix::fs::chown(ours.path(), Some(1000), None).unwrap();
            assert!(is_foreign(&new, 0));
        }
    }

    #[test]
    fn a_user_without_a_home_is_told() {
        let some = Some(Path::new("/home/u/.config"));
        assert_eq!(no_place(true, None, some), None);
        assert_eq!(no_place(false, some, None), None);
        assert!(no_place(false, None, None).is_some());
        assert!(no_place(true, some, None).is_some());
    }

    #[test]
    fn only_a_held_lock_means_another_copy() {
        let folder = Path::new("/home/u/.config/Farscreen");
        let text = |kind: ErrorKind| lock_failed(folder, &kind.into());
        assert_eq!(text(ErrorKind::WouldBlock), OTHER_COPY);
        for kind in [ErrorKind::PermissionDenied, ErrorKind::StorageFull] {
            let text = text(kind);
            assert!(text.contains("/home/u/.config/Farscreen"), "{text}");
            assert!(!text.contains("copy"), "{text}");
        }
    }

    /// Not while something is sent, and after every change anew. What glibc does cannot be seen here;
    /// `tests/memory.rs` measures it.
    #[tokio::test(flavor = "local", start_paused = true)]
    async fn memory_is_given_back_once_it_is_quiet() {
        let news = Rc::new(Notify::new());
        let asked = Rc::new(std::cell::Cell::new(0));
        let count = asked.clone();
        let task = tokio::task::spawn_local(give_memory_back(news.clone(), move || {
            count.set(count.get() + 1);
            true
        }));
        let after = async |seconds: u64| {
            tokio::time::sleep(Duration::from_secs(seconds)).await;
            asked.get()
        };
        assert_eq!(after(1000).await, 0);
        news.notify_one();
        assert_eq!(after(10).await, 0);
        news.notify_one();
        assert_eq!(after(10).await, 0, "counted from the last news");
        assert_eq!(after(10).await, 1);
        assert_eq!(after(1000).await, 3);
        news.notify_one();
        assert_eq!(after(1000).await, 6);
        task.abort();
    }

    #[test]
    fn the_name_of_the_computer_has_no_domain() {
        assert_eq!(short_name("study\n").as_deref(), Some("study"));
        assert_eq!(short_name("study.example.org\n").as_deref(), Some("study"));
        for none in ["", "\n", "localhost\n", "localhost.localdomain", "(none)"] {
            assert_eq!(short_name(none), None, "{none:?}");
        }
    }
}
