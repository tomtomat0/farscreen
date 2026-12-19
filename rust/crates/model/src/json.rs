//! JSON and text the way JavaScript treats them, where Rust would differ.

use serde::Serializer;
use serde_json::Value;

/// Largest whole number a JavaScript number holds exactly.
pub const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

/// Reads JSON like `JSON.parse`.
///
/// JavaScript strings may hold half a surrogate pair, for example a name cut off in the middle of
/// an emoji. Rust strings cannot, so such halves become U+FFFD instead of spoiling the message.
/// Numbers beyond the range of a double and more than 127 levels of nesting stay errors.
pub fn parse(text: &str) -> serde_json::Result<Value> {
    serde_json::from_str(text).or_else(|error| match replace_lone_surrogates(text) {
        Some(mended) => serde_json::from_str(&mended),
        None => Err(error),
    })
}

/// `None` when there is nothing to replace.
fn replace_lone_surrogates(text: &str) -> Option<String> {
    let unit = |at: usize| {
        let digits = text.get(at..at + 6)?.strip_prefix("\\u")?;
        u16::from_str_radix(digits, 16).ok()
    };
    let mut mended = String::new();
    let mut copied = 0;
    let mut at = 0;
    while let Some(next) = text.get(at..).and_then(|rest| rest.find('\\')) {
        at += next;
        match unit(at) {
            Some(0xd800..0xdc00) if matches!(unit(at + 6), Some(0xdc00..0xe000)) => at += 12,
            Some(0xd800..0xe000) => {
                mended.push_str(&text[copied..at]);
                mended.push_str("\\ufffd");
                at += 6;
                copied = at;
            }
            // Any other escape: the backslash and the character after it.
            _ => at += 1 + text[at + 1..].chars().next().map_or(0, char::len_utf8),
        }
    }
    (copied > 0).then(|| mended + &text[copied..])
}

/// For `serialize_with`: whole numbers are written without `.0`, as `JSON.stringify` does.
pub fn number<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    if value.fract() == 0.0 && value.abs() <= MAX_SAFE_INTEGER as f64 {
        serializer.serialize_i64(*value as i64)
    } else {
        serializer.serialize_f64(*value)
    }
}

/// [`number`] for optional and nullable fields.
pub fn optional_number<S: Serializer>(
    value: &Option<f64>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        Some(value) => number(value, serializer),
        None => serializer.serialize_none(),
    }
}

/// `Math.round`: halves go up, also below zero.
pub(crate) fn round(value: f64) -> f64 {
    let floor = value.floor();
    if value - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    }
}

/// `\s` and `trim()` of JavaScript: unlike `char::is_whitespace` with U+FEFF and without U+0085.
pub(crate) fn is_space(c: char) -> bool {
    c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}')
}

pub(crate) fn trim(text: &str) -> &str {
    text.trim_matches(is_space)
}

/// Replaces every run of characters that match by one space.
pub(crate) fn runs_to_space(text: &str, matches: impl Fn(char) -> bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_run = false;
    for c in text.chars() {
        let matched = matches(c);
        if !matched {
            out.push(c);
        } else if !in_run {
            out.push(' ');
        }
        in_run = matched;
    }
    out
}

/// `text.length`: UTF-16 units, so most emoji count twice.
pub(crate) fn length(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `text.slice(0, max)`, except that a character which would be cut in half is left out.
pub(crate) fn cut(text: &str, max: usize) -> &str {
    let mut units = 0;
    for (at, c) in text.char_indices() {
        units += c.len_utf16();
        if units > max {
            return &text[..at];
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_surrogate_pairs_do_not_spoil_a_message() {
        let string = |text: &str| parse(text).map(|v| v.as_str().unwrap_or_default().to_owned());
        assert_eq!(string(r#""a\ud83cb""#).unwrap(), "a\u{fffd}b");
        assert_eq!(string(r#""\udfb5\ud83c""#).unwrap(), "\u{fffd}\u{fffd}");
        assert_eq!(
            string(r#""\ud83c\ud83c\udfb5""#).unwrap(),
            "\u{fffd}\u{1f3b5}"
        );
        // Here "ud83c" follows an escaped backslash and is plain text.
        assert_eq!(string(r#""\\ud83c\ud83c""#).unwrap(), "\\ud83c\u{fffd}");
        for broken in [
            r#""\ud83c"#,
            r#""\ud8"#,
            r#""\"#,
            r#""\ü""#,
            r#""\uüüü""#,
            "{",
            "",
        ] {
            assert!(parse(broken).is_err(), "{broken}");
        }
    }

    #[test]
    fn whole_numbers_have_no_fraction() {
        let text = |v: f64| {
            let mut out = Vec::new();
            number(&v, &mut serde_json::Serializer::new(&mut out)).unwrap();
            String::from_utf8(out).unwrap()
        };
        assert_eq!(text(3.0), "3");
        assert_eq!(text(-0.0), "0");
        assert_eq!(text(-2.5), "-2.5");
        assert_eq!(text(9_007_199_254_740_991.0), "9007199254740991");
        assert_eq!(text(f64::NAN), "null");
        assert_eq!(text(f64::INFINITY), "null");
    }

    #[test]
    fn cutting_keeps_characters_whole() {
        assert_eq!(cut("abc", 2), "ab");
        assert_eq!(cut("a\u{1f3b5}b", 2), "a");
        assert_eq!(cut("a\u{1f3b5}b", 3), "a\u{1f3b5}");
        assert_eq!(cut("ab", 5), "ab");
    }
}
