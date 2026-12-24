//! Caps Lock at a computer with KDE. KWin applies it to a character that the active keyboard layout has.
//! It types any other one with a keymap for that alone, to which Caps Lock does not apply, and goes back to
//! the first layout after it. Windows know nothing of Caps Lock then, until a modifier changes.

use super::caps::{NOT_TYPED, light_is_layout, turned};
use super::chars::char_key;
use super::events::{Event, keysym};
use super::layout::{Keys, LIMIT, Names, said, symbols};
use std::path::{Path, PathBuf};
use zbus::{Connection, Proxy};

type Version = [u32; 3];

/// Earlier versions leave out a character that the active layout lacks, and stay with that layout.
const TYPES_ANY: Version = [6, 5, 90];
/// These versions type everything as if Caps Lock was off.
const WITHOUT_CAPS_LOCK: std::ops::Range<Version> = TYPES_ANY..[6, 6, 6];

pub(crate) struct Kwin {
    bus: Connection,
    /// `None` before it was asked.
    version: Option<Version>,
}

/// What the layouts can type.
struct Layouts {
    active: Keys,
    /// The first one, when another is active and does not stay so.
    first: Option<Keys>,
}

impl Kwin {
    pub fn new(bus: Connection) -> Self {
        Self { bus, version: None }
    }

    /// For while Caps Lock is on: changes the events so that the characters arrive as they are, takes out
    /// those for which nothing does it, and returns what the user should know about that.
    pub async fn turn(&mut self, events: &mut Vec<Event>, settings: &Settings) -> Option<String> {
        let asked = async {
            if self.version.is_none() {
                self.version = self.version().await;
            }
            if self.is_without_caps_lock() {
                return None;
            }
            self.layouts(settings).await
        };
        let layouts = tokio::time::timeout(LIMIT, asked).await.unwrap_or(None);
        if self.is_without_caps_lock() {
            return None;
        }
        let lost = turn(events, layouts, self.leaves_out());
        (!lost.is_empty()).then(|| said(NOT_TYPED, &lost))
    }

    fn is_without_caps_lock(&self) -> bool {
        (self.version).is_some_and(|version| WITHOUT_CAPS_LOCK.contains(&version))
    }

    fn leaves_out(&self) -> bool {
        self.version.is_some_and(|version| version < TYPES_ANY)
    }

    async fn version(&self) -> Option<Version> {
        let (name, path) = ("org.kde.KWin", "/KWin");
        let kwin = Proxy::new(&self.bus, name, path, name).await.ok()?;
        let about: String = kwin.call("supportInformation", &()).await.ok()?;
        version(&about)
    }

    /// `None` when they cannot be known.
    async fn layouts(&self, settings: &Settings) -> Option<Layouts> {
        let (name, path) = ("org.kde.keyboard", "/Layouts");
        let keyboard = Proxy::new(&self.bus, name, path, "org.kde.KeyboardLayouts").await;
        let keyboard = keyboard.ok()?;
        let active: u32 = keyboard.call("getLayout", &()).await.ok()?;
        // Their short name, the one the user gave them, and the long name.
        let there: Vec<(String, String, String)> =
            keyboard.call("getLayoutsList", &()).await.ok()?;
        let there: Vec<&str> = there.iter().map(|(name, ..)| &**name).collect();
        let names = made_of(settings, &there)?;
        Some(Layouts {
            active: symbols(&names, active)?,
            first: if active == 0 || self.leaves_out() {
                None
            } else {
                Some(symbols(&names, 0)?)
            },
        })
    }
}

/// What the layouts are made of that KDE has by its own word. It does not name the variants. The settings
/// do, but KWin can have the layouts from elsewhere. Without a file nothing speaks against its word, and then
/// a variant that nobody names is taken for the ordinary layout.
fn made_of(settings: &Settings, there: &[&str]) -> Option<Names> {
    let (names, from_file) = names(settings);
    let mut listed = names.layouts.split(',');
    if there.iter().all(|name| listed.next() == Some(name)) {
        return Some(names);
    }
    (!from_file).then(|| Names {
        layouts: there.join(","),
        variants: String::new(),
        ..names
    })
}

/// `KWin version: 6.6.7` in a long text.
fn version(about: &str) -> Option<Version> {
    let (_, version) = about.split_once("KWin version:")?;
    let mut parts = version.lines().next()?.trim().split('.');
    let mut part = || parts.next()?.parse().ok();
    Some([part()?, part()?, part()?])
}

/// `leaves_out`: what the active layout lacks is not typed.
fn turn(events: &mut Vec<Event>, mut layouts: Option<Layouts>, leaves_out: bool) -> Vec<char> {
    let mut lost = Vec::new();
    let mut forgotten = false;
    // Pressing this changes a modifier and does nothing else.
    let remind = [true, false].map(|down| Event::Key {
        key: keysym::ISO_LEVEL3_SHIFT,
        down,
    });
    for event in std::mem::take(events) {
        let mut alone = false;
        let event = match event {
            Event::Char(c) => {
                // Almost every layout has the letters and signs of ASCII.
                let has = |c: char| match &layouts {
                    Some(layouts) => layouts.active.contains_key(&char_key(c)),
                    // Whatever arrives is on the layout then. These versions often do not tell the only one.
                    None if leaves_out => true,
                    None => c.is_ascii(),
                };
                // Going back to the first layout tells windows about Caps Lock too early.
                let plain = layouts.as_ref().is_some_and(|l| l.first.is_none());
                let other = turned(c);
                match other.filter(|&key| has(key)) {
                    Some(key) => Event::Char(key),
                    None if !has(c) && (plain || other == Some(c)) => {
                        alone = true;
                        event
                    }
                    None => {
                        if !lost.contains(&c) {
                            lost.push(c);
                        }
                        continue;
                    }
                }
            }
            event => event,
        };
        if alone
            && let Some(layouts) = &mut layouts
            && let Some(first) = layouts.first.take()
        {
            layouts.active = first;
        }
        if forgotten && !alone {
            events.extend(remind);
        }
        forgotten = alone;
        events.push(event);
    }
    if forgotten {
        events.extend(remind);
    }
    lost
}

/// Where KWin has the settings of the keyboard from.
#[derive(Debug, Clone, Default)]
pub(crate) struct Settings {
    /// `kxkbrc`, the first of which counts. There is none before the user changes something.
    pub files: Vec<PathBuf>,
    /// What counts without it: the layouts, their variants and the options. The start of Plasma sets these
    /// for the whole session, from the settings of the system.
    pub defaults: [String; 3],
}

impl Settings {
    pub fn new(files: Vec<PathBuf>) -> Self {
        let defaults = ["LAYOUT", "VARIANT", "OPTIONS"]
            .map(|name| std::env::var(format!("XKB_DEFAULT_{name}")).unwrap_or_default());
        Self { files, defaults }
    }
}

/// Whether the light of Caps Lock tells the layout, by the settings of KDE.
pub(crate) fn light_tells_layout(settings: &Settings) -> bool {
    light_is_layout(&names(settings).0.options)
}

/// What KWin makes its keymap of, and whether the layouts are from a file.
fn names(settings: &Settings) -> (Names, bool) {
    let setting = |name| settings.files.iter().find_map(|file| setting(file, name));
    let text = |name| setting(name).unwrap_or_default();
    let [layouts, variants, options] = settings.defaults.clone();
    // Without this, KWin leaves the options of the file out.
    let has_options = text("ResetOldOptions").trim() == "true";
    let listed = text("LayoutList");
    let from_file = !listed.is_empty();
    let names = Names {
        model: setting("Model").unwrap_or_else(|| "pc104".into()),
        layouts: if from_file { listed } else { layouts },
        variants: if from_file {
            text("VariantList")
        } else {
            variants
        },
        options: if has_options {
            text("Options")
        } else {
            options
        },
    };
    (names, from_file)
}

/// An entry of the section `[Layout]` of `kxkbrc`.
fn setting(file: &Path, wanted: &str) -> Option<String> {
    let text = std::fs::read_to_string(file).ok()?;
    let mut lines = text.lines().map(str::trim);
    lines.find(|line| *line == "[Layout]")?;
    let entries = lines.take_while(|line| !line.starts_with('['));
    let mut entries = entries.filter_map(|line| line.split_once('='));
    // An administrator can add `[$i]` to the name.
    let named = |name: &str| name.split('[').next().map(str::trim) == Some(wanted);
    let (_, value) = entries.find(|(name, _)| named(name))?;
    Some(value.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_character_is_turned_around_only_where_caps_lock_applies() {
        let keys = |text: &str| -> Keys { text.chars().map(|c| (char_key(c), true)).collect() };
        // What is pressed; `^` is the key that reminds windows of Caps Lock.
        let turn = |text: &str, active: Option<&str>, first: Option<&str>, leaves_out| {
            let layouts = active.map(|active| Layouts {
                active: keys(active),
                first: first.map(keys),
            });
            let mut events = text.chars().map(Event::Char).collect();
            let lost: String = turn(&mut events, layouts, leaves_out).iter().collect();
            let pressed = events.iter().filter_map(|event| match event {
                Event::Char(c) => Some(*c),
                Event::Key { down, .. } => down.then_some('^'),
                _ => None,
            });
            (pressed.collect::<String>(), lost)
        };
        let (us, de) = ("abcABC1", "abcABC1äÄß");
        for (text, active, first, pressed, lost) in [
            ("aB1", Some(us), None, "Ab1", ""),
            ("äÄßa", Some(us), None, "äÄß^A", ""),
            ("éa日B", Some(us), None, "é^A日^b", ""),
            ("äÄßé", Some(de), None, "Ääé^", "ß"),
            // On the key of a digit, without its capital letter.
            ("éÉa", Some("aAé"), None, "éA", "é"),
            // Caps Lock applies to the first that is not on the second layout, and the first layout is active
            // after it.
            ("äÉ", Some(de), Some(us), "Ä", "É"),
            ("ä日äa", Some(de), Some(us), "Ä日ä^A", ""),
            // Nobody knows the layout.
            ("aBäß日1", None, None, "Ab日^1", "äß"),
        ] {
            let expected = (pressed.to_owned(), lost.to_owned());
            assert_eq!(turn(text, active, first, false), expected, "{text}");
        }
        let all = turn("aBäÖß1", None, None, true);
        assert_eq!(all, ("AbÄö1".into(), "ß".into()));
    }

    #[test]
    fn the_version_is_found_in_what_kwin_says_about_itself() {
        let applies = |version_: &str| {
            let about = format!(
                "KWin Support Information:\nVersion\n=======\nKWin version: {version_}\nQt Version: 6.10.2\n"
            );
            version(&about).map(|v| !WITHOUT_CAPS_LOCK.contains(&v))
        };
        assert_eq!(applies("5.27.12"), Some(true));
        assert_eq!(applies("6.5.6"), Some(true));
        assert_eq!(applies("6.6.4"), Some(false));
        assert_eq!(applies("6.6.6"), Some(true));
        assert_eq!(applies("unknown"), None);
        assert_eq!(version(""), None);
    }

    #[test]
    fn the_settings_of_kde_are_found_in_their_section() {
        let file = |name| {
            let id = std::process::id();
            std::env::temp_dir().join(format!("farscreen-kxkbrc-{name}-{id}"))
        };
        let (user, system) = (file("user"), file("system"));
        let mut settings = Settings {
            files: vec![user.clone(), system.clone()],
            ..Settings::default()
        };
        let write = |path, text: &str| std::fs::write(path, text).unwrap();
        write(&system, "[Layout]\nLayoutList=fr\nModel=pc105\n");
        for (text, layouts, options) in [
            (
                "[Layout]\nLayoutList=us,de\nOptions=grp:alt_shift_toggle,grp_led:caps\nResetOldOptions=true\n",
                "us,de",
                "grp:alt_shift_toggle,grp_led:caps",
            ),
            (
                "[Layout]\nResetOldOptions=true\nOptions[$i]=grp_led:caps\n",
                "fr",
                "grp_led:caps",
            ),
            // KWin leaves them out then.
            ("[Layout]\nOptions=grp_led:caps\n", "fr", ""),
            (
                "[Layout]\nResetOldOptions=true\n[Other]\nOptions=grp_led:caps\n",
                "fr",
                "",
            ),
            ("LayoutList=us\n", "fr", ""),
        ] {
            write(&user, text);
            let (names, _) = names(&settings);
            assert_eq!(
                (&*names.layouts, &*names.options),
                (layouts, options),
                "{text}"
            );
            assert_eq!(names.model, "pc105");
            assert_eq!(light_tells_layout(&settings), !options.is_empty());
        }
        // The settings of the system count only where the files say nothing.
        settings.defaults = ["us,de", "intl,", "grp_led:caps"].map(String::from);
        write(&user, "[Layout]\nLayoutList=pl\n");
        let (from_file, _) = names(&settings);
        assert_eq!((&*from_file.layouts, &*from_file.variants), ("pl", ""));
        assert_eq!(from_file.options, "grp_led:caps");
        assert!(made_of(&settings, &["us", "de"]).is_none());
        std::fs::remove_file(&user).unwrap();
        std::fs::remove_file(&system).unwrap();
        let there = |names: &[&str]| {
            let names = made_of(&settings, names).unwrap();
            assert_eq!(names.model, "pc104");
            (names.layouts, names.variants)
        };
        assert_eq!(there(&["us", "de"]), ("us,de".into(), "intl,".into()));
        // Farscreen was started with others than KWin.
        assert_eq!(there(&["fr"]), ("fr".into(), String::new()));
        settings.defaults = Default::default();
        assert_eq!(names(&settings).0.layouts, "");
    }
}
