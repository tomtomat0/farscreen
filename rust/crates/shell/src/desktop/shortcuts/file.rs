//! The file that notes what the desktop has taken and what the user was told, for the next start.

use std::path::Path;

use super::{Entry, Keys};
use crate::hotkey::{Hotkey, portal_trigger};

/// The desktop has taken them.
const TAKEN: &str = "taken";
/// The user was told that they do not work.
const TOLD: &str = "told";

/// The lines below `what` in the file: a name or an id, and the keys.
fn noted(file: &Path, what: &str) -> Vec<(String, String)> {
    let text = std::fs::read_to_string(file).unwrap_or_default();
    let below = text.lines().skip_while(|line| *line != what).skip(1);
    below
        .take_while(|line| ![TAKEN, TOLD].contains(line))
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
    write_notes(file, &taken.collect::<Vec<_>>(), &noted(file, TOLD));
}

/// The desktop does not have them any more.
pub(super) fn note_gone(file: &Path, entries: &[Entry]) {
    let mut taken = noted(file, TAKEN);
    taken.retain(|(name, _)| !entries.iter().any(|e| e.name == *name));
    write_notes(file, &taken, &noted(file, TOLD));
}

pub(super) fn note_told(file: &Path, keys: &Keys) {
    let mut told = noted(file, TOLD);
    for (id, key) in keys {
        let id = id.to_string();
        told.retain(|(told, _)| *told != id);
        told.push((id, portal_trigger(key)));
    }
    write_notes(file, &noted(file, TAKEN), &told);
}

/// It works: when it stops to, that is news again.
pub(super) fn note_works(file: &Path, id: u16) {
    let mut told = noted(file, TOLD);
    told.retain(|(told, _)| *told != id.to_string());
    write_notes(file, &noted(file, TAKEN), &told);
}

fn write_notes(file: &Path, taken: &[(String, String)], told: &[(String, String)]) {
    let mut text = String::new();
    for (what, lines) in [(TAKEN, taken), (TOLD, told)] {
        if !lines.is_empty() {
            text.push_str(&format!("{what}\n"));
            text.extend(lines.iter().map(|(name, keys)| format!("{name} {keys}\n")));
        }
    }
    if std::fs::read_to_string(file).unwrap_or_default() == text {
        return;
    }
    let folder = file.parent().map_or(Ok(()), std::fs::create_dir_all);
    if let Err(e) = folder.and_then(|()| std::fs::write(file, text)) {
        tracing::warn!(%e, "could not note what the desktop did with the shortcuts");
    }
}
