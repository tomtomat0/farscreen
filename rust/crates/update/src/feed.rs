//! A small reader for GitHub's `releases.atom`: the tag of every entry, newest first.
//!
//! It reads only what GitHub writes: `<entry>` elements with a `<link href=".../releases/tag/<tag>">`.
//! The text of release notes is escaped HTML inside `<content>`, so it holds no `<entry` or
//! `<link` of its own. No XML crate (section 12).

/// Tags of the entries, in the order of the feed. An entry counts only when its link starts with
/// `releases` (such as `https://github.com/tomtomat0/farscreen/releases`) followed by `/tag/`;
/// links to another host or repository are passed over, and so are tags with characters a
/// version cannot have. The prefix is compared without regard to ASCII case, as GitHub treats
/// owner, repository and host.
pub fn tags(xml: &str, releases: &str) -> Vec<String> {
    let prefix = format!("{}/tag/", releases.trim_end_matches('/'));
    entries(xml)
        .filter_map(|entry| {
            let href = links(entry).find_map(|link| attribute(link, "href"))?;
            let start = href.get(..prefix.len())?;
            let tag = href.get(prefix.len()..)?;
            (start.eq_ignore_ascii_case(&prefix) && usable_tag(tag)).then(|| tag.to_owned())
        })
        .collect()
}

/// Letters, digits, `.`, `-` and `+`: enough for any version, and safe in a path.
pub(crate) fn usable_tag(tag: &str) -> bool {
    !tag.is_empty()
        && tag.len() <= 100
        && tag != "."
        && tag != ".."
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
}

/// The inside of each `<entry ...>...</entry>`.
fn entries(xml: &str) -> impl Iterator<Item = &str> {
    let mut rest = xml;
    std::iter::from_fn(move || {
        loop {
            let start = rest.find("<entry")?;
            let after = &rest[start + "<entry".len()..];
            // `<entry>` or `<entry attr=...>`, not `<entryfoo>`.
            if !after.starts_with(['>', ' ', '\t', '\r', '\n']) {
                rest = after;
                continue;
            }
            let open_end = after.find('>')?;
            let body = &after[open_end + 1..];
            let end = body.find("</entry>").unwrap_or(body.len());
            rest = &body[end..];
            return Some(&body[..end]);
        }
    })
}

/// The attributes of each `<link .../>` in an entry, alternate links first.
fn links(entry: &str) -> impl Iterator<Item = &str> {
    let mut all = Vec::new();
    let mut rest = entry;
    while let Some(start) = rest.find("<link") {
        let after = &rest[start + "<link".len()..];
        let Some(end) = after.find('>') else { break };
        if after.starts_with([' ', '\t', '\r', '\n']) {
            all.push(&after[..end]);
        }
        rest = &after[end..];
    }
    // GitHub writes one link per entry, `rel="alternate"`. Prefer that one when there are more.
    all.sort_by_key(|attrs| attribute(attrs, "rel").is_some_and(|rel| rel != "alternate"));
    all.into_iter()
}

/// The value of `name="..."` or `name='...'` in the attributes of one element, with `&amp;`
/// undone.
fn attribute<'a>(attrs: &'a str, name: &str) -> Option<std::borrow::Cow<'a, str>> {
    let mut rest = attrs;
    loop {
        let at = rest.find(name)?;
        let before = rest[..at].chars().next_back();
        let after = rest[at + name.len()..].trim_start();
        rest = &rest[at + name.len()..];
        if before.is_some_and(|c| !c.is_whitespace()) {
            continue; // part of a longer name such as `xml:href`
        }
        let Some(value) = after.strip_prefix('=') else {
            continue;
        };
        let value = value.trim_start();
        let quote = value.chars().next()?;
        if quote != '"' && quote != '\'' {
            return None;
        }
        let value = &value[1..];
        let value = &value[..value.find(quote)?];
        return Some(if value.contains("&amp;") {
            value.replace("&amp;", "&").into()
        } else {
            value.into()
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "https://github.com/tomtomat0/farscreen/releases";

    #[test]
    fn reads_tags_in_feed_order() {
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <link type="text/html" rel="alternate" href="{BASE}"/>
  <entry>
    <id>tag:github.com,2008:Repository/1/v0.2.0</id>
    <link rel="alternate" type="text/html" href="{BASE}/tag/v0.2.0"/>
    <content type="html">&lt;entry&gt;&lt;link href="{BASE}/tag/v9.0.0"&gt;</content>
  </entry>
  <entry>
    <link href='{BASE}/tag/v0.1.0-alpha.2' rel='alternate' />
  </entry>
</feed>"#
        );
        assert_eq!(tags(&xml, BASE), ["v0.2.0", "v0.1.0-alpha.2"]);
    }

    #[test]
    fn passes_over_other_hosts_repositories_and_odd_tags() {
        let xml = format!(
            r#"<feed>
  <entry><link rel="alternate" href="https://evil.example/tomtomat0/farscreen/releases/tag/v9.0.0"/></entry>
  <entry><link rel="alternate" href="https://github.com/someone/farscreen/releases/tag/v9.0.1"/></entry>
  <entry><link rel="alternate" href="{BASE}/tag/v9.0.2/../../x"/></entry>
  <entry><link rel="alternate" href="{BASE}/tag/v9.0.3?x=1"/></entry>
  <entry><link rel="alternate" href="{BASE}/tag/"/></entry>
  <entry><id>no link at all</id></entry>
  <entry><link rel="alternate" href="{BASE}/tag/v0.3.0"/></entry>
</feed>"#
        );
        assert_eq!(tags(&xml, BASE), ["v0.3.0"]);
    }

    #[test]
    fn owner_repository_and_host_ignore_case() {
        let xml = r#"<feed>
  <entry><link rel="alternate" href="https://GitHub.com/TomTomat0/Farscreen/releases/tag/v0.4.0"/></entry>
</feed>"#;
        assert_eq!(tags(xml, BASE), ["v0.4.0"]);
    }

    #[test]
    fn an_empty_or_broken_feed_has_no_tags() {
        assert!(tags("", BASE).is_empty());
        assert!(tags("<feed><entry><link href=", BASE).is_empty());
        assert!(tags("not xml at all", BASE).is_empty());
    }
}
