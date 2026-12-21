use bytes::{Buf, BytesMut};
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt};

const MAX_BODY: usize = 65_536;

pub(crate) const CONNECTION: &str = "urn:x-cast:com.google.cast.tp.connection";
pub(crate) const HEARTBEAT: &str = "urn:x-cast:com.google.cast.tp.heartbeat";
pub(crate) const RECEIVER: &str = "urn:x-cast:com.google.cast.receiver";
pub(crate) const MEDIA: &str = "urn:x-cast:com.google.cast.media";

#[derive(Debug, thiserror::Error)]
pub(crate) enum WireError {
    #[error("bad Cast frame length {0}")]
    Length(usize),
    #[error("invalid Cast protobuf: {0}")]
    Protobuf(&'static str),
    #[error("Cast socket timed out")]
    Timeout,
    #[error("no Cast heartbeat")]
    Heartbeat,
    #[error("Cast socket closed")]
    Eof,
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[derive(Debug)]
pub(crate) struct Message {
    pub(crate) source: String,
    pub(crate) destination: String,
    pub(crate) namespace: String,
    pub(crate) text: Option<String>,
}

fn varint(out: &mut Vec<u8>, mut value: usize) {
    while value >= 128 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

pub(crate) fn encode(
    source: &str,
    destination: &str,
    namespace: &str,
    payload: &str,
) -> Result<Vec<u8>, WireError> {
    let bytes = source.len() + destination.len() + namespace.len() + payload.len();
    if bytes > MAX_BODY {
        return Err(WireError::Length(bytes));
    }
    let mut out = Vec::with_capacity(bytes + 24);
    out.extend([0, 0, 0, 0, 0x08, 0x00]);
    for (tag, text) in [(0x12, source), (0x1a, destination), (0x22, namespace)] {
        out.push(tag);
        varint(&mut out, text.len());
        out.extend(text.as_bytes());
    }
    out.extend([0x28, 0x00, 0x32]);
    varint(&mut out, payload.len());
    out.extend(payload.as_bytes());
    let len = out.len() - 4;
    if len > MAX_BODY {
        return Err(WireError::Length(len));
    }
    out[..4].copy_from_slice(&(len as u32).to_be_bytes());
    Ok(out)
}

fn read_varint(input: &mut &[u8]) -> Result<u64, WireError> {
    let mut value = 0;
    for shift in (0..70).step_by(7) {
        let (&byte, rest) = input
            .split_first()
            .ok_or(WireError::Protobuf("truncated varint"))?;
        *input = rest;
        if shift == 63 && byte > 1 {
            return Err(WireError::Protobuf("varint out of range"));
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 128 {
            return Ok(value);
        }
    }
    Err(WireError::Protobuf("varint out of range"))
}

fn take<'a>(input: &mut &'a [u8], size: u64) -> Result<&'a [u8], WireError> {
    let size = usize::try_from(size).map_err(|_| WireError::Protobuf("field too long"))?;
    let (field, rest) = input
        .split_at_checked(size)
        .ok_or(WireError::Protobuf("truncated field"))?;
    *input = rest;
    Ok(field)
}

fn decode(mut input: &[u8]) -> Result<Message, WireError> {
    let (mut source, mut destination, mut namespace, mut text) = (None, None, None, None);
    let (mut payload_type, mut continued) = (0, false);
    while !input.is_empty() {
        let tag = read_varint(&mut input)?;
        let field = tag >> 3;
        if field == 0 || field >= (1 << 29) {
            return Err(WireError::Protobuf("invalid field number"));
        }
        match tag & 7 {
            0 => {
                let value = read_varint(&mut input)?;
                match field {
                    5 => payload_type = value,
                    8 => continued = value != 0,
                    _ => {}
                }
            }
            1 => {
                take(&mut input, 8)?;
            }
            2 => {
                let len = read_varint(&mut input)?;
                let value = take(&mut input, len)?;
                if let Some(slot) = match field {
                    2 => Some(&mut source),
                    3 => Some(&mut destination),
                    4 => Some(&mut namespace),
                    6 => Some(&mut text),
                    _ => None,
                } {
                    *slot = Some(String::from_utf8_lossy(value).into_owned());
                }
            }
            5 => {
                take(&mut input, 4)?;
            }
            _ => return Err(WireError::Protobuf("unsupported wire type")),
        }
    }
    let (Some(source), Some(destination), Some(namespace)) = (source, destination, namespace)
    else {
        return Err(WireError::Protobuf("missing routing field"));
    };
    Ok(Message {
        source,
        destination,
        namespace,
        text: text.filter(|_| payload_type == 0 && !continued),
    })
}

#[derive(Default)]
pub(crate) struct Frames(BytesMut);

impl Frames {
    fn next(&mut self) -> Result<Option<Message>, WireError> {
        let Some(header) = self.0.first_chunk::<4>() else {
            return Ok(None);
        };
        let len = u32::from_be_bytes(*header) as usize;
        if len == 0 || len > MAX_BODY {
            return Err(WireError::Length(len));
        }
        if self.0.len() < 4 + len {
            return Ok(None);
        }
        self.0.advance(4);
        decode(&self.0.split_to(len)).map(Some)
    }

    // Keep partial frames here so selecting another task cannot discard bytes.
    pub(crate) async fn read(
        &mut self,
        socket: &mut (impl AsyncRead + Unpin),
    ) -> Result<Message, WireError> {
        loop {
            if let Some(message) = self.next()? {
                return Ok(message);
            }
            if socket.read_buf(&mut self.0).await? == 0 {
                return Err(WireError::Eof);
            }
        }
    }
}
