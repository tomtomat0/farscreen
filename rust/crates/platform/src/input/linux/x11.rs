//! Remote input on X11: the XTEST extension.
//!
//! Characters that the keyboard layout lacks are put onto keys that have no meaning, typed there,
//! and taken off again when the input thread rests.
//!
//! The keyboard and the buttons belong to the X server and stay as they are when a program dies. What
//! has to be undone is therefore noted there too, and the next start does it.

use super::chars::char_key;
use super::events::{Event, Keysym, events, keysym};
use crate::input::map::Step;
use crate::input::worker::Sink;
use crate::linux::bus::Bus;
use crate::linux::lock::{LOCKED, LockWatch};
use farscreen_model::PointerButton;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xkb::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, KeyButMask, ModMask, PropMode, WindowClass,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

const BLOCKED: &str =
    "Farscreen could not control this computer: the X server did not take input from it.";

/// Event codes of the core protocol, which XTEST takes.
const KEY_PRESS: u8 = 2;
const KEY_RELEASE: u8 = 3;
const BUTTON_PRESS: u8 = 4;
const BUTTON_RELEASE: u8 = 5;
const MOTION: u8 = 6;

/// A wheel notch in the units of the steps.
const NOTCH: i32 = 120;
/// Programs look a key up when they get to its event. A key gets another character only this long
/// after its last use.
const SETTLE: Duration = Duration::from_millis(150);
/// For programs that take a changed keyboard in later than the keys that follow it.
const TAKE_IN: Duration = Duration::from_millis(20);
/// The keyboard without a second group and without the modifier for a third level.
const LAYOUT_COLUMNS: usize = 2;
/// The selection that the copy with a note owns, and the property of the root window with the note:
/// the held buttons as bits, then a key and its character for each borrowed key.
const NOTE: &[u8] = b"_FARSCREEN_INPUT";
/// The note is not longer than this.
const NOTE_LIMIT: u32 = 1024;

/// Connects with the first input and again after the X server has gone.
pub(crate) struct X11Sink {
    /// `None` is the one of `DISPLAY`.
    display: Option<String>,
    link: Mutex<Option<Link>>,
    /// The input thread is to end, so what is typed right now is broken off.
    leaving: Arc<AtomicBool>,
    lock: Mutex<LockWatch>,
    /// The last input was not taken because the screen is locked.
    locked: AtomicBool,
}

impl X11Sink {
    /// `system` is the bus of logind.
    pub fn new(display: Option<String>, system: Bus) -> Self {
        Self {
            display,
            link: Mutex::default(),
            leaving: Arc::default(),
            lock: Mutex::new(LockWatch::new(system)),
            locked: AtomicBool::new(false),
        }
    }
}

/// After a panic they are as good as before.
fn open<T>(slot: &Mutex<T>) -> MutexGuard<'_, T> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Undoes what a copy left behind that was killed, on a thread of its own: at the start of the
/// program, as a held button or a changed keyboard is in the way of everybody.
pub(crate) fn tidy_later(display: Option<String>) {
    let tidy = move || {
        let done = (|| {
            let (x11, screen) = x11rb::connect(display.as_deref())?;
            let root = x11.setup().roots[screen].root;
            tidy(&x11, root, None)
        })();
        if let Err(e) = done {
            tracing::debug!("could not look for changes to the keyboard: {e}");
        }
    };
    let thread = std::thread::Builder::new().name("farscreen-tidy".into());
    if let Err(e) = thread.spawn(tidy) {
        tracing::warn!("could not look for changes to the keyboard: {e}");
    }
}

impl Sink for X11Sink {
    fn send(&self, steps: &[Step]) -> usize {
        let mut events = events(steps);
        // A locker is a program like others here, and would take a password from the remote.
        let locked = open(&self.lock).is_locked();
        self.locked.store(locked, Ordering::Release);
        let mut slot = open(&self.link);
        if locked {
            // What was held before is let go.
            events.retain(|e| matches!(e, Event::Button { down: false, .. }));
            if events.is_empty() || slot.is_none() {
                return 0;
            }
        }
        let sent = (|| {
            let link = match &mut *slot {
                Some(link) => link,
                empty => {
                    let leaving = self.leaving.clone();
                    empty.insert(Link::open(self.display.as_deref(), leaving)?)
                }
            };
            link.send(&events)
        })();
        match sent {
            Ok(()) => steps.len(),
            Err(e) => {
                tracing::warn!("the X server did not take input: {e}");
                *slot = None;
                0
            }
        }
    }

    fn blocked(&self) -> &'static str {
        if self.locked.load(Ordering::Acquire) {
            LOCKED
        } else {
            BLOCKED
        }
    }

    fn interrupt(&self) {
        self.leaving.store(true, Ordering::Release);
    }

    fn rest(&self) {
        let link = open(&self.link).take();
        self.leaving.store(false, Ordering::Release);
        if let Some(mut link) = link
            && let Err(e) = link.restore()
        {
            tracing::debug!("the keyboard keeps borrowed keys: {e}");
        }
    }
}

/// Adds `by` to what was turned less than a notch so far. Returns the whole notches.
fn turn(kept: &mut i32, by: i32) -> i32 {
    // The two directions come one after the other, each with nothing for the other one.
    if by == 0 {
        return 0;
    }
    // Turning back starts at once.
    *kept = if (*kept < 0) == (by < 0) {
        *kept + by
    } else {
        by
    };
    let notches = *kept / NOTCH;
    *kept -= notches * NOTCH;
    notches
}

/// A key without a meaning of its own, and what we made of it.
struct Spare {
    code: u8,
    key: Option<Keysym>,
    used: Option<Instant>,
}

struct Link {
    x11: RustConnection,
    root: u32,
    /// Turned less than a notch so far: up and right.
    wheel: (i32, i32),
    /// Tapped before typing, never borrowed.
    idle_key: Option<u8>,
    spares: Vec<Spare>,
    xkb: bool,
    /// The buttons that are down because of us: bit 0 is button 1.
    held: u32,
    /// Where the note goes. `None` when another copy uses this display and has one.
    note: Option<Atom>,
    leaving: Arc<AtomicBool>,
}

/// The keyboard layout as the X server describes it now.
struct Layout {
    first: u8,
    columns: usize,
    keys: Vec<Keysym>,
    /// 0 to 3.
    group: usize,
    caps_lock: bool,
}

impl Layout {
    fn rows(&self) -> impl Iterator<Item = (u8, &[Keysym])> {
        (self.first..=u8::MAX).zip(self.keys.chunks_exact(self.columns.max(1)))
    }

    /// The key that types `key` in the group in use, and whether with Shift.
    fn find(&self, key: Keysym) -> Option<(u8, bool)> {
        // Further groups do not have a fixed place in this table: such characters are borrowed.
        let start = match self.group {
            0 => 0,
            1 => LAYOUT_COLUMNS,
            _ => return None,
        };
        self.rows().find_map(|(code, row)| {
            let mut columns = row.get(start..start + LAYOUT_COLUMNS).unwrap_or_default();
            if columns.iter().all(|&k| k == 0) {
                // A key with one group has it in all.
                columns = row.get(..LAYOUT_COLUMNS).unwrap_or(row);
            }
            let level = columns.iter().position(|&k| k == key)?;
            Some((code, level == 1))
        })
    }

    /// A key that has `key` without Shift, in any group: for keys that do not type.
    fn find_plain(&self, key: Keysym) -> Option<u8> {
        let has = |row: &[Keysym]| row.iter().step_by(LAYOUT_COLUMNS).any(|&k| k == key);
        self.rows().find_map(|(code, row)| has(row).then_some(code))
    }
}

/// Puts right what a note says that nobody has any more, and takes the note over for `owner`. False
/// when the copy that wrote it still runs.
fn tidy(x11: &RustConnection, root: u32, owner: Option<u32>) -> Result<bool> {
    let atom = x11.intern_atom(false, NOTE)?.reply()?.atom;
    // Another copy must not begin a note between the question and the end of this.
    x11.grab_server()?;
    let done = (|| {
        if x11.get_selection_owner(atom)?.reply()?.owner != x11rb::NONE {
            return Ok(false);
        }
        let note = x11.get_property(true, root, atom, AtomEnum::CARDINAL, 0, NOTE_LIMIT)?;
        let note: Vec<u32> = (note.reply()?.value32()).map_or_else(Vec::new, Iterator::collect);
        if let Some((held, keys)) = note.split_first() {
            tracing::info!("putting the keyboard and the mouse back in order");
            for button in (1..=3).filter(|b| held & (1 << (b - 1)) != 0) {
                x11.xtest_fake_input(BUTTON_RELEASE, button, 0, root, 0, 0, 0)?;
            }
            for &[code, key] in keys.as_chunks::<2>().0 {
                let Ok(code) = u8::try_from(code) else {
                    continue;
                };
                // Only while nobody has given it a meaning since.
                let now = x11.get_keyboard_mapping(code, 1)?.reply();
                let ours = |now: &[Keysym]| now.iter().all(|&k| k == key || k == 0);
                if now.is_ok_and(|now| ours(&now.keysyms)) {
                    x11.change_keyboard_mapping(1, code, 2, &[0, 0])?;
                }
            }
        }
        if let Some(owner) = owner {
            x11.set_selection_owner(owner, atom, x11rb::CURRENT_TIME)?;
        }
        Ok(true)
    })();
    x11.ungrab_server()?;
    x11.get_input_focus()?.reply()?;
    done
}

impl Link {
    fn open(display: Option<&str>, leaving: Arc<AtomicBool>) -> Result<Self> {
        let (x11, screen) = x11rb::connect(display)?;
        let root = x11.setup().roots[screen].root;
        x11.xtest_get_version(2, 2)?.reply()?;
        let xkb = x11
            .xkb_use_extension(1, 0)?
            .reply()
            .is_ok_and(|r| r.supported);
        // Owns the selection, and with it the note, for as long as this connection lives.
        let owner = x11.generate_id()?;
        let values = CreateWindowAux::new();
        x11.create_window(
            0,
            owner,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &values,
        )?;
        let note = if tidy(&x11, root, Some(owner))? {
            Some(x11.intern_atom(false, NOTE)?.reply()?.atom)
        } else {
            None
        };
        let mut link = Self {
            x11,
            root,
            wheel: (0, 0),
            idle_key: None,
            spares: Vec::new(),
            xkb,
            held: 0,
            note,
            leaving,
        };
        let layout = link.layout()?;
        let unused = layout.rows().filter(|(_, row)| row.iter().all(|&k| k == 0));
        let mut unused = unused.map(|(code, _)| code);
        link.idle_key = unused.next();
        link.spares = unused
            .map(|code| Spare {
                code,
                key: None,
                used: None,
            })
            .collect();
        Ok(link)
    }

    fn send(&mut self, events: &[Event]) -> Result<()> {
        // The server tells everybody about changed keyboards; nothing here needs to know.
        while self.x11.poll_for_event()?.is_some() {}
        let mut rest = events;
        while let Some(&event) = rest.first() {
            if event.is_keyboard() {
                let count = rest.iter().take_while(|e| e.is_keyboard()).count();
                self.keyboard(&rest[..count])?;
                rest = &rest[count..];
                continue;
            }
            match event {
                Event::Move { dx, dy } => self.pointer(dx, dy)?,
                Event::Wheel { v, h } => self.scroll(v, h)?,
                Event::Button { button, down } => {
                    let number = match button {
                        PointerButton::Left => 1,
                        PointerButton::Middle => 2,
                        PointerButton::Right => 3,
                    };
                    let bit = 1 << (number - 1);
                    if down {
                        self.held |= bit;
                        self.write_note()?;
                        self.fake(BUTTON_PRESS, number)?;
                    } else {
                        self.held &= !bit;
                        self.fake(BUTTON_RELEASE, number)?;
                        self.write_note()?;
                    }
                }
                Event::Key { .. } | Event::Char(_) => {}
            }
            rest = &rest[1..];
        }
        // Waits until the server has done all of it, and learns whether the connection still is.
        self.sync()
    }

    /// Notes what the next start has to undo if this one never gets to it.
    fn write_note(&self) -> Result<()> {
        let Some(atom) = self.note else { return Ok(()) };
        let mut note = vec![self.held];
        for spare in &self.spares {
            note.extend(
                (spare.key)
                    .into_iter()
                    .flat_map(|key| [spare.code.into(), key]),
            );
        }
        if note == [0] {
            self.x11.delete_property(self.root, atom)?;
        } else {
            let kind = AtomEnum::CARDINAL;
            (self.x11).change_property32(PropMode::REPLACE, self.root, atom, kind, &note)?;
        }
        Ok(())
    }

    fn sync(&self) -> Result<()> {
        self.x11.get_input_focus()?.reply()?;
        Ok(())
    }

    fn fake(&self, kind: u8, detail: u8) -> Result<()> {
        self.x11
            .xtest_fake_input(kind, detail, 0, self.root, 0, 0, 0)?;
        Ok(())
    }

    /// Moves to a place on the whole screen area, so that no pointer acceleration of the server
    /// comes on top of ours.
    fn pointer(&self, dx: i32, dy: i32) -> Result<()> {
        let at = self.x11.query_pointer(self.root)?.reply()?;
        let size = self.x11.get_geometry(at.root)?.reply()?;
        let to = |from: i16, step: i32, size: u16| {
            let last = i32::from(size).min(i32::from(i16::MAX)) - 1;
            (i32::from(from) + step).clamp(0, last.max(0)) as i16
        };
        let (x, y) = (
            to(at.root_x, dx, size.width),
            to(at.root_y, dy, size.height),
        );
        // The detail 0 says that this is a place, not a step.
        self.x11.xtest_fake_input(MOTION, 0, 0, at.root, x, y, 0)?;
        Ok(())
    }

    /// Buttons 4 to 7 are the wheel, one click a notch.
    fn scroll(&mut self, v: i32, h: i32) -> Result<()> {
        let (up, right) = (turn(&mut self.wheel.0, v), turn(&mut self.wheel.1, h));
        for (notches, plus, minus) in [(up, 4, 5), (right, 7, 6)] {
            let button = if notches > 0 { plus } else { minus };
            for _ in 0..notches.abs() {
                self.fake(BUTTON_PRESS, button)?;
                self.fake(BUTTON_RELEASE, button)?;
            }
        }
        Ok(())
    }

    fn layout(&self) -> Result<Layout> {
        let setup = self.x11.setup();
        let (first, last) = (setup.min_keycode, setup.max_keycode);
        let keys = self
            .x11
            .get_keyboard_mapping(first, last - first + 1)?
            .reply()?;
        let mask = self.x11.query_pointer(self.root)?.reply()?.mask;
        Ok(Layout {
            first,
            columns: usize::from(keys.keysyms_per_keycode),
            keys: keys.keysyms,
            // Where XKB puts the group into the state.
            group: usize::from(u16::from(mask) >> 13 & 3),
            caps_lock: mask.contains(KeyButMask::LOCK),
        })
    }

    /// The layout without the keys we borrowed. Somebody may have set another one since: what we
    /// had on it is gone then, and a key that has a meaning now is no longer ours to borrow.
    fn own_layout(&mut self) -> Result<Layout> {
        let mut layout = self.layout()?;
        let (first, columns) = (layout.first, layout.columns);
        self.spares.retain_mut(|spare| {
            let start = usize::from(spare.code - first) * columns;
            let Some(row) = layout.keys.get_mut(start..start + columns) else {
                return false;
            };
            let empty = row.iter().all(|&k| k == 0);
            let ours = (spare.key).is_some_and(|key| row.iter().all(|&k| k == key || k == 0));
            if empty {
                spare.key = None;
            } else if ours {
                row.fill(0);
            }
            empty || ours
        });
        Ok(layout)
    }

    /// Keys and characters, in order.
    fn keyboard(&mut self, events: &[Event]) -> Result<()> {
        // Each keyboard has a layout, and the server uses the one of the keyboard that was pressed
        // last. A key without a meaning makes that ours before the layout is read.
        if let Some(code) = self.idle_key {
            self.fake(KEY_PRESS, code)?;
            self.fake(KEY_RELEASE, code)?;
        }
        let layout = self.own_layout()?;
        let typed = |e: &Event| matches!(e, Event::Char(_));
        // Caps Lock would turn letters around, in ways that differ between programs.
        let unlock = layout.caps_lock && self.xkb && events.iter().any(typed);
        if unlock {
            self.caps_lock(false)?;
        }
        let done = self.type_all(&layout, events);
        if unlock {
            self.caps_lock(true)?;
        }
        done
    }

    fn type_all(&mut self, layout: &Layout, events: &[Event]) -> Result<()> {
        let mut rest = events;
        while !rest.is_empty() && !self.leaving.load(Ordering::Acquire) {
            // As many events as there are spare keys for them.
            let mut missing: Vec<Keysym> = Vec::new();
            let count = rest
                .iter()
                .take_while(|event| {
                    let key = match **event {
                        Event::Char(c) => Some(char_key(c)).filter(|&k| layout.find(k).is_none()),
                        Event::Key { key, .. } => {
                            Some(key).filter(|&k| layout.find_plain(k).is_none())
                        }
                        _ => None,
                    };
                    match key {
                        Some(key) if missing.contains(&key) => true,
                        Some(_) if missing.len() >= self.spares.len() => false,
                        Some(key) => {
                            missing.push(key);
                            true
                        }
                        None => true,
                    }
                })
                .count();
            if count == 0 {
                return Err("this keyboard has no unused key to type with".into());
            }
            self.borrow_keys(&missing)?;
            for event in &rest[..count] {
                match *event {
                    Event::Key { key, down } => {
                        let code = layout.find_plain(key).or_else(|| self.borrowed(key));
                        let kind = if down { KEY_PRESS } else { KEY_RELEASE };
                        if let Some(code) = code {
                            self.fake(kind, code)?;
                        }
                    }
                    Event::Char(c) => {
                        let key = char_key(c);
                        let found = layout.find(key);
                        let found = found.or_else(|| Some((self.borrowed(key)?, false)));
                        if let Some((code, shift)) = found {
                            self.tap(layout, code, shift)?;
                        }
                    }
                    _ => {}
                }
            }
            rest = &rest[count..];
        }
        Ok(())
    }

    fn tap(&self, layout: &Layout, code: u8, shift: bool) -> Result<()> {
        let shift = shift.then(|| layout.find_plain(keysym::SHIFT_L)).flatten();
        if let Some(shift) = shift {
            self.fake(KEY_PRESS, shift)?;
        }
        self.fake(KEY_PRESS, code)?;
        self.fake(KEY_RELEASE, code)?;
        if let Some(shift) = shift {
            self.fake(KEY_RELEASE, shift)?;
        }
        Ok(())
    }

    /// The borrowed key that has `key` now.
    fn borrowed(&mut self, key: Keysym) -> Option<u8> {
        let spare = self.spares.iter_mut().find(|s| s.key == Some(key))?;
        spare.used = Some(Instant::now());
        Some(spare.code)
    }

    /// Puts every one of `keys` onto a spare key. There are not more than those.
    fn borrow_keys(&mut self, keys: &[Keysym]) -> Result<()> {
        let there = |key| self.spares.iter().any(|s| s.key == Some(key));
        let missing: Vec<Keysym> = keys.iter().copied().filter(|&k| !there(k)).collect();
        if missing.is_empty() {
            return Ok(());
        }
        // Free ones first, then those not used for the longest time.
        let mut order: Vec<usize> = (0..self.spares.len())
            .filter(|&i| self.spares[i].key.is_none_or(|k| !keys.contains(&k)))
            .collect();
        order.sort_by_key(|&i| (self.spares[i].key.is_some(), self.spares[i].used));
        order.truncate(missing.len());
        let last_use = order.iter().filter_map(|&i| self.spares[i].used).max();
        if let Some(used) = last_use {
            self.sync()?;
            std::thread::sleep(SETTLE.saturating_sub(used.elapsed()));
        }
        for (&i, &key) in order.iter().zip(&missing) {
            self.spares[i].key = Some(key);
        }
        order.sort_by_key(|&i| self.spares[i].code);
        self.write_note()?;
        self.put(&order)?;
        self.sync()?;
        std::thread::sleep(TAKE_IN);
        Ok(())
    }

    /// Tells the server what is on these spare keys, neighbours in one request: every request makes
    /// all programs read the keyboard again.
    fn put(&self, sorted: &[usize]) -> Result<()> {
        let spares = &self.spares;
        for run in sorted.chunk_by(|&a, &b| spares[a].code + 1 == spares[b].code) {
            // Twice, so that Shift changes nothing.
            let keys: Vec<Keysym> = run
                .iter()
                .flat_map(|&i| [spares[i].key.unwrap_or(0); 2])
                .collect();
            let (count, first) = (u8::try_from(run.len())?, spares[run[0]].code);
            self.x11.change_keyboard_mapping(count, first, 2, &keys)?;
        }
        Ok(())
    }

    /// Takes our characters off the keys that still have them.
    fn restore(&mut self) -> Result<()> {
        if self.spares.iter().all(|s| s.key.is_none()) {
            return Ok(());
        }
        let last_use = self.spares.iter().filter_map(|s| s.used).max();
        if let Some(used) = last_use {
            std::thread::sleep(SETTLE.saturating_sub(used.elapsed()));
        }
        self.own_layout()?;
        let mut ours = Vec::new();
        for (i, spare) in self.spares.iter_mut().enumerate() {
            if spare.key.take().is_some() {
                ours.push(i);
            }
        }
        self.put(&ours)?;
        self.write_note()?;
        self.sync()
    }

    fn caps_lock(&self, on: bool) -> Result<()> {
        let lock = if on {
            ModMask::LOCK
        } else {
            ModMask::default()
        };
        self.x11.xkb_latch_lock_state(
            u16::from(xkb::ID::USE_CORE_KBD),
            ModMask::LOCK,
            lock,
            false,
            xkb::Group::M1,
            ModMask::default(),
            false,
            0,
        )?;
        Ok(())
    }
}
