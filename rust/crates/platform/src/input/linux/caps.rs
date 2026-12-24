//! Caps Lock at the computer. A Wayland desktop applies it to the keys that it presses for a remote, so
//! letters arrive with their case turned around. `kwin.rs` has what KDE leaves out.

use super::kwin::light_tells_layout;
use std::path::{Path, PathBuf};

/// Where the kernel lists the lights of all keyboards. Desktops keep those of Caps Lock right, and
/// everybody can read them.
pub(crate) const LIGHTS: &str = "/sys/class/leds";
pub(crate) const NOT_TYPED: &str = "Not typed, because Caps Lock is on at this computer";

/// Where to see whether it is on.
#[derive(Debug, Clone)]
pub(crate) struct CapsLock {
    pub lights: PathBuf,
    /// The files in which KDE keeps the settings of the keyboard, the first of which counts. GNOME tells
    /// its settings itself.
    pub kde: Vec<PathBuf>,
}

impl CapsLock {
    pub fn is_on(&self) -> bool {
        is_lit(&self.lights) && !light_tells_layout(&self.kde)
    }
}

/// Whether the light tells that another keyboard layout is active, and nothing about Caps Lock.
pub(crate) fn light_is_layout(options: &str) -> bool {
    options.split(',').any(|o| o.trim() == "grp_led:caps")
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
    fn the_light_can_tell_the_layout() {
        assert!(light_is_layout("grp:alt_shift_toggle, grp_led:caps"));
        assert!(!light_is_layout("grp_led:scroll,caps:none"));
    }
}
