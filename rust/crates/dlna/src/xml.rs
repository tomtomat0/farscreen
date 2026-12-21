pub(crate) const MAX_BODY: usize = 1024 * 1024;
const MAX_DEPTH: usize = 64;
const MAX_NODES: usize = 16_384;

#[derive(Debug, thiserror::Error)]
pub(crate) enum XmlError {
    #[error("XML exceeds its size or structure limit")]
    Limit,
    #[error("XML declarations other than processing instructions are forbidden")]
    Declaration,
}

#[derive(Default)]
pub(crate) struct Document<'a> {
    nodes: Vec<Node<'a>>,
}

#[derive(Default)]
pub(crate) struct Node<'a> {
    pub(crate) name: &'a str,
    pub(crate) text: String,
    children: Vec<usize>,
}

impl<'a> Document<'a> {
    pub(crate) fn parse(mut input: &'a str) -> Result<Self, XmlError> {
        if input.len() > MAX_BODY {
            return Err(XmlError::Limit);
        }
        let mut doc = Self {
            nodes: vec![Node::default()],
        };
        let mut stack = vec![0];
        while !input.is_empty() {
            let (literal, rest) = input.split_once('<').unwrap_or((input, ""));
            let parent = stack.last().copied().unwrap_or(0);
            let text = &mut doc.nodes[parent].text;
            decode_into(literal, text);
            input = if let Some(comment) = rest.strip_prefix("!--") {
                after(comment, "-->")
            } else if let Some(cdata) = rest.strip_prefix("![CDATA[") {
                let Some((raw, tail)) = cdata.split_once("]]>") else {
                    break;
                };
                text.push_str(raw);
                tail
            } else if let Some(instruction) = rest.strip_prefix('?') {
                after(instruction, "?>")
            } else if rest.starts_with('!') {
                return Err(XmlError::Declaration);
            } else if rest.starts_with(|c: char| c.is_whitespace() || c == '<' || c == '>')
                || rest.strip_prefix('/').is_some_and(|tail| {
                    tail.is_empty() || tail.starts_with(|c: char| c.is_whitespace() || c == '>')
                })
            {
                // Some renderer names include an unescaped '<'.
                rest
            } else {
                let Some(end) = tag_end(rest) else { break };
                let tag = rest[..end].trim_end();
                if let Some(close) = tag.strip_prefix('/') {
                    let name = local_name(close);
                    if let Some(index) = stack
                        .iter()
                        .rposition(|&id| id != 0 && doc.nodes[id].name == name)
                    {
                        stack.truncate(index);
                    }
                } else {
                    if doc.nodes.len() >= MAX_NODES || stack.len() > MAX_DEPTH {
                        return Err(XmlError::Limit);
                    }
                    let id = doc.nodes.len();
                    doc.nodes[parent].children.push(id);
                    doc.nodes.push(Node {
                        name: local_name(tag),
                        ..Node::default()
                    });
                    if !tag.ends_with('/') {
                        stack.push(id);
                    }
                }
                &rest[end + 1..]
            };
        }
        Ok(doc)
    }

    pub(crate) fn named<'d>(&'d self, name: &'d str) -> impl Iterator<Item = &'d Node<'a>> {
        self.nodes.iter().filter(move |node| node.name == name)
    }

    pub(crate) fn children<'d>(&'d self, node: &'d Node<'a>) -> impl Iterator<Item = &'d Node<'a>> {
        node.children.iter().map(|&id| &self.nodes[id])
    }

    pub(crate) fn child<'d>(&'d self, node: &'d Node<'a>, name: &str) -> Option<&'d Node<'a>> {
        self.children(node).find(|child| child.name == name)
    }

    pub(crate) fn child_text<'d>(&'d self, node: &'d Node<'a>, name: &str) -> &'d str {
        self.child(node, name).map_or("", |n| n.text.trim())
    }
}

fn after<'a>(input: &'a str, end: &str) -> &'a str {
    input.split_once(end).map_or("", |(_, tail)| tail)
}

fn local_name(tag: &str) -> &str {
    let name = tag
        .split(|c: char| c.is_whitespace() || c == '/')
        .next()
        .unwrap_or("");
    name.split_once(':').map_or(name, |(_, local)| local)
}

fn tag_end(tag: &str) -> Option<usize> {
    let mut quote = None;
    for (index, byte) in tag.bytes().enumerate() {
        match quote {
            Some(open) if open == byte => quote = None,
            None if matches!(byte, b'\'' | b'"') => quote = Some(byte),
            None if byte == b'>' => return Some(index),
            _ => {}
        }
    }
    None
}

fn xml_char(c: char) -> bool {
    matches!(c, '\t' | '\r' | '\n' | ' '..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}')
}

fn decode_into(input: &str, out: &mut String) {
    let mut parts = input.split('&');
    out.push_str(parts.next().unwrap_or_default());
    for part in parts {
        if let Some((entity, tail)) = part.split_once(';') {
            let value = match entity {
                name if name.eq_ignore_ascii_case("amp") => Some('&'),
                name if name.eq_ignore_ascii_case("lt") => Some('<'),
                name if name.eq_ignore_ascii_case("gt") => Some('>'),
                name if name.eq_ignore_ascii_case("quot") => Some('"'),
                name if name.eq_ignore_ascii_case("apos") => Some('\''),
                _ => numeric_entity(entity),
            };
            if let Some(value) = value {
                out.push(value);
                out.push_str(tail);
                continue;
            }
        }
        out.push('&');
        out.push_str(part);
    }
}

fn numeric_entity(entity: &str) -> Option<char> {
    let number = entity.strip_prefix('#')?;
    let value = match number.strip_prefix(['x', 'X']) {
        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
        None => number.parse().ok()?,
    };
    char::from_u32(value).filter(|&value| xml_char(value))
}

pub(crate) fn escape_into(out: &mut String, input: &str) {
    for c in input.chars().filter(|&c| xml_char(c)) {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
}

pub(crate) fn escape(input: &str) -> String {
    let mut out = String::new();
    escape_into(&mut out, input);
    out
}
