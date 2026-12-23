//! What a paired phone may see of the app state: no file paths, addresses, protocol facts or
//! secrets. Port of `server/projection.ts`.

use farscreen_model::{AppState, Platform, RemoteState};

/// The part of `state` a phone may see, named `host_name`.
pub(super) fn project(state: &AppState, host_name: &str) -> RemoteState {
    let mut receivers = state.receivers.clone();
    for receiver in &mut receivers {
        receiver.host.clear();
        receiver.port = 0;
        receiver.meta.clear();
        scrub_optional(&mut receiver.note);
    }
    // Editors and file managers put full paths into their window titles.
    let mut sources = state.sources.clone();
    for source in &mut sources {
        scrub(&mut source.name);
    }
    let mut sessions = state.sessions.clone();
    for session in &mut sessions {
        scrub_optional(&mut session.error);
    }
    let mut queue = state.queue.clone();
    scrub_optional(&mut queue.playback.error);
    for item in &mut queue.items {
        // `name` is the file name without its folder; it stands in for the path.
        scrub(&mut item.name);
        item.path.clone_from(&item.name);
        scrub(&mut item.title);
        scrub_optional(&mut item.error);
        // Not in the TypeScript, cheap: labels of side files are made from their names.
        for track in &mut item.subtitles {
            scrub(&mut track.label);
        }
    }
    let mut notices = state.notices.clone();
    for notice in &mut notices {
        scrub(&mut notice.text);
    }
    RemoteState {
        host_name: host_name.to_owned(),
        platform: Some(state.platform).filter(|platform| *platform != Platform::Windows),
        selected_source: state.selected_source.clone(),
        sources,
        receivers,
        sessions,
        queue,
        notices,
        settings: (&state.settings).into(),
    }
}

fn scrub(text: &mut String) {
    if text.contains(['/', '\\']) {
        *text = scrub_paths(text);
    }
}

/// Scrubs the error text of a command's answer, or of anything else a phone sees.
pub(super) fn scrub_optional(text: &mut Option<String>) {
    if let Some(text) = text {
        scrub(text);
    }
}

/// Reduces absolute paths inside a sentence to the file name at their end.
///
/// Same as the two regular expressions of `scrubPaths`: a drive or UNC path after a non-letter,
/// and a Unix path under a usual root after a space, quote or parenthesis, each up to the last
/// separator before a quote or line end.
pub(super) fn scrub_paths(text: &str) -> String {
    let windows = strip(text, windows_prefix, |c| matches!(c, '\\' | '/'), true);
    strip(&windows, unix_prefix, |c| c == '/', false)
}

/// Length of `C:\` (not `C://`) or `\\` at the start of `rest`, after a non-letter.
fn windows_prefix(rest: &str, before: Option<char>) -> Option<usize> {
    if before.is_some_and(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    match rest.as_bytes() {
        [drive, b':', b'\\' | b'/', next, ..] if drive.is_ascii_alphabetic() && *next != b'/' => {
            Some(3)
        }
        [b'\\', b'\\', ..] => Some(2),
        _ => None,
    }
}

const UNIX_ROOTS: [&str; 10] = [
    "home", "Users", "root", "tmp", "var", "mnt", "media", "Volumes", "opt", "srv",
];

/// Length of `/home/` and the like at the start of `rest`, after a space, quote or parenthesis.
fn unix_prefix(rest: &str, before: Option<char>) -> Option<usize> {
    if before.is_some_and(|c| !(js_space(c) || matches!(c, '"' | '\'' | '('))) {
        return None;
    }
    let tail = rest.strip_prefix('/')?;
    UNIX_ROOTS.iter().find_map(|root| {
        let after = tail.strip_prefix(root)?.strip_prefix('/')?;
        Some(rest.len() - after.len())
    })
}

/// JavaScript's `\s`. Not `char::is_whitespace`, which lacks U+FEFF (a path behind it would reach
/// phones) and has U+0085.
fn js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// Removes every path that `prefix` finds, up to the last separator of its run. With
/// `need_separator`, a prefix without a separator after it is no path.
fn strip(
    text: &str,
    prefix: fn(&str, Option<char>) -> Option<usize>,
    separator: fn(char) -> bool,
    need_separator: bool,
) -> String {
    // Windows paths stop at `"'<>|`, Unix paths only at quotes; both at line ends.
    let stops = |c: char| {
        matches!(c, '"' | '\'' | '\r' | '\n') || (need_separator && matches!(c, '<' | '>' | '|'))
    };
    let mut result = String::with_capacity(text.len());
    let mut kept = 0;
    let mut before = None;
    let mut i = 0;
    while i < text.len() {
        let rest = &text[i..];
        // A match takes the character before it, so the next one cannot start right after.
        let after_match = kept > 0 && i == kept;
        let found = if after_match {
            None
        } else {
            prefix(rest, before)
        };
        if let Some(head) = found {
            let run_end = rest[head..]
                .find(stops)
                .map_or(rest.len(), |end| head + end);
            let last = rest[head..run_end].rfind(separator).map(|at| head + at + 1);
            let end = match last {
                Some(end) => Some(end),
                None if need_separator => None,
                None => Some(head),
            };
            if let Some(end) = end {
                result.push_str(&text[kept..i]);
                kept = i + end;
                i = kept;
                before = None;
                continue;
            }
        }
        let c = rest.chars().next().unwrap_or_default();
        before = Some(c);
        i += c.len_utf8();
    }
    result.push_str(&text[kept..]);
    result
}
