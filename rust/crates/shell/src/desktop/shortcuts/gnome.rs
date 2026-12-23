//! What GNOME remembers of the shortcuts of a program. Its portal opens a dialog as soon as it does not
//! know one of the names, and has no way to ask what it knows. They are in the settings of the desktop.

use gtk::{gio, glib, prelude::*};

use super::portal::Known;
use crate::desktop::APP_ID;

const SCHEMA: &str = "org.gnome.settings-daemon.global-shortcuts.application";

/// `None` when the settings cannot be read.
pub(super) fn known() -> Option<Known> {
    // Another kind of store has nothing but the defaults, and everything would look removed.
    let store = gio::SettingsBackend::default();
    if store.type_().name() != "DConfSettingsBackend" {
        return None;
    }
    // A missing schema would end the program.
    gio::SettingsSchemaSource::default()?.lookup(SCHEMA, true)?;
    let path = format!("/org/gnome/settings-daemon/global-shortcuts/{APP_ID}/");
    read(&gio::Settings::with_path(SCHEMA, &path).value("shortcuts"))
}

/// Each with its name, and among other things a list of keys.
fn read(shortcuts: &glib::Variant) -> Option<Known> {
    let known = shortcuts.iter().map(|shortcut| {
        let (name, about) = shortcut.get::<(String, glib::VariantDict)>()?;
        let keys = about.lookup::<Vec<String>>("shortcuts").ok().flatten();
        Some((name, keys.unwrap_or_default().join(" ")))
    });
    known.collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_names_are_read_also_of_shortcuts_without_keys() {
        let text = "[('1', {'description': <'Open Farscreen'>, 'shortcuts': <['<Control><Shift>f']>}), \
            ('2.17', {'description': <'Stop sending'>, 'shortcuts': <@as []>}), \
            ('3', {'description': <'None'>})]";
        let kind = glib::VariantTy::new("a(sa{sv})").unwrap();
        let known = |text| read(&glib::Variant::parse(Some(kind), text).unwrap());
        let expected = [("1", "<Control><Shift>f"), ("2.17", ""), ("3", "")];
        let expected = expected.map(|(name, keys)| (name.to_owned(), keys.to_owned()));
        assert_eq!(known(text).unwrap(), expected);
        assert_eq!(known("[]").unwrap(), []);
    }
}
