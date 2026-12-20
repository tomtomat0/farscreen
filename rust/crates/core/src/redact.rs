use std::borrow::Cow;

/// Names whose value is a secret, also at the end of a longer name in any form (`accesstoken`).
const SECRET: [&str; 6] = [
    "password",
    "passwd",
    "passphrase",
    "secret",
    "token",
    "credential",
];
/// The same, but a longer name needs a border before them (`pairing_key`, `x-api-key`,
/// `clientKey`): "pin" also ends "spin", and "key" ends "monkey".
const SECRET_WORD: [&str; 3] = ["pin", "key", "pwd"];
/// Whole names without a border. The last ones are from AirPlay: `a=rsaaeskey` and `a=aesiv` in
/// its SDP, `ekey`, `eiv` and `shk` in its setup, `ltsk` in a stored pairing.
const SECRET_NAME: [&str; 16] = [
    "localkey",
    "pairingkey",
    "privatekey",
    "sharedkey",
    "sessionkey",
    "clientkey",
    "accesskey",
    "apikey",
    "remotecode",
    "rsaaeskey",
    "fpaeskey",
    "aesiv",
    "ekey",
    "eiv",
    "shk",
    "ltsk",
];
/// Secret only when a list or a map follows: "keys: 3" tells nothing.
const SECRET_GROUP: [&str; 6] = [
    "keys",
    "tokens",
    "secrets",
    "passwords",
    "credentials",
    "pairing",
];
/// The rest of the line is a secret.
const HEADER: [&str; 2] = ["authorization", "cookie"];
/// Parameters of our own URLs, which count only after `?`, `&` or `#`.
const PARAMETER: [&str; 3] = ["k", "key", "code"];
/// The code that pairs a phone. Names like `errorCode` end the same way, so only a value of this
/// many digits counts.
const CODE_DIGITS: usize = 6;

const HIDDEN: &str = "***";

/// Hides what stands behind names like `password`, `pin`, `token` or `key`, as JSON (also escaped
/// inside another text), as a debug print, as a header or in a URL, and user names and passwords
/// in front of a host.
///
/// A safety net for the log. Code that knows a secret must still not log it: "PIN 1234 is wrong"
/// has no separator, and of `password: two words` only the first word goes, because nothing
/// shows where such a value ends.
pub fn redact(text: &str) -> Cow<'_, str> {
    let mut clean = String::new();
    let mut copied = 0;
    let mut at = 0;
    while let Some(found) = text[at..].find([':', '=', '%']) {
        let separator = at + found;
        at = separator + 1;
        let Some((start, end)) = secret_after(text, separator) else {
            continue;
        };
        clean.push_str(&text[copied..start]);
        clean.push_str(HIDDEN);
        copied = end;
        at = end;
    }
    if copied == 0 {
        return Cow::Borrowed(text);
    }
    clean.push_str(&text[copied..]);
    Cow::Owned(clean)
}

/// Whether every value with this name is a secret.
pub(crate) fn is_secret(name: &str) -> bool {
    (SECRET_NAME.iter()).any(|word| name.eq_ignore_ascii_case(word))
        || name.eq_ignore_ascii_case("remote_code")
        || SECRET.iter().any(|word| split_end(name, word).is_some())
        || SECRET_WORD.iter().any(|word| ends_with_word(name, word))
        || is_header(name)
}

fn is_header(name: &str) -> bool {
    HEADER.iter().any(|word| ends_with_word(name, word))
}

/// Cuts `name` in front of `end`, in any case.
fn split_end<'a>(name: &'a str, end: &str) -> Option<(&'a str, &'a str)> {
    let parts = name.split_at_checked(name.len().checked_sub(end.len())?)?;
    parts.1.eq_ignore_ascii_case(end).then_some(parts)
}

/// `pairing_key`, `x-key` and `clientKey` end with the word `key`, `monkey` does not.
fn ends_with_word(name: &str, word: &str) -> bool {
    split_end(name, word).is_some_and(|(before, end)| {
        let camel = end.starts_with(|c: char| c.is_ascii_uppercase())
            && before.ends_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit());
        before.is_empty() || before.ends_with(['_', '-']) || camel
    })
}

/// Start and end of the secret that belongs to the separator at `at`: `:`, `=`, or those two
/// escaped for a URL. Looks at what it returns and little more, so `redact` stays linear.
fn secret_after(text: &str, at: usize) -> Option<(usize, usize)> {
    let rest = &text[at..];
    if rest.starts_with("://") {
        return user_info(text, at + 3);
    }
    let (length, equals) = match rest.as_bytes() {
        [b'%', b'3', b'd' | b'D', ..] => (3, true),
        [b'%', b'3', b'a' | b'A', ..] => (3, false),
        [b'%', ..] => return None,
        [first, ..] => (1, *first == b'='),
        [] => return None,
    };
    let (name, border) = name_before(&text[..at])?;
    let from = at + length;
    if is_header(name) {
        return rest_of_header(text, from);
    }
    let parameter = equals
        && matches!(border, Some('?' | '&' | '#'))
        && PARAMETER.iter().any(|p| name.eq_ignore_ascii_case(p));
    let value = skip(text, from, char::is_whitespace);
    if parameter || is_secret(name) {
        return value_at(text, value);
    }
    if SECRET_GROUP.iter().any(|word| ends_with_word(name, word)) {
        let inside = skip_some(text, value);
        return text[inside..]
            .starts_with(['{', '['])
            .then(|| (inside, inside + balanced(&text[inside..])));
    }
    if split_end(name, "code").is_some() {
        return six_digits(text, value);
    }
    None
}

/// The name that ends here, and the character in front of it. Quotes around it do not count.
fn name_before(text: &str) -> Option<(&str, Option<char>)> {
    let text = text.trim_end_matches(|c: char| c.is_whitespace() || "\"'\\]".contains(c));
    let in_name = |c: char| c.is_alphanumeric() || c == '_' || c == '-';
    let name = &text[text.trim_end_matches(in_name).len()..];
    let border = text[..text.len() - name.len()].chars().next_back();
    // `%23key`: the digits belong to the escaped character in front of the name.
    if border == Some('%')
        && let Some((hex, name)) = name.split_at_checked(2)
        && let Ok(byte) = u8::from_str_radix(hex, 16)
    {
        return (!name.is_empty()).then_some((name, Some(char::from(byte))));
    }
    (!name.is_empty()).then_some((name, border))
}

fn skip(text: &str, from: usize, what: impl Fn(char) -> bool) -> usize {
    text.len() - text[from..].trim_start_matches(what).len()
}

/// Goes into `Some(...)` and serde_json's `String(...)`, which tell nothing.
fn skip_some(text: &str, mut from: usize) -> usize {
    while let Some(wrapper) =
        (["Some(", "String("].iter()).find(|wrapper| text[from..].starts_with(**wrapper))
    {
        from += wrapper.len();
    }
    from
}

fn value_at(text: &str, from: usize) -> Option<(usize, usize)> {
    let from = skip_some(text, from);
    let rest = &text[from..];
    let length = string(rest).or_else(|| structure(rest)).unwrap_or_else(|| {
        rest.find(|c: char| c.is_whitespace() || "&,;)}]\"'<>#".contains(c))
            .unwrap_or(rest.len())
    });
    // "pin: none" tells something and gives nothing away.
    let harmless = ["None", "null", "none", "true", "false"].contains(&&rest[..length]);
    (length > 0 && !harmless).then_some((from, from + length))
}

/// Length of a string with its quotes: `"..."`, `'...'`, `b"..."`, or `\"...\"` in a text that was
/// escaped itself. Without a closing quote all of `text`.
fn string(text: &str) -> Option<usize> {
    let body = text
        .strip_prefix("br")
        .or_else(|| text.strip_prefix(['b', 'r', 'c']))
        .filter(|body| body.starts_with(['"', '\\']))
        .unwrap_or(text);
    let quote_at = body.len() - body.trim_start_matches('\\').len();
    let quote = body[quote_at..].chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let start = text.len() - body.len() + quote_at + 1;
    // Every round of escaping doubles the backslashes and adds one. So the quote that ends this
    // string has as many as the one at its start, plus pairs that are characters of the string.
    let (own, round) = (quote_at, 2 * (quote_at + 1));
    let mut backslashes = 0;
    for (i, c) in text[start..].char_indices() {
        if c == '\\' {
            backslashes += 1;
            continue;
        }
        if c == quote && (backslashes < own || backslashes % round == own) {
            return Some(start + i + 1);
        }
        backslashes = 0;
    }
    Some(text.len())
}

/// Length of `[...]`, `{...}`, `Name(...)` or `Name { ... }`.
fn structure(text: &str) -> Option<usize> {
    if text.starts_with(['[', '{']) {
        return Some(balanced(text));
    }
    let name = skip(text, 0, |c| c.is_alphanumeric() || c == '_' || c == ':');
    let after = &text[name..];
    let is_type = text.starts_with(|c: char| c.is_ascii_uppercase());
    let opens = after.starts_with('(') || (is_type && after.starts_with(" {"));
    (name > 0 && opens).then(|| name + balanced(after))
}

/// Length up to the bracket that closes the first one. Without it all of `text`.
fn balanced(text: &str) -> usize {
    let mut depth = 0_usize;
    let mut at = 0;
    while let Some(found) = text[at..].find(['(', '[', '{', ')', ']', '}', '"']) {
        at += found;
        match text.as_bytes()[at] {
            b'"' => {
                let before = &text[..at];
                let backslashes = before.len() - before.trim_end_matches('\\').len();
                at += string(&text[at - backslashes..]).unwrap_or(backslashes + 1) - backslashes;
                continue;
            }
            b'(' | b'[' | b'{' => depth += 1,
            _ => depth = depth.saturating_sub(1),
        }
        at += 1;
        if depth == 0 {
            return at;
        }
    }
    text.len()
}

/// To the end of the line, and of those after it that begin with a space and so continue it.
fn rest_of_header(text: &str, from: usize) -> Option<(usize, usize)> {
    let from = skip(text, from, |c| c == ' ' || c == '\t');
    let mut end = from;
    loop {
        end += text[end..].find(['\r', '\n']).unwrap_or(text.len() - end);
        let next = skip(text, end, |c| c == '\r' || c == '\n');
        if next == end || !text[next..].starts_with([' ', '\t']) {
            break;
        }
        end = next;
    }
    (end > from).then_some((from, end))
}

fn six_digits(text: &str, from: usize) -> Option<(usize, usize)> {
    let from = skip(text, skip_some(text, from), |c| c == '\\' || c == '"');
    let digits = text[from..].bytes().take(CODE_DIGITS + 1);
    let count = digits.take_while(u8::is_ascii_digit).count();
    (count == CODE_DIGITS).then_some((from, from + count))
}

/// `name:password` of `http://name:password@host`.
fn user_info(text: &str, from: usize) -> Option<(usize, usize)> {
    let ends = |c: char| c.is_whitespace() || "/?#\"'<>\\".contains(c);
    let host = &text[from..];
    let host = &host[..host.find(ends).unwrap_or(host.len())];
    let length = host.rfind('@')?;
    (length > 0).then_some((from, from + length))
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
            (
                r#""{\"password\":\"a \\\" S\",\"v\":1}""#,
                r#""{\"password\":***,\"v\":1}""#,
            ),
            (r#"{\\\"pin\\\" : \\\"S\\\"}"#, r#"{\\\"pin\\\" : ***}"#),
            ("password:\tS\tend", "password:\t***\tend"),
            ("password:\n  S\nend", "password:\n  ***\nend"),
            (r#"{"clientKey":"S","n":1}"#, r#"{"clientKey":***,"n":1}"#),
            ("accessKey=S airplayPin: S", "accessKey=*** airplayPin: ***"),
            (
                "a=rsaaeskey:S+/S==\r\na=aesiv:S==\r\na=ice-pwd:S\r\na=min-latency:11025",
                "a=rsaaeskey:***\r\na=aesiv:***\r\na=ice-pwd:***\r\na=min-latency:11025",
            ),
            (
                r#"pairing: Some({"ltsk": "S}", "x": [1]}), end"#,
                "pairing: Some(***), end",
            ),
            (r#"keys: {"a": {"b": "S"}} end"#, "keys: *** end"),
            (
                r#"{"t":"hello","code":"123456","v":1}"#,
                r#"{"t":"hello","code":"***","v":1}"#,
            ),
            (r#"code: Some("123456")"#, r#"code: Some("***")"#),
            (r#"password: b"a \" S" end"#, "password: *** end"),
            (
                r#"token: Some(Token("a S")), key: Key { bytes: [1, 2] }, end"#,
                "token: Some(***), key: ***, end",
            ),
            (
                "http://user:S@10.0.0.2:8080/a@b failed",
                "http://***@10.0.0.2:8080/a@b failed",
            ),
            (
                "next=%2Fremote%23k%3DS&a=key%3DS",
                "next=%2Fremote%23k%3D***&a=key%3D***",
            ),
            (
                "Set-Cookie: a=b;\r\n c=S\r\nHost: x",
                "Set-Cookie: ***\r\nHost: x",
            ),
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
            "keys: 3, pairing: started, pairing: None",
            "status code: 200, exit code: 3221225786, code=12345",
            "a=rtpmap:96 AppleLossless%20%3A",
            "http://10.0.0.2:8080/a@b and https://example.org",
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
            "clientKey",
            "airplayPin",
            "Authorization",
        ] {
            assert!(is_secret(name), "{name}");
        }
        for name in [
            "message", "keys", "hockey", "SPIN", "keyFrame", "code", "ä", "",
        ] {
            assert!(!is_secret(name), "{name}");
        }
    }

    /// What nothing in the text gives away. Callers must not log these.
    #[test]
    fn known_gaps() {
        for text in ["PIN 1234 was wrong", "password is S"] {
            assert_eq!(redact(text), text);
        }
        assert_eq!(redact("password: two words"), "password: *** words");
    }

    #[test]
    fn secrets_of_our_own_types_stay_hidden() {
        let mut server = crate::empty_state("1").server;
        server.remote_url = "http://10.0.0.2:4747/remote#k=hunter2".into();
        server.remote_code = "hunter2".into();
        server.local_key = "hunter2".into();
        let json = serde_json::to_string(&server).unwrap();
        for text in [
            format!("{server:?}"),
            format!("{server:#?}"),
            format!("{json:?}"),
            json,
        ] {
            let clean = redact(&text);
            assert!(
                text.contains("hunter2") && !clean.contains("hunter2"),
                "{clean}"
            );
        }
    }

    #[test]
    fn odd_text_is_no_problem() {
        let parts = [
            "key",
            "code",
            "keys",
            "=",
            ":",
            " ",
            "\"",
            "'",
            "ä",
            "\u{1f3b5}",
            "[",
            "]",
            "{",
            "}",
            "(",
            ")",
            "Some(",
            "String(",
            "\\",
            "?",
            "&",
            "#",
            "k",
            "password",
            "\n",
            "None",
            "b",
            "authorization",
            "İ",
            "%",
            "%3D",
            "%23",
            "://",
            "@",
            "123456",
            "_",
        ];
        let mut random = 88_172_645_463_325_252_u64;
        let mut next = |below: usize| {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            (random % below as u64) as usize
        };
        for _ in 0..100_000 {
            let text: String = (0..next(14)).map(|_| parts[next(parts.len())]).collect();
            redact(&redact(&text));
        }
    }

    /// A line can be as long as a message from the network, so nothing may be read many times.
    #[test]
    fn long_text_takes_little_time() {
        for part in [
            "key:",
            "key=[",
            "key: {",
            "keys: {",
            "key: (",
            "code: \"",
            "code:{",
            "a:",
            "x",
            "=",
            "key: \"",
            "key:  ",
            "pin=none ",
            "key:\\",
            "\\\"",
            "://",
            "://@",
            "%3D",
            "]",
            "key:a(",
            "cookie:\n ",
            "key:true,",
            "Some(",
            "code:Some(",
        ] {
            for end in ["", ":", "=\"", "}"] {
                let text = part.repeat(50_000) + end;
                let started = std::time::Instant::now();
                redact(&text);
                let took = started.elapsed();
                assert!(took.as_millis() < 1500, "{part:?} {end:?}: {took:?}");
            }
        }
    }
}
