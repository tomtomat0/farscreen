//! Subtitles: finds files next to a film (Movie.srt, Movie.en.srt, Movie.de.forced.ass) and turns
//! SubRip, WebVTT and simple ASS or SSA into WebVTT, shifted in time for converted streams that
//! start part-way into the file. Written by hand: the crate has no regular expressions.

use crate::languages::{language_name, normalize_language};
use crate::parse_audio::utf16;
use farscreen_model::SubtitleTrack;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The kind of a subtitle file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubtitleFormat {
    /// SubRip.
    Srt,
    /// WebVTT.
    Vtt,
    /// ASS and SSA.
    Ass,
}

/// A subtitle file next to a film.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sidecar {
    /// The subtitle file.
    pub path: PathBuf,
    /// Its kind, from the extension.
    pub format: SubtitleFormat,
    /// The name shown in menus.
    pub label: String,
    /// Language tag from the file name, like `en`.
    pub language: Option<String>,
    /// `forced` is in the file name.
    pub forced: bool,
}

const MAX_DIR_ENTRIES: usize = 20_000;
const MAX_SIDECARS: usize = 24;
/// Larger "subtitle" files are certainly something else.
pub const MAX_SUBTITLE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_CUES: usize = 100_000;
const MAX_TIME: f64 = 100.0 * 3600.0;

fn format_of(ext: &str) -> Option<SubtitleFormat> {
    match ext {
        "srt" => Some(SubtitleFormat::Srt),
        "vtt" => Some(SubtitleFormat::Vtt),
        "ass" | "ssa" => Some(SubtitleFormat::Ass),
        _ => None,
    }
}

/// `xx`, `xxx`, `xx-YY` or `xx_yyyy`: what may name a language in a file name.
fn looks_like_language(token: &str) -> bool {
    let (primary, rest) = match token.find(['-', '_']) {
        Some(at) => (token.get(..at).unwrap_or_default(), token.get(at + 1..)),
        None => (token, None),
    };
    let primary_ok =
        (2..=3).contains(&primary.len()) && primary.bytes().all(|b| b.is_ascii_alphabetic());
    let rest_ok = rest
        .is_none_or(|r| (2..=8).contains(&r.len()) && r.bytes().all(|b| b.is_ascii_alphanumeric()));
    primary_ok && rest_ok
}

/// Subtitle files that belong to `media`, the plain name first. Reads the folder: run it on
/// the blocking pool.
pub fn find_sidecars(media: &Path) -> Vec<Sidecar> {
    let (Some(dir), Some(base)) = (media.parent(), media.file_stem()) else {
        return Vec::new();
    };
    let base = base.to_string_lossy().into_owned();
    let base_lower = base.to_lowercase();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .take(MAX_DIR_ENTRIES)
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .collect();
    names.sort();
    let mut found = Vec::new();
    for name in names {
        let path = dir.join(&name);
        let ext = Path::new(&name)
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let Some(format) = format_of(&ext) else {
            continue;
        };
        if !name.to_lowercase().starts_with(&base_lower) {
            continue;
        }
        let Some(middle) = name.get(base.len()..name.len() - ext.len() - 1) else {
            continue;
        };
        if !middle.is_empty() && !middle.starts_with('.') {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_SUBTITLE_BYTES {
            continue;
        }
        let mut language = None;
        let mut rest = Vec::new();
        let mut forced = false;
        for token in middle.split('.').filter(|t| !t.is_empty()) {
            let tag = normalize_language(Some(token));
            if token.eq_ignore_ascii_case("forced") {
                forced = true;
            } else if language.is_none()
                && looks_like_language(token)
                && language_name(tag.as_deref()).is_some()
            {
                language = tag;
            } else {
                rest.push(token);
            }
        }
        let named = language_name(language.as_deref());
        let rest = rest.join(" ");
        let mut label = match named {
            Some(name) if rest.is_empty() => name.to_owned(),
            Some(name) => format!("{name} ({rest})"),
            None if rest.is_empty() => "Subtitles".to_owned(),
            None => rest,
        };
        if forced {
            label.push_str(" (forced)");
        }
        found.push(Sidecar {
            path,
            format,
            label,
            language,
            forced,
        });
        if found.len() >= MAX_SIDECARS {
            break;
        }
    }
    // Shorter paths first, then in the order of the names, as `localeCompare` sorts them.
    found.sort_by(|a, b| {
        let (a, b) = (a.path.to_string_lossy(), b.path.to_string_lossy());
        let length = |s: &str| s.encode_utf16().count();
        length(&a)
            .cmp(&length(&b))
            .then_with(|| a.to_lowercase().cmp(&b.to_lowercase()))
            .then_with(|| b.cmp(&a))
    });
    found
}

/// Windows-1252 for 0x80 to 0x9f; the five unused bytes stay as they are.
const CP1252: [u16; 32] = [
    0x20ac, 0x81, 0x201a, 0x0192, 0x201e, 0x2026, 0x2020, 0x2021, 0x02c6, 0x2030, 0x0160, 0x2039,
    0x0152, 0x8d, 0x017d, 0x8f, 0x90, 0x2018, 0x2019, 0x201c, 0x201d, 0x2022, 0x2013, 0x2014,
    0x02dc, 0x2122, 0x0161, 0x203a, 0x0153, 0x9d, 0x017e, 0x0178,
];

fn windows_1252(data: &[u8]) -> String {
    data.iter()
        .map(|&b| match b {
            0x80..=0x9f => CP1252
                .get(usize::from(b - 0x80))
                .and_then(|&c| char::from_u32(u32::from(c)))
                .unwrap_or(char::REPLACEMENT_CHARACTER),
            _ => char::from(b),
        })
        .collect()
}

/// Decodes subtitle bytes: by their byte order mark, else strict UTF-8, else Windows-1252.
pub fn decode_subtitle(data: &[u8]) -> String {
    if let Some(rest) = data.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    if let Some(rest) = data.strip_prefix(&[0xff, 0xfe]) {
        return utf16(rest, true);
    }
    if let Some(rest) = data.strip_prefix(&[0xfe, 0xff]) {
        return utf16(rest, false);
    }
    match std::str::from_utf8(data) {
        Ok(text) => text.to_owned(),
        Err(_) => windows_1252(data),
    }
}

/// One subtitle.
#[derive(Debug, Clone, PartialEq)]
pub struct Cue {
    /// Start in seconds.
    pub start: f64,
    /// End in seconds.
    pub end: f64,
    /// Cue settings after the timing, like `line:0` (WebVTT only).
    pub settings: Option<String>,
    /// The text, lines joined with newlines.
    pub text: String,
}

/// Hours, minutes, seconds and the digits after the comma of a time stamp.
type Stamp<'a> = (Option<&'a str>, &'a str, &'a str, Option<&'a str>);

/// `n` to `m` ASCII digits at the start of `s`, as many as there are.
fn digits(s: &str, max: usize) -> usize {
    s.bytes().take(max).take_while(u8::is_ascii_digit).count()
}

/// A time stamp at the start of `s`, `[h:]m:s[.,fff]`, tried like the greedy regular
/// expression of the TypeScript. Returns it and the rest of `s`.
fn stamp_prefix(s: &str) -> Option<(Stamp<'_>, &str)> {
    let hours: [Option<usize>; 4] = [Some(3), Some(2), Some(1), None];
    for hour in hours {
        let (h, after_h) = match hour {
            Some(n) => {
                if digits(s, 3) < n || s.as_bytes().get(n) != Some(&b':') {
                    continue;
                }
                (Some(s.get(..n)?), s.get(n + 1..)?)
            }
            None => (None, s),
        };
        for m_len in [2, 1] {
            if digits(after_h, 2) < m_len || after_h.as_bytes().get(m_len) != Some(&b':') {
                continue;
            }
            let m = after_h.get(..m_len)?;
            let after_m = after_h.get(m_len + 1..)?;
            let s_len = digits(after_m, 2);
            if s_len == 0 {
                continue;
            }
            let sec = after_m.get(..s_len)?;
            let mut rest = after_m.get(s_len..)?;
            let mut frac = None;
            if rest.starts_with(['.', ',']) {
                let f = digits(rest.get(1..)?, 3);
                if f > 0 {
                    frac = Some(rest.get(1..=f)?);
                    rest = rest.get(f + 1..)?;
                }
            }
            return Some(((h, m, sec, frac), rest));
        }
    }
    None
}

/// The time stamp that makes up the end of `s`, starting as early as possible, as an
/// unanchored regular expression would find it.
fn stamp_at_end(s: &str) -> Option<Stamp<'_>> {
    s.char_indices().find_map(|(i, _)| whole_stamp(s.get(i..)?))
}

/// All of `s` as one time stamp, `[h:]m:s[.,fff]`.
fn whole_stamp(s: &str) -> Option<Stamp<'_>> {
    let parts: Vec<&str> = s.split(':').collect();
    let (h, m, last) = match parts.as_slice() {
        [h, m, last] => (Some(*h), *m, *last),
        [m, last] => (None, *m, *last),
        _ => return None,
    };
    let all_digits =
        |t: &str, max: usize| !t.is_empty() && t.len() <= max && digits(t, max) == t.len();
    if h.is_some_and(|h| !all_digits(h, 3)) || !all_digits(m, 2) {
        return None;
    }
    let (sec, frac) = match last.find(['.', ',']) {
        Some(at) => (last.get(..at)?, Some(last.get(at + 1..)?)),
        None => (last, None),
    };
    if !all_digits(sec, 2) || frac.is_some_and(|f| !all_digits(f, 3)) {
        return None;
    }
    Some((h, m, sec, frac))
}

/// The timing line `start --> end settings`.
fn timing(line: &str) -> Option<(f64, f64, &str)> {
    let arrow = line.find("-->")?;
    let left = line.get(..arrow)?.trim_end();
    let right = line.get(arrow + 3..)?.trim_start();
    let start = stamp_at_end(left)?;
    let (end, settings) = stamp_prefix(right)?;
    Some((seconds(start, 3), seconds(end, 3), settings))
}

/// Seconds of a time stamp; `frac_digits` is the precision the fraction is padded to first.
fn seconds((h, m, s, frac): Stamp<'_>, frac_digits: usize) -> f64 {
    let number = |t: &str| t.parse::<f64>().unwrap_or(0.0);
    let ms = frac.map_or(0.0, |f| {
        let mut padded = format!("{f:0<frac_digits$}");
        while padded.len() < 3 {
            padded.push('0');
        }
        number(&padded)
    });
    h.map_or(0.0, number) * 3600.0 + number(m) * 60.0 + number(s) + ms / 1000.0
}

fn stamp(sec: f64) -> String {
    let total = (sec * 1000.0).round().max(0.0) as u64;
    let h = total / 3_600_000;
    let m = total % 3_600_000 / 60_000;
    let s = total % 60_000 / 1000;
    let ms = total % 1000;
    format!("{h:02}:{m:02}:{s:02}.{ms:03}")
}

/// Removes `open ... close` spans whose start matches `starts`.
fn remove_spans(text: &str, starts: impl Fn(&str) -> bool, close: char) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if starts(rest)
            && let Some(end) = rest.find(close)
        {
            rest = rest.get(end + close.len_utf8()..).unwrap_or_default();
            continue;
        }
        out.push(c);
        rest = rest.get(c.len_utf8()..).unwrap_or_default();
    }
    out
}

fn starts_with_ignore_case(s: &str, prefix: &str) -> bool {
    s.get(..prefix.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
}

/// Keeps b, i and u tags, drops everything else that looks like markup, and escapes the rest
/// for WebVTT.
fn clean_text(text: &str) -> String {
    let text = remove_spans(text, |s| s.starts_with("{\\"), '}');
    let text = remove_spans(
        &text,
        |s| starts_with_ignore_case(s, "<font") || starts_with_ignore_case(s, "</font"),
        '>',
    );
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(c) = rest.chars().next() {
        let after = rest.get(1..).unwrap_or_default();
        match c {
            '&' => {
                let entity = ["amp;", "lt;", "gt;", "nbsp;", "lrm;", "rlm;"];
                out.push_str(if entity.iter().any(|e| after.starts_with(e)) {
                    "&"
                } else {
                    "&amp;"
                });
            }
            '<' => {
                let tag = after.strip_prefix('/').unwrap_or(after);
                let simple = tag.len() >= 2
                    && matches!(
                        tag.as_bytes().first(),
                        Some(b'b' | b'i' | b'u' | b'B' | b'I' | b'U')
                    )
                    && tag.as_bytes().get(1) == Some(&b'>');
                out.push_str(if simple { "<" } else { "&lt;" });
            }
            _ => out.push(c),
        }
        rest = rest.get(c.len_utf8()..).unwrap_or_default();
    }
    out.replace("-->", "->")
        .split('\n')
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn unix_lines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Splits at a line of nothing but spaces and tabs, as `/\n[ \t]*\n/` does.
fn split_blocks(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let (mut start, mut i) = (0, 0);
    while i < bytes.len() {
        if bytes.get(i) == Some(&b'\n') {
            let mut j = i + 1;
            while matches!(bytes.get(j), Some(b' ' | b'\t')) {
                j += 1;
            }
            if bytes.get(j) == Some(&b'\n') {
                out.push(text.get(start..i).unwrap_or_default());
                start = j + 1;
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    out.push(text.get(start..).unwrap_or_default());
    out
}

fn parse_blocks(text: &str, keep_settings: bool) -> Vec<Cue> {
    let text = unix_lines(text);
    let mut cues = Vec::new();
    for block in split_blocks(&text) {
        if cues.len() >= MAX_CUES {
            break;
        }
        let lines: Vec<&str> = block.split('\n').collect();
        if let Some(cue) = parse_block(&lines, keep_settings) {
            cues.push(cue);
        }
    }
    cues
}

fn parse_block(lines: &[&str], keep_settings: bool) -> Option<Cue> {
    let at = lines.iter().position(|l| l.contains("-->"))?;
    let (start, end, settings) = timing(lines.get(at)?.trim())?;
    if end <= start || start > MAX_TIME {
        return None;
    }
    let body = clean_text(&lines.get(at + 1..)?.join("\n"));
    if body.is_empty() {
        return None;
    }
    let settings = settings.trim();
    Some(Cue {
        start,
        end,
        settings: (keep_settings && !settings.is_empty()).then(|| settings.to_owned()),
        text: body,
    })
}

fn ass_time(t: &str) -> Option<f64> {
    let t = t.trim();
    let mut parts = t.splitn(3, ':');
    let (h, m, last) = (parts.next()?, parts.next()?, parts.next()?);
    let ok = |s: &str, min: usize, max: usize| {
        (min..=max).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
    };
    let (sec, frac) = match last.find(['.', ',']) {
        Some(at) => (last.get(..at)?, Some(last.get(at + 1..)?)),
        None => (last, None),
    };
    if !ok(h, 1, usize::MAX) || !ok(m, 1, 2) || !ok(sec, 1, 2) || frac.is_some_and(|f| !ok(f, 1, 3))
    {
        return None;
    }
    // ASS counts hundredths: "5.1" is 5.10 s.
    Some(seconds((Some(h), m, sec, frac), 2))
}

fn after_colon(line: &str) -> &str {
    line.find(':')
        .and_then(|at| line.get(at + 1..))
        .unwrap_or_default()
}

fn parse_ass(text: &str) -> Vec<Cue> {
    let text = unix_lines(text);
    let mut in_events = false;
    let mut fields: Vec<String> = Vec::new();
    let mut cues = Vec::new();
    for raw in text.split('\n') {
        let line = raw.trim();
        if line.starts_with('[') {
            in_events = line.eq_ignore_ascii_case("[events]");
            continue;
        }
        if !in_events {
            continue;
        }
        let keyword = |word: &str| {
            starts_with_ignore_case(line, word)
                && line
                    .get(word.len()..)
                    .is_some_and(|r| r.trim_start().starts_with(':'))
        };
        if keyword("format") {
            fields = after_colon(line)
                .split(',')
                .map(|f| f.trim().to_lowercase())
                .collect();
            continue;
        }
        if !keyword("dialogue") || fields.is_empty() || cues.len() >= MAX_CUES {
            continue;
        }
        let values: Vec<&str> = after_colon(line).splitn(fields.len(), ',').collect();
        let get = |name: &str| {
            let at = fields.iter().position(|f| f == name)?;
            values.get(at).copied()
        };
        let (Some(start), Some(end)) = (
            ass_time(get("start").unwrap_or_default()),
            ass_time(get("end").unwrap_or_default()),
        ) else {
            continue;
        };
        if end <= start || start > MAX_TIME {
            continue;
        }
        let raw_text = remove_spans(get("text").unwrap_or_default(), |s| s.starts_with('{'), '}');
        let raw_text = raw_text
            .replace("\\N", "\n")
            .replace("\\n", "\n")
            .replace("\\h", " ");
        let body = clean_text(&raw_text);
        if !body.is_empty() {
            cues.push(Cue {
                start,
                end,
                settings: None,
                text: body,
            });
        }
    }
    cues.sort_by(|a, b| a.start.total_cmp(&b.start));
    cues
}

/// The cues of a subtitle document.
pub fn parse_cues(text: &str, format: SubtitleFormat) -> Vec<Cue> {
    let clean = text.strip_prefix('\u{feff}').unwrap_or(text);
    match format {
        SubtitleFormat::Ass => parse_ass(clean),
        SubtitleFormat::Vtt => {
            // Drop the header; STYLE and NOTE blocks have no timing line, so they go anyway.
            let body = match clean.strip_prefix("WEBVTT") {
                Some(rest) => rest
                    .find('\n')
                    .map_or(clean, |at| rest.get(at..).unwrap_or_default()),
                None => clean,
            };
            parse_blocks(body, true)
        }
        SubtitleFormat::Srt => parse_blocks(clean, false),
    }
}

/// Writes cues as WebVTT; `offset_sec` is taken off and cues that end before zero are dropped.
pub fn write_vtt(cues: &[Cue], offset_sec: f64) -> String {
    let mut out = vec!["WEBVTT".to_owned(), String::new()];
    for cue in cues {
        let end = cue.end - offset_sec;
        if end <= 0.0 {
            continue;
        }
        let start = (cue.start - offset_sec).max(0.0);
        let settings = cue
            .settings
            .as_ref()
            .map(|s| format!(" {s}"))
            .unwrap_or_default();
        out.push(format!("{} --> {}{settings}", stamp(start), stamp(end)));
        out.push(cue.text.clone());
        out.push(String::new());
    }
    out.join("\n")
}

/// Any supported subtitle document as WebVTT, shifted by `offset_sec`.
pub fn to_vtt(data: &[u8], format: SubtitleFormat, offset_sec: f64) -> String {
    write_vtt(&parse_cues(&decode_subtitle(data), format), offset_sec)
}

/// Shifts a WebVTT document (as ffmpeg writes it) by `offset_sec`.
pub fn shift_vtt(vtt: &str, offset_sec: f64) -> String {
    if offset_sec > 0.0 {
        write_vtt(&parse_cues(vtt, SubtitleFormat::Vtt), offset_sec)
    } else {
        vtt.to_owned()
    }
}

/// Makes labels unique ("English", "English (2)"), so that label and language name one track.
pub fn unique_labels(tracks: &mut [SubtitleTrack]) {
    let mut seen: HashMap<(String, Option<String>), usize> = HashMap::new();
    for track in tracks {
        let key = (track.label.clone(), track.language.clone());
        let n = seen.entry(key).or_insert(0);
        *n += 1;
        if *n > 1 {
            track.label = format!("{} ({n})", track.label);
        }
    }
}

#[cfg(test)]
mod tests;
