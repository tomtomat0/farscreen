//! Brings encoded H.264 pictures into the form the RTP packetizer needs.

use std::sync::Arc;

/// How the NAL units of an access unit are delimited. This cannot be guessed safely: an AVCC unit
/// of 256 to 511 bytes starts with the same three bytes as an Annex B start code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum H264Framing {
    /// Start codes of three or four bytes.
    AnnexB,
    /// Four-byte big-endian lengths.
    Avcc,
}

const IDR: u8 = 5;
const SPS: u8 = 7;
const PPS: u8 = 8;
const AUD: u8 = 9;
const FILLER: u8 = 12;

fn kind(nal: &[u8]) -> u8 {
    nal.first().map_or(0, |b| b & 0x1f)
}

/// NAL units without their delimiters. Malformed trailing data is left out.
pub fn nal_units(data: &[u8], framing: H264Framing) -> Vec<&[u8]> {
    match framing {
        H264Framing::AnnexB => annex_b_units(data),
        H264Framing::Avcc => avcc_units(data),
    }
}

fn avcc_units(mut data: &[u8]) -> Vec<&[u8]> {
    let mut units = Vec::new();
    while let Some((length, rest)) = data.split_first_chunk::<4>() {
        let length = u32::from_be_bytes(*length) as usize;
        let Some((unit, next)) = rest.split_at_checked(length) else {
            break;
        };
        if !unit.is_empty() {
            units.push(unit);
        }
        data = next;
    }
    units
}

fn annex_b_units(data: &[u8]) -> Vec<&[u8]> {
    let mut units = Vec::new();
    let mut start = None;
    let mut i = 0;
    while i + 2 < data.len() {
        if data[i + 2] > 1 {
            i += 3;
        } else if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            push_trimmed(&mut units, data, start, i);
            start = Some(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    push_trimmed(&mut units, data, start, data.len());
    units
}

/// A NAL unit never ends in a zero byte, so zeros before a start code belong to the delimiter.
fn push_trimmed<'a>(units: &mut Vec<&'a [u8]>, data: &'a [u8], start: Option<usize>, end: usize) {
    let Some(start) = start else { return };
    let mut unit = &data[start..end];
    while let [rest @ .., 0] = unit {
        unit = rest;
    }
    if !unit.is_empty() {
        units.push(unit);
    }
}

/// One access unit, ready to send.
#[derive(Debug, Clone)]
pub(crate) struct Prepared {
    /// Annex B with four-byte start codes. Shared by all connections it is sent on.
    pub data: Arc<[u8]>,
    /// Decoding can start here: the unit has an IDR picture.
    pub key: bool,
}

/// Keeps the parameter sets, because encoders may deliver them once or apart from the pictures
/// while a receiver needs them with every key frame.
#[derive(Default)]
pub(crate) struct Preparer {
    sps: Vec<u8>,
    pps: Vec<u8>,
}

impl Preparer {
    /// Returns None when the unit has no picture in it.
    pub fn prepare(&mut self, data: &[u8], framing: H264Framing) -> Option<Prepared> {
        let units = nal_units(data, framing);
        let mut key = false;
        let mut picture = false;
        for unit in &units {
            match kind(unit) {
                SPS => replace(&mut self.sps, unit),
                PPS => replace(&mut self.pps, unit),
                IDR => (key, picture) = (true, true),
                1..IDR => picture = true,
                _ => {}
            }
        }
        if !picture {
            return None;
        }
        let mut out = Vec::with_capacity(data.len() + self.sps.len() + self.pps.len() + 64);
        if key {
            append(&mut out, &self.sps);
            append(&mut out, &self.pps);
        }
        for unit in units {
            // The parameter sets are in front already; the other two only cost bytes.
            if !matches!(kind(unit), SPS | PPS | AUD | FILLER) {
                append(&mut out, unit);
            }
        }
        Some(Prepared {
            data: out.into(),
            key,
        })
    }
}

fn replace(stored: &mut Vec<u8>, unit: &[u8]) {
    stored.clear();
    stored.extend_from_slice(unit);
}

fn append(out: &mut Vec<u8>, unit: &[u8]) {
    if !unit.is_empty() {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(unit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_both_framings() {
        let annex_b = [
            0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 0, 0, 3, 1, 9, 0,
        ];
        let expected: Vec<&[u8]> = vec![&[0x67, 1], &[0x68, 2], &[0x65, 0, 0, 3, 1, 9]];
        assert_eq!(nal_units(&annex_b, H264Framing::AnnexB), expected);
        let avcc = [
            0, 0, 0, 2, 0x67, 1, 0, 0, 0, 2, 0x68, 2, 0, 0, 0, 6, 0x65, 0, 0, 3, 1, 9, 0, 0, 0, 99,
            1,
        ];
        assert_eq!(nal_units(&avcc, H264Framing::Avcc), expected);
        assert!(nal_units(&[1, 2, 3], H264Framing::AnnexB).is_empty());
        assert!(nal_units(&[], H264Framing::Avcc).is_empty());
    }

    #[test]
    fn an_avcc_unit_that_looks_like_a_start_code_survives() {
        let mut data = vec![0, 0, 1, 0x2c, 0x41]; // 300 bytes
        data.resize(304, 7);
        let units = nal_units(&data, H264Framing::Avcc);
        assert_eq!((units.len(), units[0].len()), (1, 300));
    }

    #[test]
    fn key_frames_always_carry_the_parameter_sets() {
        let mut p = Preparer::default();
        assert!(
            p.prepare(
                &[0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2],
                H264Framing::AnnexB
            )
            .is_none()
        );
        let key = p
            .prepare(
                &[0, 0, 0, 1, 9, 0xf0, 0, 0, 0, 1, 0x65, 5],
                H264Framing::AnnexB,
            )
            .unwrap();
        assert!(key.key);
        assert_eq!(
            *key.data,
            [
                0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 5
            ]
        );
        let delta = p
            .prepare(&[0, 0, 0, 2, 0x41, 5], H264Framing::Avcc)
            .unwrap();
        assert!(!delta.key);
        assert_eq!(*delta.data, [0, 0, 0, 1, 0x41, 5]);
        let own = p
            .prepare(
                &[0, 0, 1, 0x67, 8, 0, 0, 1, 0x68, 9, 0, 0, 1, 0x65, 5],
                H264Framing::AnnexB,
            )
            .unwrap();
        assert_eq!(
            *own.data,
            [
                0, 0, 0, 1, 0x67, 8, 0, 0, 0, 1, 0x68, 9, 0, 0, 0, 1, 0x65, 5
            ]
        );
    }
}
