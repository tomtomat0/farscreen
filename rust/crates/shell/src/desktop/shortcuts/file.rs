//! The file that notes what the desktop has taken and what the user was told, for the next start.

use std::{io::Write, path::Path};

use super::{Entry, Keys};
use crate::hotkey::{Hotkey, portal_trigger};

/// The desktop has taken them.
const TAKEN: &str = "taken";
/// The user was told that they do not work.
const TOLD: &str = "told";
/// The user has chosen them, and nobody has heard the answer of the desktop. The name is the one that it was
/// asked for; as long as it was not, the one from before.
const ASKED: &str = "asked";
const ALL: [&str; 3] = [TAKEN, TOLD, ASKED];

/// The lines below `what` in the file: a name or an id, and the keys.
fn noted(file: &Path, what: &str) -> Vec<(String, String)> {
    let text = std::fs::read_to_string(file).unwrap_or_default();
    let below = text.lines().skip_while(|line| *line != what).skip(1);
    below
        .take_while(|line| !ALL.contains(line))
        .filter_map(|line| line.split_once(' '))
        .map(|(name, keys)| (name.to_owned(), keys.to_owned()))
        .collect()
}

/// The name and the keys under which the desktop has taken a shortcut.
pub(super) fn noted_entry(file: &Path, id: u16) -> Option<(String, String)> {
    let noted = noted(file, TAKEN);
    (noted.into_iter()).find(|(name, _)| Entry::id_of(name) == Some(id))
}

/// Those of the keys that the desktop has taken before.
pub(super) fn taken(file: &Path, keys: &Keys) -> Vec<Entry> {
    let entry = |(id, key): &(u16, Hotkey)| {
        let (name, trigger) = noted_entry(file, *id)?;
        let (id, key) = (*id, *key);
        (trigger == portal_trigger(&key)).then_some(Entry { id, name, key })
    };
    keys.iter().filter_map(entry).collect()
}

pub(super) fn is_told(file: &Path, keys: &Keys) -> bool {
    let told = noted(file, TOLD);
    let line = |(id, key): &(u16, Hotkey)| (id.to_string(), portal_trigger(key));
    keys.iter().all(|key| told.contains(&line(key)))
}

pub(super) fn note_taken(file: &Path, entries: &[Entry]) {
    let taken = entries.iter();
    let taken = taken.map(|e| (e.name.clone(), portal_trigger(&e.key)));
    write_notes(file, TAKEN, taken.collect());
}

/// The desktop is asked for these from now on. Where the user has chosen other keys meanwhile, those stay, as
/// the settings have them.
pub(super) fn note_asked(file: &Path, entries: &[Entry]) {
    let mut asked = noted(file, ASKED);
    for Entry { id, name, key } in entries {
        let line = (asked.iter_mut()).find(|(name, _)| Entry::id_of(name) == Some(*id));
        match line {
            Some((before, _)) => before.clone_from(name),
            None => asked.push((name.clone(), portal_trigger(key))),
        }
    }
    write_notes(file, ASKED, asked);
}

/// The user has just chosen these. A dialog about others can be open.
pub(super) fn note_chosen(file: &Path, keys: &Keys) {
    let mut asked = noted(file, ASKED);
    for &(id, key) in keys {
        let trigger = portal_trigger(&key);
        let line = (asked.iter_mut()).find(|(name, _)| Entry::id_of(name) == Some(id));
        match line {
            Some((_, before)) => *before = trigger,
            None => asked.push((as_before(file, id, key).name, trigger)),
        }
    }
    write_notes(file, ASKED, asked);
}

/// The answer was no. The settings have these keys until they have followed.
pub(super) fn note_refused(file: &Path, keys: &Keys) {
    let entries = keys.iter().map(|(id, key)| as_before(file, *id, *key));
    note_asked(file, &entries.collect::<Vec<_>>());
}

fn as_before(file: &Path, id: u16, key: Hotkey) -> Entry {
    match noted_entry(file, id) {
        Some((name, _)) => Entry { id, name, key },
        None => Entry::plain(id, key),
    }
}

/// The name for these keys when nobody has heard the answer about them.
pub(super) fn asked_name(file: &Path, (id, key): &(u16, Hotkey)) -> Option<String> {
    let mut asked = noted(file, ASKED).into_iter();
    let is_it = |(name, keys): &(String, String)| {
        Entry::id_of(name) == Some(*id) && *keys == portal_trigger(key)
    };
    asked.find(is_it).map(|(name, _)| name)
}

/// The desktop has given the keys of these.
pub(super) fn note_given(file: &Path, entries: &[Entry]) {
    let mut asked = noted(file, ASKED);
    asked.retain(|(name, keys)| {
        !(entries.iter()).any(|e| e.name == *name && portal_trigger(&e.key) == *keys)
    });
    write_notes(file, ASKED, asked);
}

/// The settings, as they are after a start, have the keys that the desktop has. So they have followed the
/// answer about others.
pub(super) fn note_followed(file: &Path, keys: &Keys) {
    let has = taken(file, keys);
    let mut asked = noted(file, ASKED);
    asked.retain(|(name, keys)| {
        !(has.iter()).any(|e| Entry::id_of(name) == Some(e.id) && portal_trigger(&e.key) != *keys)
    });
    write_notes(file, ASKED, asked);
}

/// The desktop does not have them any more.
pub(super) fn note_gone(file: &Path, entries: &[Entry]) {
    let mut taken = noted(file, TAKEN);
    taken.retain(|(name, _)| !entries.iter().any(|e| e.name == *name));
    write_notes(file, TAKEN, taken);
}

pub(super) fn note_told(file: &Path, keys: &Keys) {
    let mut told = noted(file, TOLD);
    for (id, key) in keys {
        let id = id.to_string();
        told.retain(|(told, _)| *told != id);
        told.push((id, portal_trigger(key)));
    }
    write_notes(file, TOLD, told);
}

/// It works: when it stops to, that is news again.
pub(super) fn note_works(file: &Path, id: u16) {
    let mut told = noted(file, TOLD);
    told.retain(|(told, _)| *told != id.to_string());
    write_notes(file, TOLD, told);
}

/// The lines below `what` are these now.
fn write_notes(file: &Path, what: &str, now: Vec<(String, String)>) {
    let mut text = String::new();
    for part in ALL {
        let lines = match part == what {
            true => now.clone(),
            false => noted(file, part),
        };
        if !lines.is_empty() {
            text.push_str(&format!("{part}\n"));
            text.extend(lines.iter().map(|(name, keys)| format!("{name} {keys}\n")));
        }
    }
    if std::fs::read_to_string(file).unwrap_or_default() == text {
        return;
    }
    if let Err(e) = replace(file, &text) {
        tracing::warn!(%e, "could not note what the desktop did with the shortcuts");
    }
}

/// The program can end at any time, and leaves the old text or the new one.
fn replace(file: &Path, text: &str) -> std::io::Result<()> {
    if let Some(folder) = file.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let new = file.with_extension("tmp");
    let mut writer = std::fs::File::create(&new)?;
    writer.write_all(text.as_bytes())?;
    writer.sync_all()?;
    std::fs::rename(new, file)
}
