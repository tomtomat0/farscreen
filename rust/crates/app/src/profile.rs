//! Arguments and the profile of this run (ARCHITECTURE.md, section 8): an installed app or a
//! development copy that cannot touch the user's data.

use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;

/// The instance name, port and data folder of a release build.
const RELEASE_NAME: &str = "Farscreen";
/// The same for every other build.
const DEV_NAME: &str = "Farscreen-dev";
/// The first port of a release build when the setting names none.
pub const RELEASE_PORT: u16 = 4747;
/// The first port of a development copy.
pub const DEV_PORT: u16 = 4810;

/// True only for a build made with `FARSCREEN_RELEASE=1`.
pub const RELEASE: bool = cfg!(farscreen_release);

/// What the command line asked for. Unknown arguments are ignored, as the installer and Windows
/// pass some of their own.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Args {
    /// Started at sign-in: no window.
    pub hidden: bool,
    /// Open the panel once the tray icon is there.
    pub show_panel: bool,
    /// Started by the installer after an update.
    pub updated: bool,
    /// Development: no windows and no tray.
    pub headless: bool,
    /// Development: commands on stdin, states on stdout.
    pub stdio: bool,
    /// Development: listen and look for receivers on the real networks.
    pub lan: bool,
    /// Development: windows never take the focus (unattended runs).
    pub no_focus: bool,
    pub data_dir: Option<PathBuf>,
    pub instance: Option<String>,
    pub port: Option<u16>,
    /// Development: where `dist/` is, instead of the one beside the sources.
    pub dist: Option<PathBuf>,
}

impl Args {
    /// Reads the words after the program name.
    pub fn parse(words: impl IntoIterator<Item = String>) -> Self {
        let mut args = Self::default();
        let mut words = words.into_iter();
        while let Some(word) = words.next() {
            match word.as_str() {
                "--hidden" => args.hidden = true,
                "--show-panel" => args.show_panel = true,
                "--updated" => args.updated = true,
                "--headless" => args.headless = true,
                "--stdio" => args.stdio = true,
                "--lan" => args.lan = true,
                "--no-focus" => args.no_focus = true,
                "--data-dir" => args.data_dir = words.next().map(PathBuf::from),
                "--instance" => args.instance = words.next(),
                "--port" => args.port = words.next().and_then(|p| p.parse().ok()),
                "--dist" => args.dist = words.next().map(PathBuf::from),
                _ => {}
            }
        }
        args
    }
}

/// Everything that differs between an installed app and a development copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    /// A release build: the user's own data, port, updates and sign-in entry.
    pub release: bool,
    pub data_dir: PathBuf,
    /// Names the instance mutex and the window classes, or the lock and the socket on Linux.
    pub instance: String,
    /// Where the server listens.
    pub bind: IpAddr,
    /// The first port tried when the setting names none. A development copy always uses it.
    pub first_port: u16,
    /// A development copy ignores the port of the settings, so it never takes the user's one.
    pub port_override: Option<u16>,
    /// Open discovery sockets.
    pub discovery: bool,
    /// Listen for discovery on every address, not only on the listed ones.
    pub listen_any: bool,
    /// Offer the addresses of this computer's networks to WebRTC viewers.
    pub rtc_network: bool,
    /// Bluetooth LE listening for AirPlay receivers.
    pub bluetooth: bool,
    /// Updates and the firewall check of real networks.
    pub updates: bool,
    pub headless: bool,
    pub stdio: bool,
    pub take_focus: bool,
    pub show_panel: bool,
    /// Started at sign-in: no window unless one is asked for.
    pub hidden: bool,
    /// Development builds read `dist/` from disk.
    pub dist: Option<PathBuf>,
}

impl Profile {
    /// The profile of this build.
    pub fn new(args: &Args) -> Self {
        Self::choose(RELEASE, args, crate::system::data_home())
    }

    /// `appdata` is `%APPDATA%`, or `~/.config` on Linux.
    pub fn choose(release: bool, args: &Args, appdata: PathBuf) -> Self {
        if release {
            return Self {
                release,
                data_dir: appdata.join(RELEASE_NAME),
                instance: RELEASE_NAME.into(),
                bind: Ipv4Addr::UNSPECIFIED.into(),
                first_port: RELEASE_PORT,
                port_override: None,
                discovery: true,
                listen_any: true,
                rtc_network: true,
                bluetooth: true,
                updates: true,
                headless: false,
                stdio: false,
                take_focus: true,
                show_panel: args.show_panel,
                hidden: args.hidden,
                dist: None,
            };
        }
        let lan = args.lan;
        let port = args.port.unwrap_or(DEV_PORT);
        Self {
            release,
            data_dir: (args.data_dir.clone()).unwrap_or_else(|| appdata.join(DEV_NAME)),
            instance: args.instance.clone().unwrap_or_else(|| DEV_NAME.into()),
            bind: if lan {
                Ipv4Addr::UNSPECIFIED.into()
            } else {
                Ipv4Addr::LOCALHOST.into()
            },
            first_port: port,
            port_override: Some(port),
            discovery: lan,
            listen_any: false,
            rtc_network: lan,
            bluetooth: false,
            updates: false,
            headless: args.headless,
            stdio: args.stdio,
            take_focus: !args.no_focus,
            show_panel: args.show_panel,
            hidden: args.hidden,
            dist: Some(args.dist.clone().unwrap_or_else(default_dist)),
        }
    }

    /// The log file.
    pub fn log_file(&self) -> PathBuf {
        self.data_dir.join("logs").join("farscreen.log")
    }

    /// The browser profile of WebView2, which keeps a `Local State` of its own (section 6). On Linux
    /// the pages leave nothing there, and the shell only notes which shortcuts the desktop knows.
    pub fn webview_dir(&self) -> PathBuf {
        let name = if cfg!(windows) { "webview2" } else { "shell" };
        self.data_dir.join(name)
    }

    /// Where the desktop's permission to share the screen without its dialog is kept (`LINUX.md`,
    /// "Portal sources").
    #[cfg(target_os = "linux")]
    pub fn capture_token(&self) -> PathBuf {
        self.data_dir.join("capture-portal.token")
    }

    /// rtc's list of the sound devices it silenced (3.2, rule 10).
    pub fn mute_marker(&self) -> PathBuf {
        self.data_dir.join("muted-devices.txt")
    }

    /// Where starts are counted (7.2): beside the updater's pending folder for the installed app,
    /// in the data folder for every other copy.
    pub fn starts_file(&self) -> PathBuf {
        if self.release
            && let Some(pending) = farscreen_update::GitHub::default_pending_dir()
            && let Some(folder) = pending.parent()
        {
            return folder.join("starts");
        }
        self.data_dir.join("starts")
    }
}

/// `dist/` beside the sources, as `npm run build` makes it.
fn default_dist() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../dist")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn arguments_of_the_installer_and_of_tests_are_read() {
        let args = Args::parse(words("--updated /S --force-run --hidden --show-panel"));
        assert!(args.updated && args.hidden && args.show_panel && !args.headless);
        let args = Args::parse(words(
            "--headless --stdio --port 4882 --data-dir C:\\x --instance t",
        ));
        assert_eq!(args.port, Some(4882));
        assert_eq!(args.data_dir, Some(PathBuf::from("C:\\x")));
        assert_eq!(args.instance.as_deref(), Some("t"));
        assert!(args.headless && args.stdio);
    }

    /// Both ways a desktop starts an installed copy: the menu entry and the one at sign-in.
    #[test]
    fn a_start_at_sign_in_opens_no_window() {
        let choose = |release, text| {
            let args = Args::parse(words(text));
            let profile = Profile::choose(release, &args, PathBuf::from("data"));
            (profile.hidden, profile.show_panel)
        };
        for release in [false, true] {
            assert_eq!(choose(release, "--hidden"), (true, false));
            assert_eq!(choose(release, "--show-panel"), (false, true));
            assert_eq!(choose(release, ""), (false, false));
        }
    }

    #[test]
    fn a_development_copy_never_touches_the_users_data() {
        let appdata = PathBuf::from("C:\\Users\\u\\AppData\\Roaming");
        let dev = Profile::choose(false, &Args::default(), appdata.clone());
        assert_eq!(dev.data_dir, appdata.join("Farscreen-dev"));
        assert_eq!(dev.instance, "Farscreen-dev");
        assert_eq!(dev.bind, IpAddr::from(Ipv4Addr::LOCALHOST));
        assert_eq!((dev.first_port, dev.port_override), (4810, Some(4810)));
        assert!(!dev.discovery && !dev.updates && !dev.bluetooth && !dev.rtc_network);
        let lan = Profile::choose(false, &Args::parse(words("--lan")), appdata.clone());
        assert!(lan.discovery && !lan.listen_any && lan.rtc_network);
        assert_eq!(lan.bind, IpAddr::from(Ipv4Addr::UNSPECIFIED));
        let release = Profile::choose(true, &Args::parse(words("--headless")), appdata.clone());
        assert_eq!(release.data_dir, appdata.join("Farscreen"));
        assert!(release.updates && release.discovery && release.listen_any && !release.headless);
        assert_eq!((release.first_port, release.port_override), (4747, None));
    }
}
