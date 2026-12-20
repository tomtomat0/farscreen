//! HTTP digest authentication as AirPlay receivers expect it: RFC 2069, without `qop`.

use md5::{Digest, Md5};

/// What a receiver sends in `WWW-Authenticate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Challenge {
    pub realm: Option<String>,
    pub nonce: String,
}

impl Challenge {
    /// `Digest realm="AirPlay", nonce="..."`. `None` for other schemes and without a nonce.
    pub fn parse(header: &str) -> Option<Self> {
        let header = header.trim_start();
        let (scheme, mut rest) = header.split_once(char::is_whitespace)?;
        if !scheme.eq_ignore_ascii_case("digest") {
            return None;
        }
        let (mut realm, mut nonce) = (None, None);
        while let Some((name, value, next)) = next_field(rest) {
            match name.to_ascii_lowercase().as_str() {
                "realm" => realm = Some(value.to_owned()),
                "nonce" => nonce = Some(value.to_owned()),
                _ => {}
            }
            rest = next;
        }
        let nonce = nonce.filter(|nonce| !nonce.is_empty())?;
        Some(Self { realm, nonce })
    }
}

/// The next `name=value` or `name="value"`, and what follows it. Skips what is neither.
fn next_field(mut text: &str) -> Option<(&str, &str, &str)> {
    let in_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    loop {
        text = &text[text.find(in_word)?..];
        let end = text.find(|c| !in_word(c))?;
        let (name, after) = text.split_at(end);
        text = after;
        let Some(value) = after.trim_start().strip_prefix('=') else {
            continue;
        };
        let value = value.trim_start();
        if let Some((value, next)) = value.strip_prefix('"').and_then(|v| v.split_once('"')) {
            return Some((name, value, next));
        }
        let end = value.find(|c: char| c.is_whitespace() || c == ',');
        let (value, next) = value.split_at(end.unwrap_or(value.len()));
        if !value.is_empty() {
            return Some((name, value, next));
        }
    }
}

/// A request that has to be answered for.
#[derive(Clone, Copy)]
pub struct Credentials<'a> {
    pub username: &'a str,
    pub password: &'a str,
    pub realm: &'a str,
    pub nonce: &'a str,
    pub method: &'a str,
    pub uri: &'a str,
}

impl Credentials<'_> {
    /// `upper`: hex digits in capitals, also inside. The first AirPort Express wants that.
    pub fn response(&self, upper: bool) -> String {
        let secret = md5([self.username, self.realm, self.password], upper);
        let request = md5([self.method, self.uri], upper);
        md5([secret.as_str(), self.nonce, &request], upper)
    }

    /// The value of the `Authorization` header.
    pub fn header(&self, upper: bool) -> String {
        let Self {
            username,
            realm,
            nonce,
            uri,
            ..
        } = self;
        let response = self.response(upper);
        format!(
            r#"Digest username="{username}", realm="{realm}", nonce="{nonce}", uri="{uri}", response="{response}""#
        )
    }
}

/// MD5 in hex over the parts with colons between them.
fn md5<const N: usize>(parts: [&str; N], upper: bool) -> String {
    let hash = Md5::digest(parts.join(":"));
    let digits = hash.iter();
    if upper {
        digits.map(|byte| format!("{byte:02X}")).collect()
    } else {
        digits.map(|byte| format!("{byte:02x}")).collect()
    }
}
