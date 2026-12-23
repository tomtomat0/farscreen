//! Which characters a GNOME desktop can type now through the portal. It drops every one that its
//! keyboard layout has no key for, types another one for some, and tells nobody.

use super::caps;
use super::chars::char_key;
use super::events::{Event, Keysym};
use crate::linux::bus::{PORTAL, PORTAL_PATH};
use std::collections::HashMap;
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

/// The symbols that a layout has. False where GNOME presses the right key without all that must be held,
/// which types another character.
type Keys = HashMap<Keysym, bool>;

/// What is known about the layout that the desktop uses now.
#[derive(Default)]
struct Active {
    /// One of these. `None` is an input method, whose layout only it knows.
    among: Vec<Option<Layout>>,
    /// GNOME writes it down when the user switches, and has not done so since the list changed.
    unsettled: bool,
    /// The light of Caps Lock tells which layout is active, not what it is made for.
    light_is_layout: bool,
}

/// What comes of a character.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Outcome {
    Typed,
    /// Itself or nothing, depending on the layout.
    Perhaps,
    /// Itself or another one, depending on the layout.
    Doubtful,
    Missing,
}

pub(crate) struct Keyboard {
    bus: Connection,
    active: Active,
    /// `None` for a layout that cannot be read.
    known: Vec<(Layout, Option<Keys>)>,
    /// The desktop did not answer, and is not asked again until then.
    silent: Option<Instant>,
}

impl Keyboard {
    pub fn new(bus: Connection) -> Self {
        Self {
            bus,
            active: Active::default(),
            known: Vec::new(),
            silent: None,
        }
    }

    /// Takes out the characters that would not arrive as they are, turns the others around when Caps
    /// Lock is on, and returns what the user should know about that.
    pub async fn take_out(&mut self, events: &mut Vec<Event>, caps_lock: bool) -> Vec<String> {
        if !events.iter().any(|e| matches!(e, Event::Char(_))) {
            return Vec::new();
        }
        self.look().await;
        let caps_lock = caps_lock && !self.active.light_is_layout;
        let (mut missing, mut locked) = (Vec::new(), Vec::new());
        let (mut doubtful, mut perhaps) = (Vec::new(), Vec::new());
        events.retain_mut(|event| {
            let Event::Char(c) = event else {
                return true;
            };
            let key = if caps_lock {
                caps::turned(*c)
            } else {
                Some(*c)
            };
            let outcome = key.map_or(Outcome::Missing, |key| self.outcome(key));
            let list = match outcome {
                Outcome::Typed => None,
                Outcome::Perhaps => Some(&mut perhaps),
                Outcome::Doubtful => Some(&mut doubtful),
                Outcome::Missing if caps_lock && self.outcome(*c) != Outcome::Missing => {
                    Some(&mut locked)
                }
                Outcome::Missing => Some(&mut missing),
            };
            if let Some(list) = list
                && !list.contains(c)
            {
                list.push(*c);
            }
            *c = key.unwrap_or(*c);
            matches!(outcome, Outcome::Typed | Outcome::Perhaps)
        });
        let unsure = if self.active.unsettled {
            "because Farscreen cannot see which keyboard layout is active (switching it once usually helps)"
        } else {
            "because Farscreen cannot see which keyboard layout is active"
        };
        [
            (
                "Not typed, because GNOME cannot type it with the keyboard layout of this computer",
                "",
                missing,
            ),
            (caps::NOT_TYPED, "", locked),
            ("Not typed, ", unsure, doubtful),
            ("Perhaps not typed, ", unsure, perhaps),
        ]
        .into_iter()
        .filter(|(.., chars)| !chars.is_empty())
        .map(|(what, why, chars)| said(&format!("{what}{why}"), &chars))
        .collect()
    }

    /// Asks which layout is active; the user can change it between two texts.
    async fn look(&mut self) {
        if self.silent.is_some_and(|until| until > Instant::now()) {
            return;
        }
        match tokio::time::timeout(LIMIT, self.active()).await {
            Ok(active) => self.active = active.unwrap_or_default(),
            // The last answer still is the best guess.
            Err(_) => {
                tracing::debug!("the desktop does not say which keyboard layout it has");
                self.silent = Some(Instant::now() + PAUSE);
            }
        }
        let used = |layout: &Layout| self.active.among.iter().flatten().any(|l| l == layout);
        self.known.retain(|(layout, _)| used(layout));
        for layout in self.active.among.iter().flatten() {
            if !self.known.iter().any(|(known, _)| known == layout) {
                self.known.push((layout.clone(), keys(layout)));
            }
        }
    }

    fn outcome(&self, c: char) -> Outcome {
        let (mut right, mut wrong, mut nothing) = (false, false, false);
        let mut add = |layout: Option<&Layout>| {
            let known = self.known.iter().find(|(known, _)| Some(known) == layout);
            match known.and_then(|(_, keys)| keys.as_ref()) {
                Some(keys) => match keys.get(&char_key(c)) {
                    Some(true) => right = true,
                    Some(false) => wrong = true,
                    None => nothing = true,
                },
                // Almost every layout has the letters and signs of ASCII.
                None => {
                    right = true;
                    nothing |= !c.is_ascii();
                }
            }
        };
        if self.active.among.is_empty() {
            add(None);
        }
        for layout in &self.active.among {
            add(layout.as_ref());
        }
        match (right, wrong, nothing) {
            (false, ..) => Outcome::Missing,
            (_, true, _) => Outcome::Doubtful,
            (.., true) => Outcome::Perhaps,
            _ => Outcome::Typed,
        }
    }

    async fn active(&self) -> Option<Active> {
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
        let options = value("xkb-options").and_then(|v| v.try_into().ok());
        let options: Vec<String> = options.unwrap_or_default();
        let options = options.join(",");
        let sources = list("sources");
        let per_window = value("per-window").and_then(|v| bool::try_from(v).ok());
        let (sources, unsettled) = if sources.len() < 2 {
            (sources, false)
        } else if per_window == Some(true) {
            // Each window has its own then, and nobody says which.
            (sources, false)
        } else {
            // The one that was used last comes first. GNOME writes this list only when the user
            // switches, so one that lacks a layout is from before a change of the layouts, and that
            // may have changed the active one as well. Those that were removed since stay in it.
            let used = list("mru-sources");
            let settled = sources.iter().all(|source| used.contains(source));
            match used.into_iter().find(|source| sources.contains(source)) {
                Some(active) if settled => (vec![active], false),
                _ => (sources, true),
            }
        };
        let layout = |(kind, name): (String, String)| {
            let options = options.clone();
            (kind == "xkb").then_some(Layout { name, options })
        };
        Some(Active {
            among: sources.into_iter().map(layout).collect(),
            unsettled,
            light_is_layout: caps::light_is_layout(&options),
        })
    }
}

/// Names the characters that something was about.
pub(crate) fn said(what: &str, chars: &[char]) -> String {
    let mut shown: Vec<String> = chars.iter().take(NAMED).map(char::to_string).collect();
    if chars.len() > NAMED {
        shown.push("…".into());
    }
    format!("{what}: {}", shown.join(" "))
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

/// The symbols of a layout. GNOME takes the first key that has one, even where a later one would do, and
/// never looks at the last key.
fn keys(layout: &Layout) -> Option<Keys> {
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
    let mut found = Keys::new();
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
                            found.entry(symbol).or_insert(level < LEVELS);
                        }
                    }
                }
            }
            drop_keymap(keymap);
        }
        drop_context(context);
    }
    (!found.is_empty()).then_some(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_layout_has_what_gnome_can_type_with_its_keys() {
        let has = |name: &str, options: &str, c| {
            let (name, options) = (name.to_owned(), options.to_owned());
            keys(&Layout { name, options }).map(|keys| keys.get(&char_key(c)) == Some(&true))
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
        assert!(said("Not typed", &['é', 'ñ']) == "Not typed: é ñ");
        let many: Vec<char> = ('а'..='я').collect();
        assert!(said("Not typed", &many).ends_with("к л …"));
    }
}
