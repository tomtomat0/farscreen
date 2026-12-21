//! HTTP range and validator arithmetic (RFC 9110) and URL-safe file names, free of I/O.

use std::time::{Duration, UNIX_EPOCH};

/// What a Range header asks of a body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wanted {
    /// No, a malformed or a multi-part range: answer 200 with the whole body.
    Whole,
    /// Answer 206. `end` is inclusive.
    Part {
        /// First byte.
        start: u64,
        /// Last byte.
        end: u64,
    },
    /// Answer 416.
    Unsatisfiable,
}

/// Parses a Range header for a body of `size` bytes, as `range.ts` does.
pub fn parse_range(header: Option<&str>, size: u64) -> Wanted {
    let Some((first, last)) = header.and_then(split_range) else {
        return Wanted::Whole;
    };
    if first.is_empty() && last.is_empty() {
        return Wanted::Whole;
    }
    if first.is_empty() {
        let suffix = number(last);
        if suffix == 0 || size == 0 {
            return Wanted::Unsatisfiable;
        }
        let start = size.saturating_sub(suffix);
        return Wanted::Part {
            start,
            end: size - 1,
        };
    }
    let start = number(first);
    if !last.is_empty() && number(last) < start {
        return Wanted::Whole;
    }
    if start >= size {
        return Wanted::Unsatisfiable;
    }
    let end = if last.is_empty() {
        size - 1
    } else {
        number(last).min(size - 1)
    };
    Wanted::Part { start, end }
}

/// `^\s*bytes\s*=\s*(\d*)\s*-\s*(\d*)\s*$`, case-insensitive.
fn split_range(header: &str) -> Option<(&str, &str)> {
    let text = header.trim();
    let unit = text.get(..5)?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let text = text[5..].trim_start().strip_prefix('=')?;
    let (first, last) = text.split_once('-')?;
    let (first, last) = (first.trim(), last.trim());
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    (digits(first) && digits(last)).then_some((first, last))
}

/// Digits only; numbers beyond u64 count as the largest one, like a huge float in JavaScript.
fn number(digits: &str) -> u64 {
    digits.parse().unwrap_or(u64::MAX)
}

/// Whether a Range may be honoured given If-Range: the validator must match exactly.
pub fn if_range_matches(header: Option<&str>, etag: &str, modified_ms: u64) -> bool {
    let Some(header) = header else {
        return true;
    };
    let value = header.trim();
    if value.starts_with("W/") {
        return false;
    }
    if value.starts_with('"') {
        return value == etag;
    }
    let Ok(date) = httpdate::parse_http_date(value) else {
        return false;
    };
    let seconds = date.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
    seconds.as_secs() == modified_ms / 1000
}

/// If-None-Match: weak comparison over a list.
pub fn none_match_hits(header: Option<&str>, etag: &str) -> bool {
    let Some(header) = header else {
        return false;
    };
    header.split(',').any(|part| {
        let value = part.trim();
        value == "*" || value.strip_prefix("W/").unwrap_or(value) == etag
    })
}

/// Turns any file name into one ASCII URL segment that picky TV players accept: no separators, no
/// percent-escapes, extension kept.
///
/// JavaScript used NFKD and dropped the combining marks. Without a Unicode table, `fold` knows the
/// Latin letters of Latin-1 and Latin Extended-A, a few ligatures and the full-width forms; other
/// characters become `-` as before.
pub fn safe_url_name(name: &str, fallback: &str) -> String {
    let last = name.rsplit(['\\', '/']).next().unwrap_or("");
    let mut folded = String::new();
    for c in last.chars() {
        fold(c, &mut folded);
    }
    // [^A-Za-z0-9._-]+ becomes one dash.
    let mut ascii = String::new();
    let mut in_run = false;
    for c in folded.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
            ascii.push(c);
            in_run = false;
        } else if !in_run {
            ascii.push('-');
            in_run = true;
        }
    }
    // \.{2,} becomes one dot.
    let mut dots = String::new();
    for c in ascii.chars() {
        if !(c == '.' && dots.ends_with('.')) {
            dots.push(c);
        }
    }
    let (stem, ext) = match dots.rfind('.') {
        Some(dot) => {
            let ext = dots[dot + 1..].chars().filter(char::is_ascii_alphanumeric);
            let ext: String = ext.take(8).collect();
            (&dots[..dot], ext)
        }
        None => (dots.as_str(), String::new()),
    };
    let stem: String = stem.chars().take(80).collect();
    let stem = stem.trim_matches(['-', '.']);
    let stem = if stem.is_empty() { fallback } else { stem };
    if ext.is_empty() {
        stem.to_owned()
    } else {
        format!("{stem}.{ext}")
    }
}

/// Latin-1 letters from U+00C0, 64 of them; `?` has no decomposition.
const LATIN1: &[u8; 64] = b"AAAAAA?CEEEEIIII?NOOOOO??UUUUY??aaaaaa?ceeeeiiii?nooooo??uuuuy?y";
/// Latin Extended-A from U+0100; `?` has none, `*` is one of the special cases in [`fold`].
const EXTENDED_A: &[u8; 128] = b"AaAaAaCcCcCcCcDd??EeEeEeEeEeGgGgGgGgHh??IiIiIiIiI?**JjKk?LlLlLl*\
*??NnNnNn*??OoOoOo??RrRrRrSsSsSsSsTtTt??UuUuUuUuUuUuWwYyYZzZzZzs";

/// Appends the NFKD form of `c` without combining marks, or `c` itself when it has none here.
fn fold(c: char, out: &mut String) {
    let code = c as u32;
    let table = |table: &[u8], index: u32| Some(table[index as usize]).filter(|b| *b != b'?');
    let letter = match code {
        0x00c0..=0x00ff => table(LATIN1, code - 0xc0),
        0x0100..=0x017f => table(EXTENDED_A, code - 0x100).filter(|b| *b != b'*'),
        // Full-width forms of ASCII.
        0xff01..=0xff5e => u8::try_from(code - 0xfee0).ok(),
        _ => None,
    };
    if let Some(letter) = letter {
        out.push(char::from(letter));
        return;
    }
    let text = match code {
        0x0300..=0x036f => "",
        0x00a0 => " ",
        0x00aa => "a",
        0x00b2 => "2",
        0x00b3 => "3",
        0x00b9 => "1",
        0x00ba => "o",
        0x0132 => "IJ",
        0x0133 => "ij",
        // L or l with a middle dot, which stays and becomes a dash.
        0x013f => "L\u{b7}",
        0x0140 => "l\u{b7}",
        0x0149 => "\u{2bc}n",
        0xfb00 => "ff",
        0xfb01 => "fi",
        0xfb02 => "fl",
        0xfb03 => "ffi",
        0xfb04 => "ffl",
        0xfb05 | 0xfb06 => "st",
        _ => {
            out.push(c);
            return;
        }
    };
    out.push_str(text);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ported from test/server/http.test.ts, "parseRange".
    #[test]
    fn parse_range_cases() {
        let part = |start, end| Wanted::Part { start, end };
        assert_eq!(parse_range(Some("bytes=0-99"), 1000), part(0, 99));
        assert_eq!(parse_range(Some("bytes=900-"), 1000), part(900, 999));
        assert_eq!(parse_range(Some("bytes=990-5000"), 1000), part(990, 999));
        assert_eq!(parse_range(Some("bytes=-10"), 1000), part(990, 999));
        assert_eq!(parse_range(Some("bytes=-5000"), 1000), part(0, 999));
        assert_eq!(parse_range(Some(" BYTES = 1 - 2 "), 1000), part(1, 2));
        assert_eq!(
            parse_range(Some("bytes=1000-"), 1000),
            Wanted::Unsatisfiable
        );
        assert_eq!(parse_range(Some("bytes=-0"), 1000), Wanted::Unsatisfiable);
        assert_eq!(parse_range(Some("bytes=0-"), 0), Wanted::Unsatisfiable);
        let huge = "bytes=99999999999999999999999-";
        assert_eq!(parse_range(Some(huge), 1000), Wanted::Unsatisfiable);
        assert_eq!(parse_range(None, 1000), Wanted::Whole);
        for ignored in [
            "",
            "bytes=-",
            "bytes=5-2",
            "bytes=0-1,5-6",
            "items=0-1",
            "bytes=a-b",
        ] {
            assert_eq!(parse_range(Some(ignored), 1000), Wanted::Whole, "{ignored}");
        }
    }

    /// Ported from test/server/http.test.ts, "If-Range and safe names".
    #[test]
    fn if_range_and_safe_names() {
        assert!(if_range_matches(Some("\"a\""), "\"a\"", 0));
        assert!(!if_range_matches(Some("W/\"a\""), "\"a\"", 0));
        assert!(!if_range_matches(Some("\"b\""), "\"a\"", 0));
        assert!(if_range_matches(None, "\"a\"", 0));
        let t = httpdate::parse_http_date("Mon, 02 Feb 2026 03:04:05 GMT").unwrap();
        let t = t.duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
        let date = |ms: u64| httpdate::fmt_http_date(UNIX_EPOCH + Duration::from_millis(ms));
        assert!(if_range_matches(Some(&date(t)), "\"a\"", t + 400));
        assert!(!if_range_matches(Some(&date(t - 5000)), "\"a\"", t));
        let name = |n| safe_url_name(n, "file");
        assert_eq!(name("..\\..\\Héllo wörld (1).mp4"), "Hello-world-1.mp4");
        assert_eq!(name("日本語.mkv"), "file.mkv");
        assert_eq!(name("../../etc/passwd"), "passwd");
        assert_eq!(name(".."), "file");
        assert_eq!(name("Ĳssel Ŀ ﬁlm Ａ.mp3"), "IJssel-L-film-A.mp3");
        assert_eq!(name("a.b.c.verylongextension"), "a.b.c.verylong");
        assert_eq!(name("noext"), "noext");
    }

    #[test]
    fn none_match_compares_weakly() {
        assert!(none_match_hits(Some("W/\"a\", \"b\""), "\"a\""));
        assert!(none_match_hits(Some("*"), "\"a\""));
        assert!(!none_match_hits(Some("\"b\""), "\"a\""));
        assert!(!none_match_hits(None, "\"a\""));
    }
}
