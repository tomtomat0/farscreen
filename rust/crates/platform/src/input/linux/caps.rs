//! Caps Lock at the computer. A Wayland desktop applies it to the keys that it presses for a remote, so
//! letters arrive with their case turned around.

use super::events::Event;
use std::path::{Path, PathBuf};

/// Where the kernel lists the lights of all keyboards. Desktops keep those of Caps Lock right, and
/// everybody can read them.
pub(crate) const LIGHTS: &str = "/sys/class/leds";
pub(crate) const NOT_TYPED: &str = "Not typed, because Caps Lock is on at this computer";

/// Where to see whether it is on.
#[derive(Debug, Clone)]
pub(crate) struct CapsLock {
    pub lights: PathBuf,
    /// The files in which KDE keeps the options of the keyboard, the first of which counts. GNOME tells its
    /// options itself.
    pub options: Vec<PathBuf>,
}

impl CapsLock {
    pub fn is_on(&self) -> bool {
        is_lit(&self.lights) && {
            let options = self.options.iter().find_map(|file| kde_options(file));
            !options.is_some_and(|options| light_is_layout(&options))
        }
    }
}

/// Whether the light tells that another keyboard layout is active, and nothing about Caps Lock.
pub(crate) fn light_is_layout(options: &str) -> bool {
    options.split(',').any(|o| o.trim() == "grp_led:caps")
}

/// `Options` in the section `[Layout]` of `kxkbrc`.
fn kde_options(file: &Path) -> Option<String> {
    let text = std::fs::read_to_string(file).ok()?;
    let mut lines = text.lines().map(str::trim);
    lines.find(|line| *line == "[Layout]")?;
    let entries = lines.take_while(|line| !line.starts_with('['));
    let mut entries = entries.filter_map(|line| line.split_once('='));
    // An administrator can add `[$i]` to the name.
    let named = |name: &str| name.split('[').next().map(str::trim) == Some("Options");
    let (_, options) = entries.find(|(name, _)| named(name))?;
    Some(options.to_owned())
}

/// No keyboard with such a light counts as off.
fn is_lit(lights: &Path) -> bool {
    let Ok(lights) = std::fs::read_dir(lights) else {
        return false;
    };
    lights.flatten().any(|light| {
        let name = light.file_name();
        name.to_string_lossy().ends_with("::capslock")
            && std::fs::read_to_string(light.path().join("brightness"))
                .is_ok_and(|text| text.trim() != "0")
    })
}

/// What to ask for while Caps Lock is on, so that `c` arrives. `None` when nothing does it: an ß
/// becomes a capital one, which is on no key of its own, and for an ı the desktop would type an i, as both
/// have the same capital letter.
pub(crate) fn turned(c: char) -> Option<char> {
    let key = other_case(c)?;
    (other_case(key) == Some(c)).then_some(key)
}

fn other_case(c: char) -> Option<char> {
    let mut other: Vec<char> = if c.is_uppercase() {
        c.to_lowercase().collect()
    } else {
        c.to_uppercase().collect()
    };
    let key = other.pop();
    key.filter(|_| other.is_empty())
}

/// Turns the characters around, takes out those for which that does not help, and returns them.
pub(crate) fn turn(events: &mut Vec<Event>) -> Vec<char> {
    let mut lost = Vec::new();
    events.retain_mut(|event| {
        let Event::Char(c) = event else {
            return true;
        };
        match turned(*c) {
            Some(key) => *c = key,
            None if lost.contains(c) => return false,
            None => {
                lost.push(*c);
                return false;
            }
        }
        true
    });
    lost
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_change_their_case_and_nothing_else_changes() {
        for (c, key) in [
            ('a', Some('A')),
            ('Z', Some('z')),
            ('ä', Some('Ä')),
            ('Ж', Some('ж')),
            ('1', Some('1')),
            ('!', Some('!')),
            ('日', Some('日')),
            ('ß', None),
            // Their capital letters belong to i and s.
            ('ı', None),
            ('ſ', None),
            ('İ', None),
        ] {
            assert_eq!(turned(c), key, "{c}");
        }
        let mut events: Vec<Event> = "aßBß.".chars().map(Event::Char).collect();
        assert_eq!(turn(&mut events), ['ß']);
        assert_eq!(events, ['A', 'b', '.'].map(Event::Char));
    }

    #[test]
    fn one_light_is_enough_and_only_that_of_caps_lock_counts() {
        let folder = std::env::temp_dir().join(format!("farscreen-lights-{}", std::process::id()));
        let light = |name: &str, value: &str| {
            let path = folder.join(name);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("brightness"), value).unwrap();
        };
        assert!(!is_lit(&folder));
        light("input3::numlock", "1\n");
        light("input3::capslock", "0\n");
        light("tpacpi::power", "255\n");
        assert!(!is_lit(&folder));
        light("input9::capslock", "1\n");
        assert!(is_lit(&folder));
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn the_options_of_kde_are_found_in_their_section() {
        let file = std::env::temp_dir().join(format!("farscreen-kxkbrc-{}", std::process::id()));
        for (text, options) in [
            (
                "[Layout]\nLayoutList=us,de\nOptions=grp:alt_shift_toggle,grp_led:caps\n",
                Some("grp:alt_shift_toggle,grp_led:caps"),
            ),
            ("[Layout]\nOptions[$i]=grp_led:caps\n", Some("grp_led:caps")),
            (
                "[Layout]\nResetOldOptions=true\n[Other]\nOptions=grp_led:caps\n",
                None,
            ),
            ("Options=grp_led:caps\n", None),
        ] {
            std::fs::write(&file, text).unwrap();
            assert_eq!(kde_options(&file).as_deref(), options, "{text}");
        }
        std::fs::remove_file(&file).unwrap();
        assert_eq!(kde_options(&file), None);
        assert!(light_is_layout("grp:alt_shift_toggle, grp_led:caps"));
        assert!(!light_is_layout("grp_led:scroll,caps:none"));
    }
}
