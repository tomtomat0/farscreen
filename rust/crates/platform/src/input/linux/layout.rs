//! Which characters a GNOME desktop can type now through the portal. It drops every one that its
//! keyboard layout has no key for, types another one for some, and tells nobody.

use super::chars::char_key;
use super::events::{Event, Keysym};
use crate::linux::bus::{PORTAL, PORTAL_PATH};
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::time::{Duration, Instant};
use zbus::zvariant::OwnedValue;
use zbus::{Connection, Proxy};

const SOURCES: &str = "org.gnome.desktop.input-sources";
/// So many characters are named, after that the user knows.
const NAMED: usize = 12;
/// Input waits at most this long for the layout.
const LIMIT: Duration = Duration::from_secs(1);
/// After that, nobody asks for so long.
const PAUSE: Duration = Duration::from_secs(30);
/// GNOME holds nothing, Shift or AltGr for the first three levels of a key. For the others, such as
/// Shift with AltGr, it presses the key alone, which types another character.
const LEVELS: u32 = 3;

/// As GNOME writes it: `de+nodeadkeys`, and options such as `eurosign:e`.
#[derive(Debug, Clone, PartialEq)]
struct Layout {
    name: String,
    options: String,
}

pub(crate) struct Keyboard {
    bus: Connection,
    known: Option<(Layout, HashSet<Keysym>)>,
    /// The desktop did not answer, and is not asked again until then.
    silent: Option<Instant>,
}

impl Keyboard {
    pub fn new(bus: Connection) -> Self {
        Self {
            bus,
            known: None,
            silent: None,
        }
    }

    /// Takes out the characters that would not arrive as they are, and returns what the user should
    /// know about that.
    pub async fn take_out(&mut self, events: &mut Vec<Event>) -> Option<String> {
        if !events.iter().any(|e| matches!(e, Event::Char(_))) {
            return None;
        }
        let keys = self.keys().await?;
        let mut missing: Vec<char> = Vec::new();
        events.retain(|event| match event {
            Event::Char(c) if !keys.contains(&char_key(*c)) => {
                if !missing.contains(c) {
                    missing.push(*c);
                }
                false
            }
            _ => true,
        });
        (!missing.is_empty()).then(|| said(&missing))
    }

    /// What can be typed now, if that is known.
    async fn keys(&mut self) -> Option<&HashSet<Keysym>> {
        // The user can change the layout between two texts.
        if self.silent.is_none_or(|until| until <= Instant::now()) {
            match tokio::time::timeout(LIMIT, self.layout()).await {
                Ok(None) => self.known = None,
                Ok(Some(layout)) => {
                    let known = self.known.take().filter(|(known, _)| *known == layout);
                    self.known = known.or_else(|| keys(&layout).map(|keys| (layout, keys)));
                }
                // The last answer still is the best guess.
                Err(_) => {
                    tracing::debug!("the desktop does not say which keyboard layout it has");
                    self.silent = Some(Instant::now() + PAUSE);
                }
            }
        }
        self.known.as_ref().map(|(_, keys)| keys)
    }

    async fn layout(&self) -> Option<Layout> {
        let (name, path) = (PORTAL, PORTAL_PATH);
        let settings = "org.freedesktop.portal.Settings";
        let settings = Proxy::new(&self.bus, name, path, settings).await.ok()?;
        type All = HashMap<String, HashMap<String, OwnedValue>>;
        let all: All = settings.call("ReadAll", &(vec![SOURCES],)).await.ok()?;
        let all = all.get(SOURCES)?;
        let value = |key: &str| all.get(key).and_then(|v| v.try_clone().ok());
        let list = |key: &str| -> Vec<(String, String)> {
            value(key)
                .and_then(|v| v.try_into().ok())
                .unwrap_or_default()
        };
        let sources = list("sources");
        let per_window = value("per-window").and_then(|v| bool::try_from(v).ok());
        // Each window has its own then, and nobody says which.
        if per_window == Some(true) && sources.len() > 1 {
            return None;
        }
        let options = value("xkb-options").and_then(|v| v.try_into().ok());
        let options: Vec<String> = options.unwrap_or_default();
        // The one that was used last comes first; with a single one there is no such list. GNOME
        // leaves those in it that the user has removed since.
        let mut used = list("mru-sources").into_iter();
        let (kind, name) = used
            .find(|source| sources.contains(source))
            .or_else(|| sources.first().cloned())?;
        // An input method has a layout that only it knows.
        (kind == "xkb").then(|| Layout {
            name,
            options: options.join(","),
        })
    }
}

fn said(missing: &[char]) -> String {
    let mut shown: Vec<String> = missing.iter().take(NAMED).map(char::to_string).collect();
    if missing.len() > NAMED {
        shown.push("…".into());
    }
    format!(
        "Not typed, because GNOME cannot type it with the keyboard layout of this computer: {}",
        shown.join(" ")
    )
}

/// `struct xkb_rule_names`.
#[repr(C)]
struct Rules {
    rules: *const c_char,
    model: *const c_char,
    layout: *const c_char,
    variant: *const c_char,
    options: *const c_char,
}

type Pointer = *mut c_void;

/// A function of libxkbcommon. GTK needs the library on Wayland, so it is there.
fn function(library: Pointer, name: &CStr) -> Option<Pointer> {
    // SAFETY: the library stays open, and the name ends with zero.
    let found = unsafe { libc::dlsym(library, name.as_ptr()) };
    (!found.is_null()).then_some(found)
}

/// The symbols of a layout that GNOME can type. It takes the first key that has one, even where a
/// later one would do, and never looks at the last key.
fn keys(layout: &Layout) -> Option<HashSet<Keysym>> {
    // SAFETY: a library without side effects, which is never closed.
    let library = unsafe { libc::dlopen(c"libxkbcommon.so.0".as_ptr(), libc::RTLD_NOW) };
    if library.is_null() {
        return None;
    }
    macro_rules! load {
        ($name:literal as $kind:ty) => {
            // SAFETY: the type is that of xkbcommon.h.
            unsafe { std::mem::transmute::<Pointer, $kind>(function(library, $name)?) }
        };
    }
    let new_context = load!(c"xkb_context_new" as unsafe extern "C" fn(c_int) -> Pointer);
    let drop_context = load!(c"xkb_context_unref" as unsafe extern "C" fn(Pointer));
    let new_keymap = load!(
        c"xkb_keymap_new_from_names"
            as unsafe extern "C" fn(Pointer, *const Rules, c_int) -> Pointer
    );
    let drop_keymap = load!(c"xkb_keymap_unref" as unsafe extern "C" fn(Pointer));
    let first = load!(c"xkb_keymap_min_keycode" as unsafe extern "C" fn(Pointer) -> u32);
    let last = load!(c"xkb_keymap_max_keycode" as unsafe extern "C" fn(Pointer) -> u32);
    let levels =
        load!(c"xkb_keymap_num_levels_for_key" as unsafe extern "C" fn(Pointer, u32, u32) -> u32);
    let symbols = load!(
        c"xkb_keymap_key_get_syms_by_level"
            as unsafe extern "C" fn(Pointer, u32, u32, u32, *mut *const Keysym) -> c_int
    );

    let (name, variant) = layout.name.split_once('+').unwrap_or((&layout.name, ""));
    let name = CString::new(name).ok()?;
    let variant = CString::new(variant).ok()?;
    let options = CString::new(layout.options.as_str()).ok()?;
    let rules = Rules {
        rules: std::ptr::null(),
        model: std::ptr::null(),
        layout: name.as_ptr(),
        variant: variant.as_ptr(),
        options: options.as_ptr(),
    };
    let mut found = HashMap::new();
    // SAFETY: each pointer is checked before it is used, belongs to this function alone, and the
    // lists of symbols are read while the keymap lives.
    unsafe {
        let context = new_context(0);
        if context.is_null() {
            return None;
        }
        let keymap = new_keymap(context, &rules, 0);
        if !keymap.is_null() {
            for key in first(keymap)..last(keymap) {
                for level in 0..levels(keymap, key, 0) {
                    let mut list = std::ptr::null();
                    let count = symbols(keymap, key, 0, level, &mut list);
                    if count > 0 && !list.is_null() {
                        for &symbol in std::slice::from_raw_parts(list, count as usize) {
                            found.entry(symbol).or_insert(level);
                        }
                    }
                }
            }
            drop_keymap(keymap);
        }
        drop_context(context);
    }
    found.retain(|_, level| *level < LEVELS);
    (!found.is_empty()).then(|| found.into_keys().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_layout_has_what_gnome_can_type_with_its_keys() {
        let has = |name: &str, options: &str, c| {
            let (name, options) = (name.to_owned(), options.to_owned());
            keys(&Layout { name, options }).map(|keys| keys.contains(&char_key(c)))
        };
        if has("us", "", 'a').is_none() {
            eprintln!("not tested: there is no libxkbcommon or no layouts");
            return;
        }
        for (name, c, there) in [
            ("us", 'a', true),
            ("us", '~', true),
            ("us", 'ä', false),
            ("us", '日', false),
            ("de", 'ß', true),
            ("de", 'é', false),
            ("us+intl", 'é', true),
            // With Shift and AltGr.
            ("us+intl", 'É', false),
            ("pl", 'ł', true),
            ("pl", 'Ł', false),
            ("pl", 'L', true),
            ("ru", 'П', true),
            ("ru", 'a', false),
        ] {
            assert_eq!(has(name, "", c), Some(there), "{name} {c}");
        }
        assert_eq!(has("us", "eurosign:e,lv3:ralt_switch", '€'), Some(true));
        assert_eq!(has("no such layout", "", 'a'), None);
    }

    #[test]
    fn a_long_list_is_cut() {
        assert!(said(&['é', 'ñ']).ends_with("computer: é ñ"));
        let many: Vec<char> = ('а'..='я').collect();
        assert!(said(&many).ends_with("к л …"));
    }
}
