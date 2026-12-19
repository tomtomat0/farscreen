use std::borrow::Cow;

/// Names whose value is a secret, in any case and also as the end of a longer name
/// (`pairing_key`, `localKey`, `x-auth-token`).
const SECRET: [&str; 7] = [
    "password",
    "passwd",
    "secret",
    "token",
    "pin",
    "key",
    "credential",
];
/// The same, but only as a whole name: the code a phone types.
const WHOLE: [&str; 2] = ["remote_code", "remotecode"];
/// The rest of the line is a secret.
const HEADERS: [&str; 3] = ["authorization", "cookie", "set-cookie"];
/// Parameters of our own URLs, which count only after `?`, `&` or `#`.
const PARAMETERS: [&str; 3] = ["k", "key", "code"];

const HIDDEN: &str = "***";

/// Hides what stands behind names like `password`, `pin`, `token` or `key`, as JSON, as a debug
/// print or in a URL, and the keys in links to our own pages.
///
/// A safety net for the log. Code that knows a secret must still not log it.
pub fn redact(text: &str) -> Cow<'_, str> {
    let mut clean = String::new();
    let mut copied = 0;
    let mut at = 0;
    while let Some(found) = text[at..].find([':', '=']) {
        let separator = at + found;
        at = separator + 1;
        let Some(value) = secret_value(text, separator) else {
            continue;
        };
        clean.push_str(&text[copied..value.0]);
        clean.push_str(HIDDEN);
        copied = value.1;
        at = value.1;
    }
    if copied == 0 {
        return Cow::Borrowed(text);
    }
    clean.push_str(&text[copied..]);
    Cow::Owned(clean)
}

/// Whether a value with this name is a secret.
pub(crate) fn is_secret(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    WHOLE.contains(&name.as_str())
        || HEADERS.contains(&name.as_str())
        || SECRET.iter().any(|secret| {
            name.strip_suffix(secret).is_some_and(|before| {
                // "pin" also ends "spin", and "key" "monkey". A longer name needs a border, or a
                // word that is clear enough by itself.
                before.is_empty() || before.ends_with(['_', '-']) || secret.len() > 3
            })
        })
        || ["localkey", "pairingkey", "privatekey", "sharedkey"].contains(&name.as_str())
}

/// Start and end of the value after the separator, when the name before it calls for it.
fn secret_value(text: &str, separator: usize) -> Option<(usize, usize)> {
    let before = text[..separator].trim_end();
    let before = before.strip_suffix(['"', '\'']).unwrap_or(before);
    let start = before
        .rfind(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-'))
        .map_or(0, |i| {
            i + before[i..].chars().next().map_or(1, char::len_utf8)
        });
    let name = &before[start..];
    if name.is_empty() {
        return None;
    }
    let in_url = before[..start].ends_with(['?', '&', '#']) && text[separator..].starts_with('=');
    if !is_secret(name) && !(in_url && PARAMETERS.contains(&name.to_ascii_lowercase().as_str())) {
        return None;
    }
    let mut from = separator + 1;
    from += text[from..].len() - text[from..].trim_start_matches(' ').len();
    for wrapper in ["Some(", "String("] {
        if text[from..].starts_with(wrapper) {
            from += wrapper.len();
        }
    }
    let rest = &text[from..];
    if HEADERS.contains(&name.to_ascii_lowercase().as_str()) {
        let end = rest.find(['\r', '\n']).unwrap_or(rest.len());
        return (end > 0).then_some((from, from + end));
    }
    let length = match rest.chars().next()? {
        quote @ ('"' | '\'') => 1 + quoted(&rest[1..], quote),
        '[' => rest.find(']').map_or(rest.len(), |i| i + 1),
        _ => rest
            .find(|c: char| c.is_whitespace() || "&,;)}]\"'<>#".contains(c))
            .unwrap_or(rest.len()),
    };
    let value = &rest[..length];
    // "pin: none" tells something and gives nothing away.
    let harmless = ["None", "null", "none", "true", "false"].contains(&value);
    (length > 0 && !harmless).then_some((from, from + length))
}

/// Length up to and including the closing quote.
fn quoted(text: &str, quote: char) -> usize {
    let mut escaped = false;
    for (i, c) in text.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            _ if c == quote => return i + 1,
            _ => {}
        }
    }
    text.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_hidden_in_every_form_they_are_written_in() {
        for (text, clean) in [
            (
                "http://10.0.0.2:4747/remote#k=AbC_-9",
                "http://10.0.0.2:4747/remote#k=***",
            ),
            (
                "GET /api/thumb/x?k=abc&v=3 failed",
                "GET /api/thumb/x?k=***&v=3 failed",
            ),
            (
                r#"{"t":"hello","key":"a\"b","name":"Phone"}"#,
                r#"{"t":"hello","key":***,"name":"Phone"}"#,
            ),
            (
                r#"ReceiverSubmitAuth { receiver_id: "a", secret: "12 34" }"#,
                r#"ReceiverSubmitAuth { receiver_id: "a", secret: *** }"#,
            ),
            (
                r#"password: Some("hunter2"), pairing: None"#,
                "password: Some(***), pairing: None",
            ),
            ("pairing_key = [1, 2, 3] end", "pairing_key = *** end"),
            (
                "localKey=xyz remoteCode: 123456",
                "localKey=*** remoteCode: ***",
            ),
            (
                "Authorization: Digest username=\"x\", response=\"y\"\r\nCSeq: 1",
                "Authorization: ***\r\nCSeq: 1",
            ),
            ("wrong PIN: 1234", "wrong PIN: ***"),
            ("Key=äöü, next", "Key=***, next"),
        ] {
            assert_eq!(redact(text), clean);
        }
    }

    #[test]
    fn ordinary_text_stays_as_it_is() {
        for text in [
            "connected to 10.0.0.2:7000",
            "monkey: banana, spin: 3",
            "pin: None, key: null, password=",
            "a key frame was asked for",
            r#"{"errorCode":"busy","code":"busy"}"#,
            "https://example.org/?v=1#top",
            "",
            "=",
            "ä: b",
        ] {
            assert!(matches!(redact(text), Cow::Borrowed(_)), "{text}");
        }
    }

    #[test]
    fn names_of_fields_are_judged_alone() {
        for name in [
            "password",
            "pin",
            "shared_secret",
            "accessToken",
            "x-api-key",
        ] {
            assert!(is_secret(name), "{name}");
        }
        for name in ["message", "keys", "hockey", "pinned", "code", ""] {
            assert!(!is_secret(name), "{name}");
        }
    }
}
