//! H.264 access units: Annex B in from the encoder, Annex B or length prefixes out.

use bytes::{BufMut, Bytes, BytesMut};
use farscreen_core::H264Config;

const START_CODE: [u8; 4] = [0, 0, 0, 1];
const AUD: [u8; 6] = [0, 0, 0, 1, 0x09, 0xf0];

/// Type of a NAL unit.
pub fn nal_type(nal: &[u8]) -> u8 {
    nal.first().map_or(0, |b| b & 0x1f)
}

/// NAL units of Annex B data without their start codes. Takes start codes of three and four bytes
/// and drops trailing zero bytes, which belong to the next start code.
pub fn split_annex_b(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (n, &from) in starts.iter().enumerate() {
        let to = starts.get(n + 1).map_or(data.len(), |next| next - 3);
        let mut nal = &data[from..to.max(from)];
        while let [rest @ .., 0] = nal {
            nal = rest;
        }
        if !nal.is_empty() {
            out.push(nal);
        }
    }
    out
}

/// Annex B for a transport stream: an access unit delimiter first, and the parameter sets before
/// a key frame that lacks them. Delimiters of the encoder are dropped.
pub fn ts_access_unit(nals: &[&[u8]], config: &H264Config, key: bool) -> Bytes {
    let size: usize = nals.iter().map(|n| n.len() + 4).sum();
    let mut out = BytesMut::with_capacity(size + 16 + config.sps.len() + config.pps.len());
    out.put_slice(&AUD);
    if key && !nals.iter().any(|n| nal_type(n) == 7) {
        for set in [&config.sps, &config.pps] {
            out.put_slice(&START_CODE);
            out.put_slice(set);
        }
    }
    for nal in nals.iter().filter(|n| nal_type(n) != 9) {
        out.put_slice(&START_CODE);
        out.put_slice(nal);
    }
    out.freeze()
}

/// A sample for MP4: four-byte lengths, without delimiters and parameter sets, which the init
/// segment carries.
pub fn mp4_sample(nals: &[&[u8]]) -> Bytes {
    let keep = |n: &&&[u8]| !matches!(nal_type(n), 7..=9);
    let size: usize = nals.iter().filter(keep).map(|n| n.len() + 4).sum();
    let mut out = BytesMut::with_capacity(size);
    for nal in nals.iter().filter(keep) {
        out.put_u32(nal.len() as u32);
        out.put_slice(nal);
    }
    out.freeze()
}

/// RFC 6381 name, for example `avc1.64002a`.
pub fn codec_string(sps: &[u8]) -> String {
    match sps {
        [_, profile, compat, level, ..] => format!("avc1.{profile:02x}{compat:02x}{level:02x}"),
        _ => "avc1".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> H264Config {
        H264Config {
            sps: Bytes::from_static(&[0x67, 0x64, 0x00, 0x2a, 0xac, 0x11]),
            pps: Bytes::from_static(&[0x68, 0xee, 0x3c, 0x80]),
            width: 1920,
            height: 1080,
        }
    }

    #[test]
    fn start_codes_of_both_lengths() {
        let data = [
            0, 0, 0, 1, 9, 0xf0, 0, 0, 1, 0x65, 1, 2, 0, 0, 0, 0, 1, 0x41, 3,
        ];
        let nals = split_annex_b(&data);
        assert_eq!(nals, [&[9, 0xf0][..], &[0x65, 1, 2], &[0x41, 3]]);
        assert!(split_annex_b(&[1, 2, 3]).is_empty());
        assert!(split_annex_b(&[0, 0, 1]).is_empty());
    }

    #[test]
    fn transport_units_get_a_delimiter_and_parameter_sets() {
        let key = ts_access_unit(&[&[9, 0xf0], &[0x65, 7]], &config(), true);
        let types: Vec<_> = split_annex_b(&key).iter().map(|n| nal_type(n)).collect();
        assert_eq!(types, [9, 7, 8, 5]);
        let own = ts_access_unit(&[&[0x67, 1], &[0x68, 2], &[0x65, 7]], &config(), true);
        let types: Vec<_> = split_annex_b(&own).iter().map(|n| nal_type(n)).collect();
        assert_eq!(types, [9, 7, 8, 5]);
        let plain = ts_access_unit(&[&[0x41, 7]], &config(), false);
        assert_eq!(&plain[..], &[0, 0, 0, 1, 9, 0xf0, 0, 0, 0, 1, 0x41, 7]);
    }

    #[test]
    fn mp4_samples_have_lengths_and_no_parameter_sets() {
        let sample = mp4_sample(&[&[9, 0xf0], &[0x67, 1], &[0x68, 2], &[0x65, 7, 8]]);
        assert_eq!(&sample[..], &[0, 0, 0, 3, 0x65, 7, 8]);
        assert_eq!(codec_string(&config().sps), "avc1.64002a");
    }
}
