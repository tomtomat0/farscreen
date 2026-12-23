//! The real [`Store`]: one JSON file, written atomically a little after each change.

use crate::file::{self, Contents};
#[cfg(target_os = "linux")]
use crate::private::{create_file, make_folder};
use crate::seal::{OsCrypt, Sealer};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use farscreen_core::{
    Events, PinnedReceiver, Result, SettingsChanged, Store, StoredCredential, Task, blocking,
    spawn_logged,
};
use farscreen_model::{ErrorCode, FarscreenError, Settings, SettingsPatch};
use serde_json::{Map, Value};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::Duration;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::time::{Instant, sleep_until};

/// Delay between a change and the write.
pub const DEBOUNCE: Duration = Duration::from_millis(300);
/// Wait after a failed write before the next try.
const RETRY: Duration = Duration::from_secs(5);
/// Tries to replace the file; virus scanners briefly hold fresh files open on Windows.
const RENAME_TRIES: u32 = 4;
const SAVE_FAILED: &str = "Farscreen could not save its settings.";

/// How a [`JsonStore`] is made.
pub struct StoreOptions {
    /// The settings file, normally `<data>\farscreen.json`.
    pub file: PathBuf,
    /// Shown as the device name until the user picks another one.
    pub computer_name: String,
    /// Seals credentials, normally an [`OsCrypt`] for the data folder.
    pub sealer: Rc<dyn Sealer>,
    /// Delay between a change and the write, [`DEBOUNCE`] outside tests.
    pub debounce: Duration,
}

/// `farscreen.json`, kept in memory and saved [`DEBOUNCE`] after a change, or at once by `flush`.
///
/// Reading happens in [`open`](JsonStore::open), on the calling thread, as at the start today.
/// Writing runs on the blocking pool from a task that is started at the first change, so a
/// store that is changed or flushed must live inside the core runtime (`core::local_runtime`).
/// Changes that were not flushed are lost when the store is dropped.
pub struct JsonStore {
    inner: Rc<Inner>,
}

struct Inner {
    /// Handed to the writer task, which must not keep the store alive.
    me: Weak<Inner>,
    file: PathBuf,
    computer_name: String,
    sealer: Rc<dyn Sealer>,
    debounce: Duration,
    data: RefCell<Data>,
    /// Counts changes; `saved` is the last one on disk.
    revision: Cell<u64>,
    saved: Cell<u64>,
    writer: RefCell<Option<Writer>>,
    events: Events<SettingsChanged>,
    /// The settings file that could not be used, under its new name.
    #[cfg(target_os = "linux")]
    set_aside: Option<PathBuf>,
}

struct Data {
    settings: Rc<Settings>,
    /// Sealed secrets as stored, base64. Kept even when they cannot be opened now.
    sealed: BTreeMap<String, String>,
    /// Secrets opened or set in this run. Without a sealer they live here only.
    open: BTreeMap<String, StoredCredential>,
    pinned: Vec<PinnedReceiver>,
    values: Map<String, Value>,
    extra: Map<String, Value>,
    warned_plain: bool,
}

/// The mailbox of the one task that writes the file, so two writes never overlap.
#[derive(Clone)]
struct Writer {
    changed: Rc<Notify>,
    flushes: mpsc::Sender<oneshot::Sender<Result<()>>>,
}

impl JsonStore {
    /// `<data>\farscreen.json` with secrets sealed like Electron's, key in `<data>\Local State`,
    /// on Linux in `<data>/secret.key`.
    pub fn open(data_dir: &Path, computer_name: &str) -> Rc<Self> {
        Self::with_options(StoreOptions {
            file: data_dir.join(crate::FILE_NAME),
            computer_name: computer_name.to_owned(),
            sealer: Rc::new(OsCrypt::new(data_dir)),
            debounce: DEBOUNCE,
        })
    }

    /// Reads the file now. A missing file gives defaults; a damaged one is renamed to
    /// `farscreen.json.bad` and defaults are used. On Linux the same is done with one that cannot be
    /// read.
    pub fn with_options(options: StoreOptions) -> Rc<Self> {
        let computer_name = match options.computer_name.trim() {
            "" => "Computer".to_owned(),
            name => name.to_owned(),
        };
        #[cfg(windows)]
        let contents = load(&options.file);
        #[cfg(target_os = "linux")]
        let (contents, set_aside) = load(&options.file);
        let settings = with_name(Settings::normalise(&contents.settings), &computer_name);
        let data = Data {
            settings: Rc::new(settings),
            sealed: contents.credentials,
            open: BTreeMap::new(),
            pinned: contents.pinned,
            values: contents.values,
            extra: contents.extra,
            warned_plain: false,
        };
        Rc::new(Self {
            inner: Rc::new_cyclic(|me| Inner {
                me: me.clone(),
                file: options.file,
                computer_name,
                sealer: options.sealer,
                debounce: options.debounce,
                data: RefCell::new(data),
                revision: Cell::new(0),
                saved: Cell::new(0),
                writer: RefCell::new(None),
                events: Events::new(),
                #[cfg(target_os = "linux")]
                set_aside,
            }),
        })
    }

    /// Where the settings file is now when it could not be used at the start.
    #[cfg(target_os = "linux")]
    pub fn set_aside(&self) -> Option<&Path> {
        self.inner.set_aside.as_deref()
    }

    /// The settings file.
    pub fn file(&self) -> &Path {
        &self.inner.file
    }
}

/// The contents, and where the file is now if it could not be used. One that cannot be read, such as
/// one that a start as root has written, must not make way for the defaults without a copy: the
/// folder is ours, so the next save would replace it.
#[cfg(target_os = "linux")]
fn load(path: &Path) -> (Contents, Option<PathBuf>) {
    crate::private::close_to_others(path);
    let why = match fs::read(path) {
        Ok(text) => match file::parse(&text) {
            Some(contents) => return (contents, None),
            None => "it is damaged".to_owned(),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Default::default(),
        Err(error) => error.to_string(),
    };
    tracing::error!("could not use the settings file; a copy is kept and defaults are used: {why}");
    let mut bad = path.as_os_str().to_owned();
    bad.push(".bad");
    let kept = fs::rename(path, &bad)
        .inspect_err(|error| tracing::warn!("could not keep a copy: {error}"))
        .is_ok();
    (Contents::default(), kept.then(|| bad.into()))
}

#[cfg(windows)]
fn load(path: &Path) -> Contents {
    let text = match fs::read(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Contents::default(),
        Err(error) => {
            tracing::error!("could not read settings; using defaults: {error}");
            return Contents::default();
        }
    };
    if let Some(contents) = file::parse(&text) {
        return contents;
    }
    tracing::error!("settings file is damaged; a copy was kept and defaults are used");
    let mut bad = path.as_os_str().to_owned();
    bad.push(".bad");
    if let Err(error) = fs::rename(path, &bad) {
        tracing::warn!("could not keep a copy of the damaged file: {error}");
    }
    Contents::default()
}

fn with_name(settings: Settings, computer_name: &str) -> Settings {
    if settings.device_name.is_empty() {
        Settings {
            device_name: computer_name.to_owned(),
            ..settings
        }
    } else {
        settings
    }
}

impl Inner {
    fn replace_settings(&self, next: Settings) {
        let next = with_name(next, &self.computer_name);
        let current = self.data.borrow().settings.clone();
        let changed = current.changed_keys(&next);
        if changed.is_empty() {
            return;
        }
        let settings = Rc::new(next);
        self.data.borrow_mut().settings = settings.clone();
        self.touch();
        self.events.emit(SettingsChanged {
            settings,
            changed: changed.into(),
        });
    }

    /// Seals a credential, or warns once that it stays in memory.
    fn seal(&self, receiver_id: &str, credential: &StoredCredential) {
        if self.sealer.available() {
            match self.sealer.seal(&file::credential_json(credential)) {
                Ok(sealed) => {
                    let sealed = STANDARD.encode(sealed);
                    let mut data = self.data.borrow_mut();
                    data.sealed.insert(receiver_id.to_owned(), sealed);
                    return;
                }
                Err(error) => tracing::warn!("could not encrypt a credential: {error}"),
            }
        }
        let mut data = self.data.borrow_mut();
        if !data.warned_plain {
            data.warned_plain = true;
            tracing::warn!("encryption is unavailable; passwords are kept until Farscreen quits");
        }
    }

    fn touch(&self) {
        self.revision.set(self.revision.get() + 1);
        self.writer().changed.notify_one();
    }

    fn dirty(&self) -> bool {
        self.revision.get() != self.saved.get()
    }

    /// The writer task, started on first use.
    fn writer(&self) -> Writer {
        if let Some(writer) = self.writer.borrow().clone() {
            return writer;
        }
        let (flushes, requests) = mpsc::channel(16);
        let writer = Writer {
            changed: Rc::new(Notify::new()),
            flushes,
        };
        *self.writer.borrow_mut() = Some(writer.clone());
        let task = run_writer(
            self.me.clone(),
            writer.changed.clone(),
            requests,
            self.debounce,
            self.file.clone(),
        );
        spawn_logged("settings file", async move {
            task.await;
            Ok(())
        });
        writer
    }

    /// The revision and text to write, or `None` when the file is up to date.
    fn snapshot(&self) -> Result<Option<(u64, Vec<u8>)>> {
        if !self.dirty() {
            return Ok(None);
        }
        // Try again to seal credentials that could not be sealed when they were set.
        let unsealed: Vec<(String, StoredCredential)> = {
            let data = self.data.borrow();
            data.open
                .iter()
                .filter(|(id, _)| !data.sealed.contains_key(*id))
                .map(|(id, c)| (id.clone(), c.clone()))
                .collect()
        };
        for (id, credential) in &unsealed {
            self.seal(id, credential);
        }
        let revision = self.revision.get();
        let data = self.data.borrow();
        let text = file::serialise(
            &data.settings,
            &self.computer_name,
            &data.sealed,
            &data.pinned,
            &data.values,
            &data.extra,
        )
        .map_err(|error| {
            FarscreenError::new(ErrorCode::Internal, SAVE_FAILED).with_source(error)
        })?;
        Ok(Some((revision, text)))
    }
}

/// The one task that writes. A change waits for the debounce, a flush request writes at once;
/// both write only when something changed, and one write ends before the next begins.
async fn run_writer(
    inner: Weak<Inner>,
    changed: Rc<Notify>,
    mut requests: mpsc::Receiver<oneshot::Sender<Result<()>>>,
    debounce: Duration,
    path: PathBuf,
) {
    let mut due: Option<Instant> = None;
    loop {
        let mut waiting = Vec::new();
        tokio::select! {
            biased;
            request = requests.recv() => match request {
                Some(reply) => waiting.push(reply),
                None => return,
            },
            () = changed.notified() => {
                // Like the TypeScript timer: later changes do not push the write back.
                due.get_or_insert_with(|| Instant::now() + debounce);
                continue;
            }
            () = sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => {}
        }
        while let Ok(reply) = requests.try_recv() {
            waiting.push(reply);
        }
        due = None;
        let Some(store) = inner.upgrade() else {
            return;
        };
        let job = store.snapshot();
        drop(store);
        let result = match job {
            Ok(None) => Ok(()),
            Ok(Some((revision, text))) => {
                let written = blocking({
                    let path = path.clone();
                    move || write_file(&path, &text)
                })
                .await;
                match (&written, inner.upgrade()) {
                    (Ok(()), Some(store)) => {
                        store.saved.set(revision.max(store.saved.get()));
                    }
                    (Err(error), _) => {
                        tracing::error!("could not save settings: {error}");
                        due = Some(Instant::now() + RETRY);
                    }
                    (Ok(()), None) => {}
                }
                written
            }
            Err(error) => Err(error),
        };
        for reply in waiting {
            let answer = match &result {
                Ok(()) => Ok(()),
                Err(error) => Err(FarscreenError::new(error.code, error.message.clone())),
            };
            let _ = reply.send(answer);
        }
    }
}

#[cfg(windows)]
fn make_folder(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)
}

#[cfg(windows)]
fn create_file(path: &Path) -> io::Result<fs::File> {
    fs::File::create(path)
}

/// Writes a temporary file beside the real one and renames it over it. On Linux both are for the
/// owner only from the first byte.
fn write_file(path: &Path, text: &[u8]) -> Result<()> {
    let mut temp = path.as_os_str().to_owned();
    temp.push(".tmp");
    let temp = PathBuf::from(temp);
    let written = (|| {
        if let Some(parent) = path.parent() {
            make_folder(parent)?;
        }
        let mut file = create_file(&temp)?;
        file.write_all(text)?;
        file.sync_all()?;
        drop(file);
        replace_file(&temp, path)
    })();
    written.map_err(|error| {
        let _ = fs::remove_file(&temp);
        FarscreenError::new(ErrorCode::Internal, SAVE_FAILED).with_source(error)
    })
}

fn replace_file(temp: &Path, path: &Path) -> io::Result<()> {
    let mut attempt = 1;
    loop {
        match fs::rename(temp, path) {
            Ok(()) => return Ok(()),
            // Access denied, sharing violation, lock violation.
            Err(error)
                if cfg!(windows)
                    && attempt < RENAME_TRIES
                    && matches!(error.raw_os_error(), Some(5 | 32 | 33)) =>
            {
                std::thread::sleep(Duration::from_millis(20 * u64::from(attempt)));
                attempt += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

impl Store for JsonStore {
    fn settings(&self) -> Rc<Settings> {
        self.inner.data.borrow().settings.clone()
    }

    fn update_settings(&self, patch: SettingsPatch) -> Result<()> {
        patch.check()?;
        let next = self.settings().merged(&patch.0);
        self.inner.replace_settings(next);
        Ok(())
    }

    fn reset_settings(&self) {
        let next = self.settings().reset();
        self.inner.replace_settings(next);
    }

    fn credential(&self, receiver_id: &str) -> Option<StoredCredential> {
        let sealed = {
            let data = self.inner.data.borrow();
            if let Some(known) = data.open.get(receiver_id) {
                return Some(known.clone());
            }
            data.sealed.get(receiver_id)?.clone()
        };
        if !self.inner.sealer.available() {
            return None;
        }
        let opened = STANDARD
            .decode(sealed)
            .map_err(|error| error.to_string())
            .and_then(|bytes| self.inner.sealer.open(&bytes).map_err(|e| e.to_string()));
        match opened {
            Ok(plain) => {
                let credential = file::read_credential(&plain)?;
                let mut data = self.inner.data.borrow_mut();
                data.open.insert(receiver_id.to_owned(), credential.clone());
                Some(credential)
            }
            Err(error) => {
                tracing::warn!("stored credential for {receiver_id} cannot be read: {error}");
                None
            }
        }
    }

    fn set_credential(&self, receiver_id: &str, credential: Option<StoredCredential>) {
        {
            let mut data = self.inner.data.borrow_mut();
            data.sealed.remove(receiver_id);
            match &credential {
                Some(credential) => data.open.insert(receiver_id.to_owned(), credential.clone()),
                None => data.open.remove(receiver_id),
            };
        }
        if let Some(credential) = &credential {
            self.inner.seal(receiver_id, credential);
        }
        self.inner.touch();
    }

    fn pinned(&self) -> Vec<PinnedReceiver> {
        self.inner.data.borrow().pinned.clone()
    }

    fn set_pinned(&self, pinned: Vec<PinnedReceiver>) {
        self.inner.data.borrow_mut().pinned = pinned;
        self.inner.touch();
    }

    fn value(&self, key: &str) -> Option<Value> {
        self.inner.data.borrow().values.get(key).cloned()
    }

    fn set_value(&self, key: &str, value: Option<Value>) {
        {
            let mut data = self.inner.data.borrow_mut();
            match value {
                Some(value) => data.values.insert(key.to_owned(), value),
                None => data.values.remove(key),
            };
        }
        self.inner.touch();
    }

    fn flush(&self) -> Task<Result<()>> {
        let inner = self.inner.clone();
        Box::pin(async move {
            let writer = inner.writer.borrow().clone();
            let Some(writer) = writer else {
                // Nothing changed in this run, so nothing was ever written or is being written.
                return Ok(());
            };
            let (reply, answer) = oneshot::channel();
            let gone = || FarscreenError::new(ErrorCode::Internal, SAVE_FAILED);
            writer.flushes.send(reply).await.map_err(|_| gone())?;
            answer.await.map_err(|_| gone())?
        })
    }

    fn events(&self) -> &Events<SettingsChanged> {
        &self.inner.events
    }
}
