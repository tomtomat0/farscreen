//! Property lists as AirPlay uses them: binary (`bplist00`) both ways, XML and `text/parameters`
//! for reading. Decoding is bounded: receivers are untrusted, and probes reach any address that
//! was heard over Bluetooth.

use base64::Engine;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use base64::engine::{DecodePaddingMode, general_purpose};
use std::collections::{BTreeMap, HashMap, HashSet};

/// One value of a property list.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    String(String),
    /// Exact for every 64-bit value, signed or not.
    Integer(i128),
    /// Written as a real even when it is whole (`1.0`), which some receivers insist on.
    Real(f64),
    Bool(bool),
    /// Seconds since 1970.
    Date(f64),
    Data(Vec<u8>),
    Array(Vec<Value>),
    Dict(Dict),
}

/// A dictionary that keeps the order in which keys were added. A key set twice keeps its place.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Dict(Vec<(String, Value)>);

impl Dict {
    /// An empty dictionary.
    pub fn new() -> Self {
        Self(Vec::new())
    }

    /// Adds or replaces.
    pub fn insert(&mut self, key: impl Into<String>, value: impl Into<Value>) {
        let (key, value) = (key.into(), value.into());
        match self.0.iter_mut().find(|(k, _)| *k == key) {
            Some(entry) => entry.1 = value,
            None => self.0.push((key, value)),
        }
    }

    /// Adds or replaces, for building in one expression.
    pub fn with(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.insert(key, value);
        self
    }

    /// The value under `key`.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    /// A text value.
    pub fn str(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(Value::as_str)
    }

    /// A finite number, integer or real.
    pub fn num(&self, key: &str) -> Option<f64> {
        self.get(key).and_then(Value::as_f64)
    }

    /// A nested dictionary.
    pub fn dict(&self, key: &str) -> Option<&Dict> {
        self.get(key).and_then(Value::as_dict)
    }

    /// Bytes.
    pub fn data(&self, key: &str) -> Option<&[u8]> {
        self.get(key).and_then(Value::as_data)
    }

    /// A boolean.
    pub fn bool(&self, key: &str) -> Option<bool> {
        match self.get(key) {
            Some(Value::Bool(b)) => Some(*b),
            _ => None,
        }
    }

    /// The keys and values in order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// How many keys.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// No keys at all.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Value {
    /// The text of a string value.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s),
            _ => None,
        }
    }

    /// Integers and reals that are finite. Large integers lose precision, as in JavaScript.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Integer(i) => Some(*i as f64),
            Self::Real(r) if r.is_finite() => Some(*r),
            _ => None,
        }
    }

    /// The dictionary of a dictionary value.
    pub fn as_dict(&self) -> Option<&Dict> {
        match self {
            Self::Dict(d) => Some(d),
            _ => None,
        }
    }

    /// The bytes of a data value.
    pub fn as_data(&self) -> Option<&[u8]> {
        match self {
            Self::Data(d) => Some(d),
            _ => None,
        }
    }
}

impl From<&str> for Value {
    fn from(v: &str) -> Self {
        Self::String(v.to_owned())
    }
}

impl From<String> for Value {
    fn from(v: String) -> Self {
        Self::String(v)
    }
}

impl From<bool> for Value {
    fn from(v: bool) -> Self {
        Self::Bool(v)
    }
}

impl From<i64> for Value {
    fn from(v: i64) -> Self {
        Self::Integer(v.into())
    }
}

impl From<u64> for Value {
    fn from(v: u64) -> Self {
        Self::Integer(v.into())
    }
}

impl From<i32> for Value {
    fn from(v: i32) -> Self {
        Self::Integer(v.into())
    }
}

impl From<u16> for Value {
    fn from(v: u16) -> Self {
        Self::Integer(v.into())
    }
}

impl From<Vec<u8>> for Value {
    fn from(v: Vec<u8>) -> Self {
        Self::Data(v)
    }
}

impl From<&[u8]> for Value {
    fn from(v: &[u8]) -> Self {
        Self::Data(v.to_vec())
    }
}

impl From<Dict> for Value {
    fn from(v: Dict) -> Self {
        Self::Dict(v)
    }
}

impl From<Vec<Value>> for Value {
    fn from(v: Vec<Value>) -> Self {
        Self::Array(v)
    }
}

/// What is wrong with a property list.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct PlistError(pub &'static str);

type Parsed<T> = Result<T, PlistError>;

const MAX_OBJECTS: u64 = 100_000;
/// Values produced while decoding one binary plist, counting each use of a shared object.
const MAX_EXPANDED: u64 = MAX_OBJECTS * 4;
const MAX_DEPTH: usize = 64;
const MAX_INPUT: usize = 8 * 1024 * 1024;
/// Apple's epoch (2001-01-01) in Unix seconds.
const APPLE_EPOCH: f64 = 978_307_200.0;

// ---- binary encoding ------------------------------------------------------------------------------

fn int_bytes(n: usize) -> usize {
    match n {
        0..0x100 => 1,
        0x100..0x1_0000 => 2,
        _ if (n as u64) < 0x1_0000_0000 => 4,
        _ => 8,
    }
}

fn write_uint(out: &mut Vec<u8>, value: usize, size: usize) {
    out.extend_from_slice(&(value as u64).to_be_bytes()[8 - size..]);
}

fn marker(out: &mut Vec<u8>, kind: u8, length: usize) {
    if length < 15 {
        out.push((kind << 4) | length as u8);
    } else {
        out.push((kind << 4) | 0xf);
        encode_int(out, length as i128);
    }
}

fn encode_int(out: &mut Vec<u8>, v: i128) {
    if (0..0x100).contains(&v) {
        out.extend_from_slice(&[0x10, v as u8]);
    } else if (0..0x1_0000).contains(&v) {
        out.push(0x11);
        out.extend_from_slice(&(v as u16).to_be_bytes());
    } else if (0..0x1_0000_0000).contains(&v) {
        out.push(0x12);
        out.extend_from_slice(&(v as u32).to_be_bytes());
    } else if i64::try_from(v).is_ok() {
        out.push(0x13);
        out.extend_from_slice(&(v as i64).to_be_bytes());
    } else {
        // Unsigned 64-bit values are written as 128-bit integers. Anything larger is cut to 64
        // bits; no AirPlay message has such numbers.
        out.push(0x14);
        out.extend_from_slice(&[0; 8]);
        out.extend_from_slice(&(v as u64).to_be_bytes());
    }
}

/// Encodes a value as a binary plist. Objects are not shared, as in the TypeScript version.
pub fn encode(root: &Value) -> Vec<u8> {
    let mut nodes = Vec::new();
    add_node(root, &mut nodes);
    let ref_size = int_bytes(nodes.len());
    let mut out = b"bplist00".to_vec();
    let mut offsets = Vec::with_capacity(nodes.len());
    for node in &nodes {
        offsets.push(out.len());
        let (value, refs, keys) = match node {
            Node::Key(key) => {
                encode_string(&mut out, key);
                continue;
            }
            Node::Value { value, refs, keys } => (value, refs, keys),
        };
        match value {
            Value::Bool(b) => out.push(if *b { 0x09 } else { 0x08 }),
            Value::Integer(i) => encode_int(&mut out, *i),
            Value::Real(r) => {
                out.push(0x23);
                out.extend_from_slice(&r.to_be_bytes());
            }
            Value::Date(seconds) => {
                out.push(0x33);
                out.extend_from_slice(&(seconds - APPLE_EPOCH).to_be_bytes());
            }
            Value::Data(d) => {
                marker(&mut out, 0x4, d.len());
                out.extend_from_slice(d);
            }
            Value::String(s) => encode_string(&mut out, s),
            Value::Array(_) => {
                marker(&mut out, 0xa, refs.len());
                for r in refs {
                    write_uint(&mut out, *r, ref_size);
                }
            }
            Value::Dict(_) => {
                marker(&mut out, 0xd, keys.len());
                for r in keys.iter().chain(refs) {
                    write_uint(&mut out, *r, ref_size);
                }
            }
        }
    }
    let table_at = out.len();
    let offset_size = int_bytes(table_at);
    for o in offsets {
        write_uint(&mut out, o, offset_size);
    }
    let mut trailer = [0u8; 32];
    trailer[6] = offset_size as u8;
    trailer[7] = ref_size as u8;
    trailer[8..16].copy_from_slice(&(nodes.len() as u64).to_be_bytes());
    trailer[24..32].copy_from_slice(&(table_at as u64).to_be_bytes());
    out.extend_from_slice(&trailer);
    out
}

/// One object of the file: a dictionary key, or a value with the indexes of its children.
enum Node<'a> {
    Key(&'a str),
    Value {
        value: &'a Value,
        refs: Vec<usize>,
        keys: Vec<usize>,
    },
}

/// Flattens depth first, keys of a dictionary before its values, as the TypeScript version does.
fn add_node<'a>(value: &'a Value, nodes: &mut Vec<Node<'a>>) -> usize {
    let index = nodes.len();
    nodes.push(Node::Value {
        value,
        refs: Vec::new(),
        keys: Vec::new(),
    });
    let (keys, refs) = match value {
        Value::Array(items) => (
            Vec::new(),
            items.iter().map(|v| add_node(v, nodes)).collect(),
        ),
        Value::Dict(dict) => {
            let mut keys = Vec::with_capacity(dict.0.len());
            for (key, _) in &dict.0 {
                keys.push(nodes.len());
                nodes.push(Node::Key(key));
            }
            (
                keys,
                dict.0.iter().map(|(_, v)| add_node(v, nodes)).collect(),
            )
        }
        _ => return index,
    };
    nodes[index] = Node::Value { value, refs, keys };
    index
}

fn encode_string(out: &mut Vec<u8>, s: &str) {
    if s.is_ascii() {
        marker(out, 0x5, s.len());
        out.extend_from_slice(s.as_bytes());
    } else {
        let units: Vec<u16> = s.encode_utf16().collect();
        marker(out, 0x6, units.len());
        for u in units {
            out.extend_from_slice(&u.to_be_bytes());
        }
    }
}

/// Builds a dictionary from untrusted input in linear time. `Dict::insert` scans every key, so a
/// list of 50 000 keys would cost a billion comparisons on the core thread. A key seen again
/// takes the new value in its old place, as with `Dict::insert` and JavaScript objects.
#[derive(Default)]
struct DictFill {
    entries: Vec<(String, Value)>,
    index: HashMap<String, usize>,
}

impl DictFill {
    fn insert(&mut self, key: String, value: Value) {
        if let Some(entry) = self
            .index
            .get(&key)
            .and_then(|at| self.entries.get_mut(*at))
        {
            entry.1 = value;
            return;
        }
        self.index.insert(key.clone(), self.entries.len());
        self.entries.push((key, value));
    }

    fn done(self) -> Dict {
        Dict(self.entries)
    }
}

// ---- binary decoding -------------------------------------------------------------------------------

/// Starts with `bplist00`.
pub fn is_binary(buf: &[u8]) -> bool {
    buf.starts_with(b"bplist00")
}

struct Decoder<'a> {
    buf: &'a [u8],
    count: u64,
    table: usize,
    offset_size: usize,
    ref_size: usize,
    /// Objects end before the offset table.
    limit: usize,
    stack: HashSet<u64>,
    expanded: u64,
    payload: usize,
}

impl Decoder<'_> {
    fn read_uint(&self, at: usize, size: usize) -> Parsed<u64> {
        let bytes = self
            .buf
            .get(at..at.saturating_add(size))
            .ok_or(PlistError("Truncated"))?;
        let mut v: u64 = 0;
        // Only the last eight bytes count, as in the TypeScript version.
        for b in &bytes[bytes.len().saturating_sub(8)..] {
            v = (v << 8) | u64::from(*b);
        }
        Ok(v)
    }

    fn offset_of(&self, index: u64) -> Parsed<usize> {
        if index >= self.count {
            return Err(PlistError("Bad object reference"));
        }
        let o = self.read_uint(
            self.table + index as usize * self.offset_size,
            self.offset_size,
        )?;
        if o < 8 || o >= self.limit as u64 {
            return Err(PlistError("Bad object offset"));
        }
        Ok(o as usize)
    }

    fn need(&self, at: usize, len: usize) -> Parsed<()> {
        match at.checked_add(len) {
            Some(end) if end <= self.limit => Ok(()),
            _ => Err(PlistError("Truncated object")),
        }
    }

    /// The length nibble with its extended form, and where the payload starts.
    fn length_at(&self, at: usize) -> Parsed<(usize, usize)> {
        let low = self.buf[at] & 0xf;
        if low != 0xf {
            return Ok((low.into(), at + 1));
        }
        self.need(at + 1, 1)?;
        let m = self.buf[at + 1];
        if m >> 4 != 0x1 {
            return Err(PlistError("Bad length marker"));
        }
        let size = 1usize << (m & 0xf);
        if size > 8 {
            return Err(PlistError("Bad length size"));
        }
        self.need(at + 2, size)?;
        let len = self.read_uint(at + 2, size)?;
        if len > self.limit as u64 {
            return Err(PlistError("Length out of range"));
        }
        Ok((len as usize, at + 2 + size))
    }

    fn charge(&mut self, bytes: usize) -> Parsed<()> {
        self.payload += bytes;
        if self.payload > MAX_INPUT {
            return Err(PlistError("Property list too large"));
        }
        Ok(())
    }

    fn read(&mut self, index: u64, depth: usize) -> Parsed<Value> {
        if depth > MAX_DEPTH {
            return Err(PlistError("Too deeply nested"));
        }
        if self.stack.contains(&index) {
            return Err(PlistError("Reference cycle"));
        }
        // Shared references expand into copies: bound the decoded tree, not only the object
        // table, or a tiny file whose arrays all point at one child doubles the work per level.
        self.expanded += 1;
        if self.expanded > MAX_EXPANDED {
            return Err(PlistError("Property list too large"));
        }
        let at = self.offset_of(index)?;
        self.need(at, 1)?;
        let m = self.buf[at];
        let fixed = |d: &Self, size: usize| -> Parsed<&[u8]> {
            d.need(at + 1, size)?;
            Ok(&d.buf[at + 1..at + 1 + size])
        };
        match m >> 4 {
            0x0 => match m {
                0x08 => Ok(Value::Bool(false)),
                0x09 => Ok(Value::Bool(true)),
                _ => Err(PlistError("Unsupported null/fill object")),
            },
            0x1 => {
                let size = 1usize << (m & 0xf);
                let b = fixed(self, size.min(32))?;
                Ok(Value::Integer(match size {
                    1 => b[0].into(),
                    2 => u16::from_be_bytes([b[0], b[1]]).into(),
                    4 => u32::from_be_bytes([b[0], b[1], b[2], b[3]]).into(),
                    8 => i64::from_be_bytes(array8(b)).into(),
                    16 => u64::from_be_bytes(array8(&b[8..])).into(),
                    _ => return Err(PlistError("Bad integer size")),
                }))
            }
            0x2 => {
                let size = 1usize << (m & 0xf);
                let b = fixed(self, size.min(32))?;
                match size {
                    4 => Ok(Value::Real(
                        f32::from_be_bytes([b[0], b[1], b[2], b[3]]).into(),
                    )),
                    8 => Ok(Value::Real(f64::from_be_bytes(array8(b)))),
                    _ => Err(PlistError("Bad real size")),
                }
            }
            0x3 => {
                let b = fixed(self, 8)?;
                Ok(Value::Date(f64::from_be_bytes(array8(b)) + APPLE_EPOCH))
            }
            0x4 => {
                let (len, p) = self.length_at(at)?;
                self.need(p, len)?;
                self.charge(len)?;
                Ok(Value::Data(self.buf[p..p + len].to_vec()))
            }
            0x5 => {
                let (len, p) = self.length_at(at)?;
                self.need(p, len)?;
                self.charge(len)?;
                // Latin-1, as Node reads it.
                Ok(Value::String(
                    self.buf[p..p + len]
                        .iter()
                        .map(|b| char::from(*b))
                        .collect(),
                ))
            }
            0x6 => {
                let (len, p) = self.length_at(at)?;
                let bytes = len.checked_mul(2).ok_or(PlistError("Truncated object"))?;
                self.need(p, bytes)?;
                self.charge(bytes)?;
                let units = self.buf[p..p + bytes]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_be_bytes(*c));
                Ok(Value::String(
                    char::decode_utf16(units)
                        .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
                        .collect(),
                ))
            }
            0x8 => {
                let size = usize::from(m & 0xf) + 1;
                self.need(at + 1, size)?;
                Ok(Value::Integer(self.read_uint(at + 1, size.min(6))?.into()))
            }
            0xa | 0xc => {
                let (len, p) = self.length_at(at)?;
                let bytes = len
                    .checked_mul(self.ref_size)
                    .ok_or(PlistError("Truncated object"))?;
                self.need(p, bytes)?;
                self.stack.insert(index);
                let mut out = Vec::with_capacity(len.min(1024));
                for i in 0..len {
                    let r = self.read_uint(p + i * self.ref_size, self.ref_size)?;
                    out.push(self.read(r, depth + 1)?);
                }
                self.stack.remove(&index);
                Ok(Value::Array(out))
            }
            0xd => {
                let (len, p) = self.length_at(at)?;
                let bytes = len
                    .checked_mul(2 * self.ref_size)
                    .ok_or(PlistError("Truncated object"))?;
                self.need(p, bytes)?;
                self.stack.insert(index);
                let mut out = DictFill::default();
                for i in 0..len {
                    let k = self.read_uint(p + i * self.ref_size, self.ref_size)?;
                    let Value::String(key) = self.read(k, depth + 1)? else {
                        return Err(PlistError("Dictionary key is not a string"));
                    };
                    let v = self.read_uint(p + (len + i) * self.ref_size, self.ref_size)?;
                    let value = self.read(v, depth + 1)?;
                    out.insert(key, value);
                }
                self.stack.remove(&index);
                Ok(Value::Dict(out.done()))
            }
            _ => Err(PlistError("Unsupported object type")),
        }
    }
}

fn array8(b: &[u8]) -> [u8; 8] {
    std::array::from_fn(|i| b[i])
}

/// Decodes a binary plist.
pub fn decode(buf: &[u8]) -> Parsed<Value> {
    if buf.len() > MAX_INPUT {
        return Err(PlistError("Property list too large"));
    }
    if !is_binary(buf) || buf.len() < 8 + 32 + 1 {
        return Err(PlistError("Not a binary property list"));
    }
    let t = &buf[buf.len() - 32..];
    let offset_size = usize::from(t[6]);
    let ref_size = usize::from(t[7]);
    let count = u64::from_be_bytes(array8(&t[8..]));
    let top = u64::from_be_bytes(array8(&t[16..]));
    let table = u64::from_be_bytes(array8(&t[24..]));
    let end = (buf.len() - 32) as u64;
    if !(1..=8).contains(&offset_size) || !(1..=8).contains(&ref_size) {
        return Err(PlistError("Bad trailer"));
    }
    if !(1..=MAX_OBJECTS).contains(&count) || top >= count {
        return Err(PlistError("Bad object count"));
    }
    let table_end = count
        .checked_mul(offset_size as u64)
        .and_then(|t| t.checked_add(table));
    if table < 8 || table_end.is_none_or(|e| e > end) {
        return Err(PlistError("Bad offset table"));
    }
    let mut decoder = Decoder {
        buf,
        count,
        table: table as usize,
        offset_size,
        ref_size,
        limit: table as usize,
        stack: HashSet::new(),
        expanded: 0,
        payload: 0,
    };
    decoder.read(top, 0)
}

// ---- XML ---------------------------------------------------------------------------------------------

fn unescape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let Some((len, value)) = entity(after) else {
            out.push('&');
            rest = after;
            continue;
        };
        // A number out of range stands for nothing, as in the TypeScript version.
        out.extend(value);
        rest = &after[len + 1..];
    }
    out.push_str(rest);
    out
}

/// The entity at the start of `text`, the part after its '&': its length up to the ';' and the
/// character it stands for. Reads only as far as the entity's own characters go, never to a far
/// ';', so text full of '&' stays linear.
fn entity(text: &str) -> Option<(usize, Option<char>)> {
    let b = text.as_bytes();
    let run = |from: usize, ok: fn(&u8) -> bool| {
        from + b
            .get(from..)
            .unwrap_or_default()
            .iter()
            .take_while(|c| ok(c))
            .count()
    };
    let (len, value) = if b.first() == Some(&b'#') {
        let hex = matches!(b.get(1), Some(b'x' | b'X'));
        let from = if hex { 2 } else { 1 };
        let end = run(
            from,
            if hex {
                u8::is_ascii_hexdigit
            } else {
                u8::is_ascii_digit
            },
        );
        if end == from {
            return None;
        }
        let code = u32::from_str_radix(&text[from..end], if hex { 16 } else { 10 }).ok();
        (end, code.filter(|c| *c > 0).and_then(char::from_u32))
    } else {
        let end = run(0, u8::is_ascii_alphabetic);
        if end > 4 {
            return None;
        }
        let c = match text[..end].to_ascii_lowercase().as_str() {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ => return None,
        };
        (end, Some(c))
    };
    (b.get(len) == Some(&b';')).then_some((len, value))
}

enum Tok {
    Tag {
        close: bool,
        name: String,
        empty: bool,
    },
    Text(String),
}

/// Splits markup with one forward scan, linear even for hostile input. An unterminated construct
/// ends it.
fn tokens(text: &str) -> Parsed<Vec<Tok>> {
    fn push(list: &mut Vec<Tok>, t: Tok) -> Parsed<()> {
        list.push(t);
        if list.len() as u64 > MAX_OBJECTS * 4 {
            return Err(PlistError("Property list too large"));
        }
        Ok(())
    }
    fn add_text(list: &mut Vec<Tok>, s: &str) -> Parsed<()> {
        if s.trim().is_empty() {
            return Ok(());
        }
        push(list, Tok::Text(s.to_owned()))
    }
    let mut list = Vec::new();
    let bytes = text.as_bytes();
    let mut at = 0;
    while at < text.len() {
        let Some(lt) = text[at..].find('<').map(|i| i + at) else {
            add_text(&mut list, &text[at..])?;
            break;
        };
        if lt > at {
            add_text(&mut list, &text[at..lt])?;
        }
        let head = &bytes[lt..(lt + 9).min(bytes.len())];
        let doctype = head.len() >= 9 && head[..9].eq_ignore_ascii_case(b"<!doctype");
        let skip = head.starts_with(b"<?") || head.starts_with(b"<!--") || doctype;
        let tag_start = head.get(1).is_some_and(u8::is_ascii_alphabetic)
            || (head.get(1) == Some(&b'/') && head.get(2).is_some_and(u8::is_ascii_alphabetic));
        if !skip && !tag_start {
            // Not markup ('a < b'): the '<' is dropped and reading goes on right after it.
            at = lt + 1;
            continue;
        }
        let (close, from) = if head.starts_with(b"<?") {
            ("?>", lt + 2)
        } else if head.starts_with(b"<!--") {
            ("-->", lt + 4)
        } else {
            (">", lt + 1)
        };
        let Some(end) = text[from..].find(close).map(|i| i + from) else {
            break;
        };
        at = end + close.len();
        if skip {
            continue;
        }
        let body = &text[lt + 1..end];
        let (closing, name_from) = match body.strip_prefix('/') {
            Some(_) => (true, 1),
            None => (false, 0),
        };
        let name_len = body[name_from..]
            .bytes()
            .take_while(u8::is_ascii_alphabetic)
            .count();
        let rest = &body[name_from + name_len..];
        let well_formed = name_len > 0
            && (rest.is_empty() || rest.starts_with(|c: char| c.is_whitespace() || c == '/'));
        if well_formed {
            let empty = rest.trim_end().ends_with('/');
            push(
                &mut list,
                Tok::Tag {
                    close: closing,
                    name: body[name_from..name_from + name_len].to_owned(),
                    empty,
                },
            )?;
        } else {
            add_text(&mut list, &format!("{body}>"))?;
        }
    }
    Ok(list)
}

struct XmlReader {
    list: Vec<Tok>,
    at: usize,
}

impl XmlReader {
    fn next(&mut self) -> Parsed<&Tok> {
        let t = self
            .list
            .get(self.at)
            .ok_or(PlistError("Unexpected end of plist"))?;
        self.at += 1;
        Ok(t)
    }

    fn text_until(&mut self, name: &str) -> Parsed<String> {
        let mut out = String::new();
        loop {
            match self.next()? {
                Tok::Text(t) => out.push_str(t),
                Tok::Tag {
                    close: true,
                    name: n,
                    ..
                } if n == name => return Ok(unescape_xml(&out)),
                Tok::Tag { .. } => return Err(PlistError("Unexpected element")),
            }
        }
    }

    fn value(&mut self, depth: usize) -> Parsed<Value> {
        if depth > MAX_DEPTH {
            return Err(PlistError("Too deeply nested"));
        }
        let (name, empty) = match self.next()? {
            Tok::Tag {
                close: false,
                name,
                empty,
            } => (name.clone(), *empty),
            _ => return Err(PlistError("Expected a value")),
        };
        match name.as_str() {
            "dict" => {
                let mut out = DictFill::default();
                if empty {
                    return Ok(Value::Dict(out.done()));
                }
                loop {
                    let key = match self.next()? {
                        Tok::Text(_) => return Err(PlistError("Text in dict")),
                        Tok::Tag {
                            close: true, name, ..
                        } if name == "dict" => {
                            return Ok(Value::Dict(out.done()));
                        }
                        Tok::Tag {
                            close: false,
                            name,
                            empty,
                        } if name == "key" => *empty,
                        Tok::Tag { .. } => return Err(PlistError("Expected <key>")),
                    };
                    let key = if key {
                        String::new()
                    } else {
                        self.text_until("key")?
                    };
                    let value = self.value(depth + 1)?;
                    out.insert(key, value);
                }
            }
            "array" => {
                let mut out = Vec::new();
                if empty {
                    return Ok(Value::Array(out));
                }
                loop {
                    if let Some(Tok::Tag {
                        close: true, name, ..
                    }) = self.list.get(self.at)
                        && name == "array"
                    {
                        self.at += 1;
                        return Ok(Value::Array(out));
                    }
                    out.push(self.value(depth + 1)?);
                }
            }
            "true" | "false" => {
                if !empty {
                    self.text_until(&name)?;
                }
                Ok(Value::Bool(name == "true"))
            }
            "string" => Ok(Value::String(if empty {
                String::new()
            } else {
                self.text_until("string")?
            })),
            "integer" => {
                let s = if empty {
                    "0".to_owned()
                } else {
                    self.text_until("integer")?.trim().to_owned()
                };
                let digits = s.strip_prefix('-').unwrap_or(&s);
                if s.len() > 40 || digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit())
                {
                    return Err(PlistError("Bad integer"));
                }
                s.parse::<i128>()
                    .map(Value::Integer)
                    .map_err(|_| PlistError("Bad integer"))
            }
            "real" => {
                let s = if empty {
                    String::new()
                } else {
                    self.text_until("real")?
                };
                let s = s.trim();
                Ok(Value::Real(if s.is_empty() {
                    0.0
                } else {
                    s.parse().unwrap_or(f64::NAN)
                }))
            }
            "data" => {
                let s = if empty {
                    String::new()
                } else {
                    self.text_until("data")?
                };
                let clean: String = s.chars().filter(|c| !c.is_whitespace()).collect();
                Ok(Value::Data(LENIENT.decode(clean).unwrap_or_default()))
            }
            "date" => {
                let s = if empty {
                    String::new()
                } else {
                    self.text_until("date")?
                };
                Ok(Value::Date(iso_date(s.trim()).unwrap_or(f64::NAN)))
            }
            "plist" => self.value(depth + 1),
            _ => Err(PlistError("Unsupported element")),
        }
    }
}

const LENIENT: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// `2026-12-17T10:00:00Z` in seconds since 1970.
fn iso_date(s: &str) -> Option<f64> {
    let s = s.strip_suffix('Z').unwrap_or(s);
    let (date, time) = s.split_once('T').unwrap_or((s, "00:00:00"));
    let mut d = date.split('-').map(|p| p.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let mut t = time.split(':').map(|p| p.parse::<f64>().ok());
    let (h, min, sec) = (t.next()??, t.next()??, t.next().flatten().unwrap_or(0.0));
    // Out of range is an invalid date, as in JavaScript; it also keeps the sums below in range.
    if !(1..=12).contains(&m) || !(1..=31).contains(&day) || !(-300_000..=300_000).contains(&y) {
        return None;
    }
    // Days from civil, after Howard Hinnant.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days as f64 * 86_400.0 + h * 3600.0 + min * 60.0 + sec)
}

/// Parses an XML plist, the subset receivers send.
pub fn parse_xml(text: &str) -> Parsed<Value> {
    if text.len() > MAX_INPUT {
        return Err(PlistError("Property list too large"));
    }
    let mut reader = XmlReader {
        list: tokens(text)?,
        at: 0,
    };
    reader.value(0)
}

/// Binary or XML, sniffed from the content. Empty input gives an empty dictionary.
pub fn parse(body: &[u8]) -> Parsed<Value> {
    if body.is_empty() {
        return Ok(Value::Dict(Dict::new()));
    }
    if is_binary(body) {
        return decode(body);
    }
    let text = String::from_utf8_lossy(body);
    let text = text.trim();
    if text.starts_with('<') {
        return parse_xml(text);
    }
    Err(PlistError("Not a property list"))
}

/// A dictionary from a body, or `None` for anything else.
pub fn parse_dict(body: &[u8]) -> Option<Dict> {
    match parse(body) {
        Ok(Value::Dict(d)) => Some(d),
        _ => None,
    }
}

/// `key: value` lines (`text/parameters`). Keys in lower case.
pub fn parse_text_parameters(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in text.split('\n').take(200) {
        if let Some(at) = line.find(':').filter(|at| *at > 0) {
            out.insert(
                line[..at].trim().to_lowercase(),
                line[at + 1..].trim().to_owned(),
            );
        }
    }
    out
}

/// Base64 the standard way, for tests and data that has to travel as text.
pub fn base64(bytes: &[u8]) -> String {
    general_purpose::STANDARD.encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    // Keys and values together stay under MAX_OBJECTS.
    const KEYS: usize = 49_000;
    /// Linear work takes milliseconds here; the quadratic versions took a minute and more.
    const LIMIT: Duration = Duration::from_secs(2);

    fn timed<T>(what: &str, work: impl FnOnce() -> T) -> T {
        let started = Instant::now();
        let out = work();
        assert!(started.elapsed() < LIMIT, "{what}: {:?}", started.elapsed());
        out
    }

    #[test]
    fn a_dictionary_with_many_keys_is_read_in_linear_time() {
        let entries = (0..KEYS)
            .map(|i| (format!("k{i}"), Value::Bool(true)))
            .collect();
        let bytes = encode(&Value::Dict(Dict(entries)));
        let Ok(Value::Dict(d)) = timed("binary", || decode(&bytes)) else {
            panic!("a dictionary")
        };
        assert_eq!(d.len(), KEYS);
        let mut xml = String::from("<plist><dict>");
        for i in 0..KEYS {
            xml.push_str(&format!("<key>k{i}</key><true/>"));
        }
        xml.push_str("</dict></plist>");
        let Ok(Value::Dict(d)) = timed("xml", || parse_xml(&xml)) else {
            panic!("a dictionary")
        };
        assert_eq!((d.len(), d.bool("k48999")), (KEYS, Some(true)));
        // A key given twice keeps its first place and takes the last value, as in JavaScript.
        let twice = "<dict><key>a</key><integer>1</integer><key>b</key><true/><key>a</key><integer>2</integer></dict>";
        let Ok(Value::Dict(d)) = parse_xml(twice) else {
            panic!("a dictionary")
        };
        let keys: Vec<&str> = d.iter().map(|(k, _)| k).collect();
        assert_eq!((keys, d.num("a")), (vec!["a", "b"], Some(2.0)));
    }

    #[test]
    fn entities_are_unescaped_in_linear_time() {
        let amps = "&".repeat(1 << 20);
        let digits = format!("&#{};", "1".repeat(1 << 20));
        // A number out of range stands for nothing.
        for (text, want) in [
            (amps.clone(), amps.clone()),
            (format!("{amps};"), format!("{amps};")),
            (digits, String::new()),
        ] {
            let xml = format!("<plist><string>{text}</string></plist>");
            let Ok(Value::String(s)) = timed("entities", || parse_xml(&xml)) else {
                panic!("a string")
            };
            assert!(s == want, "{} bytes", s.len());
        }
        let Ok(Value::String(s)) = parse_xml("<string>a&amp;b&#x41;&#66;&LT;&bogus;&</string>")
        else {
            panic!("a string")
        };
        assert_eq!(s, "a&bAB<&bogus;&");
    }

    #[test]
    fn hostile_dates_do_not_overflow() {
        for date in [
            "9223372036854775807-01-01T00:00:00Z",
            "2026-9223372036854775807-01T00:00:00Z",
            "2026-01-9223372036854775807T00:00:00Z",
            "-9223372036854775808-01-01T00:00:00Z",
            "2026-13-01T00:00:00Z",
        ] {
            let xml = format!("<date>{date}</date>");
            assert!(
                matches!(parse_xml(&xml), Ok(Value::Date(d)) if d.is_nan()),
                "{date}"
            );
        }
        assert_eq!(
            parse_xml("<date>2001-01-01T00:00:00Z</date>"),
            Ok(Value::Date(APPLE_EPOCH))
        );
    }
}
