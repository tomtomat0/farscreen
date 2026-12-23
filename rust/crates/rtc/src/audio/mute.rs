//! Silences the loudspeakers while their sound is being sent, and never leaves them silent.

#[cfg_attr(windows, path = "mute/windows.rs")]
#[cfg_attr(target_os = "linux", path = "mute/linux.rs")]
mod system;
#[cfg(target_os = "linux")]
mod turn;

use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

use crate::error::SystemResult;
#[cfg(target_os = "linux")]
pub(super) use turn::Turn;

/// The mute switches of the sound devices, by the id of the device. Tests use a fake: the real
/// ones belong to whoever sits at the computer.
trait Switches: Send {
    /// An error means that the device is not there now.
    fn is_muted(&self, device: &str) -> SystemResult<bool>;
    fn set_muted(&self, device: &str, muted: bool) -> SystemResult<()>;
}

/// Mutes the device whose sound is being sent, and undoes exactly that.
///
/// Windows remembers the switch of every device, also over a restart. So the ids of the devices
/// muted here are in a marker file before anything is muted, and stay there until the device was
/// seen unmuted again. A device that is gone keeps its line until it comes back. What the person
/// muted is never touched, and neither is what they unmuted meanwhile. Only one thing cannot be
/// told apart: a device that they unmuted and muted again during the sending is unmuted at the end.
///
/// On Linux, a muted device can be silent for the capture as well. Where it is, "muting" means that
/// everything plays into an output that nobody hears, instead of the device.
///
/// On Windows, only [`SoundSource::Programs`](super::SoundSource::Programs) still hears a muted
/// computer, so nothing is muted with another source.
pub struct LocalMute {
    switches: Box<dyn Switches>,
    marker: PathBuf,
    /// The lines of the marker file.
    ours: Vec<String>,
    /// The device that should be silent now.
    target: Option<String>,
    /// A device may have come back.
    look_again: bool,
    /// Those the log knows to be gone. They are tried again and again.
    #[cfg(target_os = "linux")]
    gone: std::collections::HashSet<String>,
}

impl LocalMute {
    /// `marker` is a file of its own in the data folder of the program. The folder must exist.
    pub fn new(marker: impl Into<PathBuf>) -> Self {
        Self::with(Box::new(system::SystemSwitches), marker.into())
    }

    fn with(switches: Box<dyn Switches>, marker: PathBuf) -> Self {
        Self {
            switches,
            ours: Self::lines(&marker),
            marker,
            target: None,
            look_again: true,
            #[cfg(target_os = "linux")]
            gone: std::collections::HashSet::new(),
        }
    }

    fn lines(marker: &Path) -> Vec<String> {
        match fs::read_to_string(marker) {
            Ok(text) => text.lines().map(str::to_owned).collect(),
            Err(err) => {
                if err.kind() != ErrorKind::NotFound {
                    tracing::error!(%err, "the list of muted sound devices cannot be read");
                }
                Vec::new()
            }
        }
    }

    /// Unmutes what a crash left muted. To be called at the start of the program, because
    /// [`SystemAudio`](super::SystemAudio) does it only once somebody needs it. Costs nothing when
    /// there is no marker file.
    pub fn restore(&mut self) {
        self.look_again = true;
        self.silence(None);
    }

    /// The list of devices changed, so one that was gone may be back.
    pub(super) fn look_again(&mut self) {
        self.look_again = true;
    }

    /// Makes `device` the only one that is silent. Cheap when nothing changed. A device stays the
    /// person's once it was muted: what they unmute is not muted again.
    pub(super) fn silence(&mut self, device: Option<&str>) {
        let changed = self.target.as_deref() != device;
        if !changed && !std::mem::take(&mut self.look_again) {
            return;
        }
        self.look_again = false;
        if changed {
            self.target = device.map(str::to_owned);
            if let Some(device) = device {
                self.mute(device);
            }
        }
        self.unmute_others();
    }

    fn mute(&mut self, device: &str) {
        match self.switches.is_muted(device) {
            // By the person, or by a run of ours that crashed. The marker file tells which.
            Ok(true) => return,
            Ok(false) => {}
            Err(err) => {
                tracing::warn!(%err, "the loudspeakers cannot be silenced");
                return;
            }
        }
        if !self.ours.iter().any(|id| id == device) {
            self.ours.push(device.to_owned());
            if let Err(err) = self.save() {
                tracing::warn!(%err, "the loudspeakers stay on, as a crash would leave them muted");
                self.ours.pop();
                return;
            }
        }
        if let Err(err) = self.switches.set_muted(device, true) {
            tracing::warn!(%err, "the loudspeakers cannot be silenced");
        }
    }

    fn unmute_others(&mut self) {
        let before = self.ours.len();
        let Self {
            switches,
            ours,
            target,
            #[cfg(target_os = "linux")]
            gone,
            ..
        } = self;
        ours.retain(|device| {
            if target.as_ref() == Some(device) {
                return true;
            }
            let unmuted = switches.is_muted(device).and_then(|muted| {
                // Off already: the person was faster.
                if muted {
                    switches.set_muted(device, false)
                } else {
                    Ok(())
                }
            });
            #[cfg(target_os = "linux")]
            let news = unmuted.is_err() && gone.insert(device.clone());
            #[cfg(windows)]
            let news = true;
            if let Err(err) = &unmuted
                && news
            {
                tracing::info!(%err, "a muted sound device is gone, it is unmuted when it returns");
            }
            unmuted.is_err()
        });
        if self.ours.len() != before
            && let Err(err) = self.save()
        {
            tracing::warn!(%err, "the list of muted sound devices cannot be written");
        }
    }

    /// On the disk when this returns, and never half a file.
    fn save(&self) -> io::Result<()> {
        if self.ours.is_empty() {
            return fs::remove_file(&self.marker);
        }
        let new = self.marker.with_extension("new");
        let mut file = File::create(&new)?;
        file.write_all(self.ours.join("\n").as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&new, &self.marker)
    }
}

/// Also runs when the capture thread panics.
impl Drop for LocalMute {
    fn drop(&mut self) {
        self.restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[derive(Default)]
    struct Devices {
        /// None while the device is gone.
        muted: BTreeMap<String, Option<bool>>,
        calls: Vec<(String, bool)>,
    }

    #[cfg(windows)]
    fn gone() -> crate::error::SystemError {
        windows::Win32::Foundation::E_FAIL.into()
    }

    #[cfg(target_os = "linux")]
    fn gone() -> crate::error::SystemError {
        crate::error::SystemError::new("find a mute switch", "the device is not there")
    }

    struct Fake {
        devices: Arc<Mutex<Devices>>,
        marker: PathBuf,
    }

    impl Switches for Fake {
        fn is_muted(&self, device: &str) -> SystemResult<bool> {
            let devices = self.devices.lock();
            (devices.muted.get(device).copied().flatten()).ok_or_else(gone)
        }

        fn set_muted(&self, device: &str, muted: bool) -> SystemResult<()> {
            self.is_muted(device)?;
            let marker = fs::read_to_string(&self.marker).unwrap_or_default();
            assert!(
                marker.lines().any(|line| line == device),
                "a switch was touched without the marker"
            );
            let mut devices = self.devices.lock();
            devices.muted.insert(device.into(), Some(muted));
            devices.calls.push((device.into(), muted));
            Ok(())
        }
    }

    /// A computer with the loudspeakers "a" and "b", both on.
    struct Computer {
        devices: Arc<Mutex<Devices>>,
        folder: PathBuf,
        marker: PathBuf,
    }

    impl Computer {
        fn new() -> Self {
            static COUNT: AtomicU32 = AtomicU32::new(0);
            let number = COUNT.fetch_add(1, Ordering::Relaxed);
            let name = format!("farscreen-mute-{}-{number}", std::process::id());
            let folder = std::env::temp_dir().join(name);
            fs::create_dir_all(&folder).unwrap();
            let this = Self {
                devices: Arc::default(),
                marker: folder.join("muted.txt"),
                folder,
            };
            this.set("a", Some(false));
            this.set("b", Some(false));
            this
        }

        fn start(&self) -> LocalMute {
            let fake = Fake {
                devices: self.devices.clone(),
                marker: self.marker.clone(),
            };
            LocalMute::with(Box::new(fake), self.marker.clone())
        }

        /// Somebody uses the switch, or pulls the plug (None).
        fn set(&self, device: &str, muted: Option<bool>) {
            self.devices.lock().muted.insert(device.into(), muted);
        }

        fn muted(&self, device: &str) -> Option<bool> {
            self.devices.lock().muted[device]
        }

        fn calls(&self) -> Vec<(String, bool)> {
            std::mem::take(&mut self.devices.lock().calls)
        }

        fn marked(&self) -> String {
            fs::read_to_string(&self.marker).unwrap_or_default()
        }
    }

    impl Drop for Computer {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.folder);
        }
    }

    fn call(device: &str, muted: bool) -> (String, bool) {
        (device.into(), muted)
    }

    #[test]
    fn mutes_after_writing_the_marker_and_undoes_it() {
        let pc = Computer::new();
        let mut mute = pc.start();
        mute.silence(None);
        assert!(pc.calls().is_empty() && !pc.marker.exists());
        mute.silence(Some("a")); // the fake checks the marker
        mute.silence(Some("a"));
        assert_eq!(pc.marked(), "a");
        mute.silence(None);
        assert_eq!(pc.calls(), [call("a", true), call("a", false)]);
        assert!(!pc.marker.exists());
        mute.silence(Some("a"));
        drop(mute);
        assert_eq!((pc.muted("a"), pc.marker.exists()), (Some(false), false));
    }

    #[test]
    fn without_a_marker_nothing_is_muted() {
        let pc = Computer::new();
        let mut mute = pc.start();
        mute.marker = Path::new(&pc.folder).join("missing").join("muted.txt");
        mute.silence(Some("a"));
        assert!(pc.calls().is_empty() && mute.ours.is_empty());
    }

    #[test]
    fn leaves_alone_what_the_person_set() {
        let pc = Computer::new();
        pc.set("a", Some(true));
        let mut mute = pc.start();
        mute.silence(Some("a"));
        assert!(!pc.marker.exists());
        mute.silence(None);
        assert_eq!(pc.muted("a"), Some(true), "it was muted before");

        mute.silence(Some("b"));
        pc.set("b", Some(false));
        mute.look_again();
        mute.silence(Some("b"));
        assert_eq!(pc.muted("b"), Some(false), "they want to hear it");
        mute.silence(None);
        assert_eq!(pc.calls(), [call("b", true)]);
        assert!(!pc.marker.exists());
    }

    #[test]
    fn a_crash_is_repaired_at_the_next_start() {
        let pc = Computer::new();
        let mut mute = pc.start();
        mute.silence(Some("a"));
        std::mem::forget(mute);
        assert_eq!((pc.muted("a"), pc.marked()), (Some(true), "a".into()));
        pc.start().restore();
        assert_eq!((pc.muted("a"), pc.marker.exists()), (Some(false), false));
    }

    #[test]
    fn after_a_crash_the_same_device_can_be_silenced_again() {
        let pc = Computer::new();
        let mut mute = pc.start();
        mute.silence(Some("a"));
        std::mem::forget(mute);
        let mut mute = pc.start();
        mute.silence(Some("a"));
        assert_eq!((pc.muted("a"), pc.marked()), (Some(true), "a".into()));
        mute.silence(None);
        assert_eq!((pc.muted("a"), pc.marker.exists()), (Some(false), false));
    }

    #[test]
    fn follows_a_change_of_the_device() {
        let pc = Computer::new();
        let mut mute = pc.start();
        mute.silence(Some("a"));
        mute.silence(Some("b"));
        assert_eq!((pc.muted("a"), pc.muted("b")), (Some(false), Some(true)));
        assert_eq!(pc.marked(), "b");
        mute.silence(None);
        assert_eq!(pc.muted("b"), Some(false));
    }

    #[test]
    fn a_device_that_is_gone_is_unmuted_when_it_returns() {
        let pc = Computer::new();
        let mut mute = pc.start();
        mute.silence(Some("a"));
        pc.set("a", None);
        mute.silence(Some("b"));
        mute.silence(None);
        assert_eq!(pc.marked(), "a", "forgotten");
        // Windows remembers the switch of a device that is gone.
        pc.set("a", Some(true));
        mute.silence(None);
        assert_eq!(pc.muted("a"), Some(true), "nobody said that it is back");
        mute.look_again();
        mute.silence(None);
        assert_eq!((pc.muted("a"), pc.marker.exists()), (Some(false), false));
    }

    /// Like a sound server that does not answer for a while.
    #[cfg(target_os = "linux")]
    #[test]
    fn what_cannot_be_unmuted_is_tried_again_by_one_at_a_time() {
        use std::time::{Duration, Instant};
        let within = |done: &dyn Fn() -> bool| {
            let until = Instant::now() + Duration::from_secs(5);
            while !done() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
            done()
        };
        let pc = Computer::new();
        let mut mute = pc.start();
        mute.silence(Some("a"));
        pc.set("a", None);
        mute.restore_in_background();
        assert_eq!(pc.marked(), "a");
        pc.set("a", Some(true));
        assert!(within(&|| !pc.marker.exists()));
        assert_eq!(pc.muted("a"), Some(false));

        // The next one takes over, and what it mutes stays muted.
        let mut mute = pc.start();
        assert!(within(&|| {
            let turn = Turn::take(&pc.marker);
            turn.is_some()
        }));
        mute.silence(Some("a"));
        pc.set("a", None);
        mute.restore_in_background();
        let mut next = pc.start();
        let turn = std::cell::RefCell::new(None);
        assert!(within(&|| {
            let mut turn = turn.borrow_mut();
            *turn = turn.take().or_else(|| Turn::take(&pc.marker));
            turn.is_some()
        }));
        next.read_again();
        pc.set("a", Some(true));
        pc.calls();
        next.silence(Some("a"));
        assert!(!next.is_behind());
        std::thread::sleep(Duration::from_millis(1200));
        assert_eq!((pc.calls(), pc.marked()), (vec![], "a".into()));
        next.restore_for_good(turn.take(), || {});
        assert_eq!((pc.muted("a"), pc.marker.exists()), (Some(false), false));
    }

    #[test]
    fn a_device_that_is_gone_outlives_the_program() {
        let pc = Computer::new();
        let mut mute = pc.start();
        mute.silence(Some("a"));
        pc.set("a", None);
        drop(mute);
        assert_eq!(pc.marked(), "a");
        drop(pc.start());
        assert_eq!(pc.marked(), "a");
        pc.set("a", Some(true));
        pc.start().restore();
        assert_eq!((pc.muted("a"), pc.marker.exists()), (Some(false), false));
    }
}
