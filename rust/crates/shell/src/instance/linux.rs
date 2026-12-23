//! A locked file and a socket beside it, in the folder of the user session. The lock goes with the
//! process that holds it, however it ends, so a crash leaves nothing that keeps the next start away.
//! It works without a session bus.

use std::{
    env,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read, Write},
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    time::{Duration, Instant},
};

use super::{FIRST_COPY_START, Instance};
use crate::error::{Result, ShellError};

const SHOW: &str = "show";
const DONE: &[u8] = b"ok";
/// Longest wait for a second copy that connected and says nothing.
const REQUEST_LIMIT: Duration = Duration::from_millis(500);
/// How long a copy that is ending may keep the next one waiting: a little more than the program gives
/// itself for its end.
const LEAVING_LIMIT: Duration = Duration::from_secs(15);
const LOOK_AGAIN: Duration = Duration::from_millis(50);

/// The instances of this process, for the shell that comes later. A list, as tests have several.
static LISTENING: Mutex<Vec<(String, Arc<Listening>)>> = Mutex::new(Vec::new());

/// Where a second copy asks.
pub(crate) struct Listening {
    listener: UnixListener,
    path: PathBuf,
    /// This copy is ending and answers nobody any more, so that the next one takes over.
    leaving: AtomicBool,
}

/// What a second copy hears.
enum Answer {
    Shown,
    /// Somebody took the call and says nothing.
    Silent(io::Error),
    /// Nobody is there: not yet, or not any more.
    Gone(io::Error),
}

pub struct InstanceGuard {
    name: String,
    socket: PathBuf,
    /// Last: the socket is gone before another copy may take over.
    _lock: File,
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        listening().retain(|(name, _)| *name != self.name);
        let _ = fs::remove_file(&self.socket);
    }
}

/// `name` must match `ShellOptions::instance_name`. Use another one for development builds.
pub fn acquire_instance(name: &str) -> Result<Instance> {
    acquire_in(&runtime_folder()?, name, FIRST_COPY_START, LEAVING_LIMIT)
}

/// Waits `patience` for an answer, and `limit` for the end of a copy that gives none because it is
/// ending.
fn acquire_in(folder: &Path, name: &str, patience: Duration, limit: Duration) -> Result<Instance> {
    let failed = |e: io::Error| ShellError::system("the lock of this program did not work", e);
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(folder.join(format!("{name}.lock")))
        .map_err(failed)?;
    let socket = folder.join(format!("{name}.sock"));
    let started = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) => return Err(failed(e)),
        }
        match ask(&socket, patience) {
            Answer::Shown => return Ok(Instance::Second { asked: true }),
            // It is between its lock and its socket, or it is ending.
            Answer::Gone(_) if started.elapsed() < limit => std::thread::sleep(LOOK_AGAIN),
            Answer::Gone(e) | Answer::Silent(e) => {
                tracing::warn!(%e, "the running copy does not answer");
                return Ok(Instance::Second { asked: false });
            }
        }
    }
    // Left behind by a copy that crashed; we hold the lock.
    let _ = fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).map_err(failed)?;
    listener.set_nonblocking(true).map_err(failed)?;
    let here = Listening {
        listener,
        path: socket.clone(),
        leaving: AtomicBool::new(false),
    };
    listening().push((name.to_owned(), Arc::new(here)));
    Ok(Instance::First(InstanceGuard {
        name: name.to_owned(),
        socket,
        _lock: lock,
    }))
}

fn listening() -> MutexGuard<'static, Vec<(String, Arc<Listening>)>> {
    LISTENING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Requests wait here until the shell takes them.
pub(crate) fn listener(name: &str) -> Option<Arc<Listening>> {
    let all = listening();
    all.iter().find(|(n, _)| n == name).map(|(_, l)| l.clone())
}

/// Asks the first copy for its panel and waits for its answer.
fn ask(socket: &Path, patience: Duration) -> Answer {
    let mut stream = match UnixStream::connect(socket) {
        Ok(stream) => stream,
        Err(e) => return Answer::Gone(e),
    };
    match talk(&mut stream, patience) {
        Ok(answer) if answer == DONE => Answer::Shown,
        Ok(_) => Answer::Silent(io::ErrorKind::InvalidData.into()),
        // What a time limit of a socket reports.
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Answer::Silent(e),
        Err(e) => Answer::Gone(e),
    }
}

fn talk(stream: &mut UnixStream, patience: Duration) -> io::Result<[u8; DONE.len()]> {
    stream.set_read_timeout(Some(patience))?;
    stream.set_write_timeout(Some(REQUEST_LIMIT))?;
    // The desktop gave this copy the right to open a window; the first one needs it to come to the
    // front. X11 calls it startup id.
    let token = ["XDG_ACTIVATION_TOKEN", "DESKTOP_STARTUP_ID"]
        .iter()
        .find_map(|name| env::var(name).ok().filter(|t| !t.is_empty()))
        .unwrap_or_default();
    stream.write_all(format!("{SHOW}\n{token}").as_bytes())?;
    stream.shutdown(std::net::Shutdown::Write)?;
    let mut answer = [0; DONE.len()];
    stream.read_exact(&mut answer)?;
    Ok(answer)
}

impl Listening {
    pub fn socket(&self) -> &UnixListener {
        &self.listener
    }

    /// From any thread. Whoever asked already hears nothing, and tries again.
    pub fn leave(&self) {
        // The lock is still ours, so this is not the socket of another copy.
        if !self.leaving.swap(true, SeqCst) {
            let _ = fs::remove_file(&self.path);
        }
        while self.listener.accept().is_ok() {}
    }

    /// Answers the next request; its token, or `None` when no more wait.
    pub fn next(&self) -> Option<Option<String>> {
        loop {
            let (stream, _) = self.listener.accept().ok()?;
            if self.leaving.load(SeqCst) {
                continue;
            }
            match answer(stream) {
                Ok(token) => return Some(token),
                Err(e) => tracing::warn!(%e, "a second copy asked for something unknown"),
            }
        }
    }
}

fn answer(mut stream: UnixStream) -> io::Result<Option<String>> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(REQUEST_LIMIT))?;
    stream.set_write_timeout(Some(REQUEST_LIMIT))?;
    let mut text = String::new();
    (&stream).take(4096).read_to_string(&mut text)?;
    let mut lines = text.lines();
    if lines.next() != Some(SHOW) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let token = lines.next().map(str::to_owned);
    stream.write_all(DONE)?;
    Ok(token.filter(|t| !t.is_empty()))
}

/// `XDG_RUNTIME_DIR` belongs to the user alone and is emptied when the session ends. Where it is
/// missing, a folder of our own in the temporary folder does it.
fn runtime_folder() -> Result<PathBuf> {
    // SAFETY: always succeeds.
    let user = unsafe { libc::getuid() };
    let named = env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let usual = PathBuf::from(format!("/run/user/{user}"));
    for folder in named.into_iter().chain([usual]) {
        if folder.is_absolute()
            && fs::metadata(&folder).is_ok_and(|m| m.is_dir() && m.uid() == user)
        {
            return Ok(folder);
        }
    }
    own_folder(&env::temp_dir().join(format!("farscreen-{user}")), user)
}

/// Everybody may write to the temporary folder, so only a real folder that nobody else can use counts.
fn own_folder(folder: &Path, user: u32) -> Result<PathBuf> {
    let failed = |e| ShellError::DataFolder(folder.to_owned(), e);
    match fs::DirBuilder::new().mode(0o700).create(folder) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(failed(e)),
        _ => {}
    }
    let found = fs::symlink_metadata(folder).map_err(failed)?;
    if !found.is_dir() || found.uid() != user || found.mode() & 0o077 != 0 {
        return Err(failed(io::ErrorKind::PermissionDenied.into()));
    }
    Ok(folder.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::fs::PermissionsExt, thread};

    struct Folder(PathBuf);

    impl Folder {
        fn new(test: &str) -> Self {
            let name = format!("farscreen-instance-{}-{test}", std::process::id());
            let folder = env::temp_dir().join(name);
            fs::create_dir_all(&folder).unwrap();
            Self(folder)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const SHORT: Duration = Duration::from_millis(300);
    const LONG: Duration = Duration::from_secs(5);

    #[test]
    fn the_second_copy_asks_the_first() {
        let folder = Folder::new("ask");
        let Ok(Instance::First(guard)) = acquire_in(&folder.0, "one", SHORT, SHORT) else {
            panic!("not the first");
        };
        // Another name is another program.
        let other = acquire_in(&folder.0, "two", SHORT, SHORT);
        assert!(matches!(other, Ok(Instance::First(_))));

        // Nobody answers before the shell runs.
        let second = acquire_in(&folder.0, "one", SHORT, SHORT).unwrap();
        assert!(matches!(second, Instance::Second { asked: false }));

        let listening = listener("one").unwrap();
        while listening.next().is_some() {} // what the one above left
        let at = folder.0.clone();
        let second = thread::spawn(move || acquire_in(&at, "one", LONG, LONG));
        let deadline = Instant::now() + Duration::from_secs(5);
        while listening.next().is_none() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        let second = second.join().unwrap().unwrap();
        assert!(matches!(second, Instance::Second { asked: true }));

        drop(guard);
        assert!(listener("one").is_none());
        let next = acquire_in(&folder.0, "one", SHORT, SHORT);
        assert!(matches!(next, Ok(Instance::First(_))));
    }

    /// The user quits and starts Farscreen again at once.
    #[test]
    fn the_copy_after_one_that_is_ending_takes_over() {
        let folder = Folder::new("leaving");
        let Ok(Instance::First(guard)) = acquire_in(&folder.0, "end", SHORT, SHORT) else {
            panic!("not the first");
        };
        let listening = listener("end").unwrap();
        // This one asks before the end begins, and nobody has answered yet.
        let at = folder.0.clone();
        let next = thread::spawn(move || acquire_in(&at, "end", LONG, LONG));
        thread::sleep(Duration::from_millis(100));
        listening.leave();
        assert!(listening.next().is_none());
        // Without an end the one that waits says so.
        let other = acquire_in(&folder.0, "end", SHORT, SHORT).unwrap();
        assert!(matches!(other, Instance::Second { asked: false }));
        assert!(!next.is_finished());
        drop(guard);
        let next = next.join().unwrap().unwrap();
        assert!(matches!(next, Instance::First(_)));
        assert!(listener("end").is_some() && folder.0.join("end.sock").exists());
    }

    /// The lock file and the socket of a crashed copy are still there, but nobody holds the lock.
    #[test]
    fn a_crash_keeps_nobody_away() {
        let folder = Folder::new("crash");
        fs::write(folder.0.join("one.lock"), "").unwrap();
        drop(UnixListener::bind(folder.0.join("one.sock")).unwrap());
        let next = acquire_in(&folder.0, "one", SHORT, SHORT);
        assert!(matches!(next, Ok(Instance::First(_))));
    }

    #[test]
    fn a_folder_that_others_can_use_is_refused() {
        let folder = Folder::new("open");
        // SAFETY: always succeeds.
        let user = unsafe { libc::getuid() };
        let ours = folder.0.join("ours");
        assert!(own_folder(&ours, user).is_ok());
        assert!(own_folder(&ours, user).is_ok());
        fs::set_permissions(&ours, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(own_folder(&ours, user).is_err());
        let link = folder.0.join("link");
        std::os::unix::fs::symlink(folder.0.join("elsewhere"), &link).unwrap();
        assert!(own_folder(&link, user).is_err());
        assert!(own_folder(&folder.0.join("other"), user + 1).is_err());
    }
}
