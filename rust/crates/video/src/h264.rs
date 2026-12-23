//! H.264 byte stream handling: Annex B to AVCC, parameter sets, the avcC record.

use bytes::{BufMut, Bytes, BytesMut};

const NAL_IDR: u8 = 5;
const NAL_SPS: u8 = 7;
const NAL_PPS: u8 = 8;
const NAL_DELIMITER: u8 = 9;
const NAL_FILLER: u8 = 12;

/// What a decoder must know before the first key frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamConfig {
    /// Sequence parameter set, without a start code.
    pub sps: Bytes,
    /// Picture parameter set, without a start code.
    pub pps: Bytes,
    /// AVCDecoderConfigurationRecord with four-byte NAL lengths.
    pub avcc: Bytes,
    pub info: SpsInfo,
}

impl StreamConfig {
    fn new(sps: Bytes, pps: Bytes) -> Option<Self> {
        let info = SpsInfo::parse(&sps)?;
        let mut avcc = BytesMut::with_capacity(sps.len() + pps.len() + 16);
        avcc.put_slice(&[1, sps[1], sps[2], sps[3], 0xff, 0xe1]);
        avcc.put_u16(u16::try_from(sps.len()).ok()?);
        avcc.put_slice(&sps);
        avcc.put_u8(1);
        avcc.put_u16(u16::try_from(pps.len()).ok()?);
        avcc.put_slice(&pps);
        if matches!(info.profile, 100 | 110 | 122 | 144) {
            avcc.put_u8(0xfc | info.chroma_format);
            avcc.put_u8(0xf8 | (info.bit_depth_luma - 8));
            avcc.put_u8(0xf8 | (info.bit_depth_chroma - 8));
            avcc.put_u8(0);
        }
        Some(Self {
            sps,
            pps,
            avcc: avcc.freeze(),
            info,
        })
    }

    /// RFC 6381 name, for example `avc1.640028`.
    pub fn codec(&self) -> String {
        format!(
            "avc1.{:02X}{:02X}{:02X}",
            self.sps[1], self.sps[2], self.sps[3]
        )
    }
}

/// The fields of a sequence parameter set that matter to us.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SpsInfo {
    pub profile: u8,
    pub constraints: u8,
    pub level: u8,
    pub chroma_format: u8,
    pub bit_depth_luma: u8,
    pub bit_depth_chroma: u8,
    pub width: u32,
    pub height: u32,
    pub full_range: Option<bool>,
    /// Primaries, transfer and matrix as signalled; 1, 1, 1 is BT.709.
    pub color: Option<(u8, u8, u8)>,
    /// Pictures a decoder must hold back for reordering; None when the stream does not say,
    /// which makes some decoders add delay.
    pub reorder_frames: Option<u8>,
    signal: SignalBits,
}

/// Where the colour signalling sits, in bits after the NAL header.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct SignalBits {
    /// `vui_parameters_present_flag`
    vui: usize,
    /// From `video_signal_type_present_flag` to the last colour field; None without VUI.
    field: Option<(usize, usize)>,
}

impl SpsInfo {
    /// None for a damaged set or a chroma format that no H.264 encoder here produces.
    pub fn parse(sps: &[u8]) -> Option<Self> {
        if sps.len() < 5 || sps[0] & 0x1f != NAL_SPS {
            return None;
        }
        let payload = unescape(&sps[1..]);
        let mut bits = BitReader::new(&payload);
        let mut info = Self {
            profile: bits.bits(8)? as u8,
            constraints: bits.bits(8)? as u8,
            level: bits.bits(8)? as u8,
            chroma_format: 1,
            bit_depth_luma: 8,
            bit_depth_chroma: 8,
            ..Self::default()
        };
        bits.ue()?; // seq_parameter_set_id
        if matches!(
            info.profile,
            100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128
        ) {
            info.chroma_format = u8::try_from(bits.ue()?).ok()?;
            if info.chroma_format > 2 {
                return None;
            }
            info.bit_depth_luma = 8 + u8::try_from(bits.ue()?).ok().filter(|v| *v <= 6)?;
            info.bit_depth_chroma = 8 + u8::try_from(bits.ue()?).ok().filter(|v| *v <= 6)?;
            bits.flag()?; // qpprime_y_zero_transform_bypass
            if bits.flag()? {
                for list in 0..8 {
                    if bits.flag()? {
                        skip_scaling_list(&mut bits, if list < 6 { 16 } else { 64 })?;
                    }
                }
            }
        }
        bits.ue()?; // log2_max_frame_num
        match bits.ue()? {
            0 => {
                bits.ue()?;
            }
            1 => {
                bits.flag()?;
                bits.ue()?;
                bits.ue()?;
                for _ in 0..bits.ue()?.min(255) {
                    bits.ue()?;
                }
            }
            _ => {}
        }
        bits.ue()?; // max_num_ref_frames
        bits.flag()?;
        let columns = bits.ue()?.checked_add(1).filter(|v| *v <= 1024)?;
        let rows = bits.ue()?.checked_add(1).filter(|v| *v <= 1024)?;
        let frames_only = bits.flag()?;
        if !frames_only {
            bits.flag()?;
        }
        bits.flag()?; // direct_8x8_inference
        let field = if frames_only { 1 } else { 2 };
        info.width = columns * 16;
        info.height = rows * 16 * field;
        if bits.flag()? {
            let unit_x = if info.chroma_format == 0 { 1 } else { 2 };
            let unit_y = if info.chroma_format == 1 { 2 } else { 1 } * field;
            let (left, right, top, bottom) = (bits.ue()?, bits.ue()?, bits.ue()?, bits.ue()?);
            let crop_x = left.checked_add(right)?.checked_mul(unit_x)?;
            let crop_y = top.checked_add(bottom)?.checked_mul(unit_y)?;
            info.width = info.width.checked_sub(crop_x).filter(|v| *v > 0)?;
            info.height = info.height.checked_sub(crop_y).filter(|v| *v > 0)?;
        }
        info.signal.vui = bits.position;
        if bits.flag()? {
            // The picture can be decoded without this part, so damage here is not fatal.
            let _ = info.parse_vui(&mut bits);
        }
        Some(info)
    }

    fn parse_vui(&mut self, bits: &mut BitReader) -> Option<()> {
        if bits.flag()? && bits.bits(8)? == 255 {
            bits.bits(32)?;
        }
        if bits.flag()? {
            bits.flag()?;
        }
        let start = bits.position;
        if bits.flag()? {
            bits.bits(3)?;
            self.full_range = Some(bits.flag()?);
            if bits.flag()? {
                self.color = Some((
                    bits.bits(8)? as u8,
                    bits.bits(8)? as u8,
                    bits.bits(8)? as u8,
                ));
            }
        }
        self.signal.field = Some((start, bits.position));
        if bits.flag()? {
            bits.ue()?;
            bits.ue()?;
        }
        if bits.flag()? {
            bits.bits(32)?;
            bits.bits(32)?;
            bits.flag()?;
        }
        let nal_hrd = bits.flag()?;
        if nal_hrd {
            skip_hrd(bits)?;
        }
        let vcl_hrd = bits.flag()?;
        if vcl_hrd {
            skip_hrd(bits)?;
        }
        if nal_hrd || vcl_hrd {
            bits.flag()?;
        }
        bits.flag()?; // pic_struct_present
        if bits.flag()? {
            bits.flag()?;
            for _ in 0..4 {
                bits.ue()?;
            }
            self.reorder_frames = u8::try_from(bits.ue()?).ok();
        }
        Some(())
    }
}

/// Adds "BT.709, limited range" to a parameter set that does not name its colours. Without it
/// decoders guess by picture size, and small windows would come out in the wrong tint. None when
/// nothing has to change.
fn name_colors(sps: &[u8]) -> Option<Bytes> {
    let info = SpsInfo::parse(sps)?;
    if info.color.is_some() || info.full_range == Some(true) {
        return None;
    }
    let payload = unescape(&sps[1..]);
    // The last one bit closes the set; only zeros follow it.
    let last = payload.iter().rposition(|byte| *byte != 0)?;
    let end = last * 8 + 7 - payload[last].trailing_zeros() as usize;
    let bit = |at: usize| payload[at / 8] >> (7 - at % 8) & 1 == 1;
    let mut out: Vec<bool> = Vec::with_capacity(end + 64);
    let put = |out: &mut Vec<bool>, value: u32, count: u32| {
        out.extend((0..count).rev().map(|shift| value >> shift & 1 == 1));
    };
    // Present, format unspecified, limited range, colours present: primaries, transfer, matrix.
    let signal = |out: &mut Vec<bool>| {
        for (value, count) in [(1, 1), (5, 3), (0, 1), (1, 1)] {
            put(out, value, count);
        }
        put(out, 0x01_01_01, 24);
    };
    match info.signal.field {
        Some((from, to)) => {
            out.extend((0..from).map(bit));
            signal(&mut out);
            out.extend((to..end).map(bit));
        }
        None if !bit(info.signal.vui) => {
            out.extend((0..info.signal.vui).map(bit));
            put(&mut out, 0b100, 3); // VUI present, no aspect ratio, no overscan
            signal(&mut out);
            // No chroma position, timing, rate models, picture structure or limits.
            put(&mut out, 0, 6);
        }
        None => return None,
    }
    out.push(true);
    out.resize(out.len().div_ceil(8) * 8, false);
    let bytes = out.chunks(8).map(|bits| {
        bits.iter()
            .fold(0u8, |value, bit| value << 1 | u8::from(*bit))
    });
    let mut escaped = BytesMut::with_capacity(sps.len() + 12);
    escaped.put_u8(sps[0]);
    let mut zeros = 0;
    for byte in bytes {
        if zeros >= 2 && byte <= 3 {
            escaped.put_u8(3);
            zeros = 0;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        escaped.put_u8(byte);
    }
    Some(escaped.freeze())
}

/// Turns encoder output into access units and remembers the parameter sets, which some encoders
/// send only once.
#[derive(Debug, Default)]
pub(crate) struct StreamParser {
    /// As the encoder wrote it.
    original_sps: Bytes,
    /// As receivers get it.
    sps: Bytes,
    pps: Bytes,
    config: Option<std::sync::Arc<StreamConfig>>,
}

pub(crate) struct ParsedUnit {
    pub annex_b: Bytes,
    pub key: bool,
    /// Present with every key frame.
    pub config: Option<std::sync::Arc<StreamConfig>>,
}

impl StreamParser {
    /// Parameter sets that the encoder announced outside the stream.
    #[cfg(windows)]
    pub fn prime(&mut self, header: &[u8]) {
        let data = Bytes::copy_from_slice(header);
        self.take_parameter_sets(&data);
    }

    /// None for output without a picture.
    pub fn parse(&mut self, data: Bytes) -> Option<ParsedUnit> {
        let (mut key, mut picture, mut sets, mut filler) = (false, false, false, false);
        for nal in nal_units(&data) {
            match nal[0] & 0x1f {
                NAL_IDR => (key, picture) = (true, true),
                1..=4 => picture = true,
                NAL_SPS => sets = true,
                NAL_FILLER => filler = true,
                _ => {}
            }
        }
        if sets {
            self.take_parameter_sets(&data);
        }
        if !picture {
            return None;
        }
        // Receivers join at key frames, so each one must carry its parameter sets.
        let replace = key && !self.sps.is_empty() && (!sets || self.sps != self.original_sps);
        let annex_b = if replace || filler {
            self.rebuild(&data, replace)
        } else {
            data
        };
        Some(ParsedUnit {
            annex_b,
            key,
            config: if key { self.config.clone() } else { None },
        })
    }

    fn take_parameter_sets(&mut self, data: &Bytes) {
        for nal in nal_units(data) {
            match nal[0] & 0x1f {
                NAL_SPS if self.original_sps != nal => {
                    self.original_sps = Bytes::copy_from_slice(nal);
                    self.sps = name_colors(nal).unwrap_or_else(|| self.original_sps.clone());
                }
                NAL_PPS if self.pps != nal => self.pps = Bytes::copy_from_slice(nal),
                _ => continue,
            }
            self.config = None;
        }
        if self.config.is_none() && !self.sps.is_empty() && !self.pps.is_empty() {
            self.config = StreamConfig::new(self.sps.clone(), self.pps.clone()).map(Into::into);
        }
    }

    /// Puts in our parameter sets and drops filler, which only costs bandwidth outside constant-rate
    /// broadcast channels.
    fn rebuild(&self, data: &[u8], replace_sets: bool) -> Bytes {
        let mut out = BytesMut::with_capacity(data.len() + self.sps.len() + self.pps.len() + 16);
        let mut put = |nal: &[u8]| {
            out.put_slice(&[0, 0, 0, 1]);
            out.put_slice(nal);
        };
        let mut pending = replace_sets;
        for nal in nal_units(data) {
            let kind = nal[0] & 0x1f;
            if kind == NAL_FILLER || replace_sets && matches!(kind, NAL_SPS | NAL_PPS) {
                continue;
            }
            // A delimiter must stay the first unit.
            if pending && kind != NAL_DELIMITER {
                pending = false;
                put(&self.sps);
                put(&self.pps);
            }
            put(nal);
        }
        out.freeze()
    }
}

/// Length-prefixed form of an Annex B access unit. Parameter sets and delimiters stay out, as
/// containers carry them in the avcC record.
pub fn annex_b_to_avcc(data: &[u8]) -> Bytes {
    let mut out = BytesMut::with_capacity(data.len() + 16);
    for nal in nal_units(data) {
        if matches!(
            nal[0] & 0x1f,
            NAL_SPS | NAL_PPS | NAL_DELIMITER | NAL_FILLER
        ) {
            continue;
        }
        out.put_u32(nal.len() as u32);
        out.put_slice(nal);
    }
    out.freeze()
}

/// The NAL units of an Annex B buffer, without start codes and never empty.
pub fn nal_units(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut position = find_start_code(data, 0).map_or(data.len(), |at| at + 3);
    std::iter::from_fn(move || {
        while position < data.len() {
            let start = position;
            let next = find_start_code(data, start);
            let mut end = next.unwrap_or(data.len());
            position = next.map_or(data.len(), |at| at + 3);
            // Covers four-byte start codes and padding: a NAL unit never ends in a zero byte.
            while end > start && data[end - 1] == 0 {
                end -= 1;
            }
            if end > start {
                return Some(&data[start..end]);
            }
        }
        None
    })
}

fn find_start_code(data: &[u8], from: usize) -> Option<usize> {
    let mut at = from;
    while at + 2 < data.len() {
        // The third byte decides how far the next match can be, so most bytes are skipped.
        match data[at + 2] {
            0 => at += 1,
            1 if data[at] == 0 && data[at + 1] == 0 => return Some(at),
            _ => at += 3,
        }
    }
    None
}

/// Removes emulation prevention bytes.
fn unescape(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut zeros = 0;
    for &byte in data {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
    out
}

fn skip_scaling_list(bits: &mut BitReader, size: u32) -> Option<()> {
    let (mut last, mut next) = (8i64, 8i64);
    for _ in 0..size {
        if next != 0 {
            next = (last + i64::from(bits.se()?) + 256) % 256;
        }
        if next != 0 {
            last = next;
        }
    }
    Some(())
}

fn skip_hrd(bits: &mut BitReader) -> Option<()> {
    let count = bits.ue()?.min(31) + 1;
    bits.bits(8)?;
    for _ in 0..count {
        bits.ue()?;
        bits.ue()?;
        bits.flag()?;
    }
    bits.bits(20)?;
    Some(())
}

struct BitReader<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, position: 0 }
    }

    fn flag(&mut self) -> Option<bool> {
        let byte = self.data.get(self.position / 8)?;
        let bit = byte >> (7 - self.position % 8) & 1;
        self.position += 1;
        Some(bit == 1)
    }

    fn bits(&mut self, count: u32) -> Option<u32> {
        (0..count).try_fold(0u32, |value, _| Some(value << 1 | u32::from(self.flag()?)))
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1u32 << zeros) - 1 + self.bits(zeros)?)
    }

    fn se(&mut self) -> Option<i32> {
        let value = self.ue()?;
        let half = value.div_ceil(2) as i32;
        Some(if value % 2 == 1 { half } else { -half })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, PartialEq)]
    enum Variant {
        Complete,
        NoColors,
        NoVui,
    }

    /// 1620x1080 High 4.0 with limited-range BT.709 signalled and no reordering.
    fn sample_sps() -> Vec<u8> {
        build_sps(Variant::Complete)
    }

    fn build_sps(variant: Variant) -> Vec<u8> {
        let mut bits = Vec::new();
        let mut put =
            |value: u32, count: u32| bits.extend((0..count).rev().map(|bit| value >> bit & 1 == 1));
        fn ue(put: &mut impl FnMut(u32, u32), value: u32) {
            let length = 32 - (value + 1).leading_zeros();
            put(0, length - 1);
            put(value + 1, length);
        }
        put(100, 8);
        put(0, 8);
        put(40, 8);
        for value in [0, 1, 0, 0] {
            ue(&mut put, value);
        }
        put(0, 2); // no bypass, no scaling matrix
        for value in [0, 2, 1] {
            ue(&mut put, value);
        }
        put(0, 1);
        ue(&mut put, 101); // 102 macroblocks = 1632
        ue(&mut put, 67); // 68 macroblocks = 1088
        put(0b11, 2);
        put(1, 1);
        for value in [0, 6, 0, 4] {
            ue(&mut put, value);
        }
        put(u32::from(variant != Variant::NoVui), 1);
        if variant != Variant::NoVui {
            put(0, 2);
            put(1, 1);
            put(5, 3);
            put(0, 1);
            if variant == Variant::Complete {
                put(1, 1);
                put(0x01_01_01, 24);
            } else {
                put(0, 1);
            }
            put(0, 1); // chroma location
            put(0, 1); // timing
            put(0, 3); // HRDs, pic_struct
            put(1, 1);
            put(1, 1);
            for value in [0, 0, 10, 10, 0, 1] {
                ue(&mut put, value);
            }
        }
        put(1, 1);
        bits.resize(bits.len().div_ceil(8) * 8, false);
        let mut out = vec![0x67];
        let mut zeros = 0;
        for chunk in bits.chunks(8) {
            let byte = chunk
                .iter()
                .fold(0u8, |value, bit| value << 1 | u8::from(*bit));
            if zeros >= 2 && byte <= 3 {
                out.push(3);
                zeros = 0;
            }
            zeros = if byte == 0 { zeros + 1 } else { 0 };
            out.push(byte);
        }
        out
    }

    fn annex_b(units: &[&[u8]]) -> Bytes {
        let mut out = BytesMut::new();
        for unit in units {
            out.put_slice(&[0, 0, 0, 1]);
            out.put_slice(unit);
        }
        out.freeze()
    }

    #[test]
    fn reads_an_sps() {
        let info = SpsInfo::parse(&sample_sps()).unwrap();
        assert_eq!((info.profile, info.level), (100, 40));
        assert_eq!((info.width, info.height), (1620, 1080));
        assert_eq!(info.full_range, Some(false));
        assert_eq!(info.color, Some((1, 1, 1)));
        assert_eq!(info.reorder_frames, Some(0));
    }

    #[test]
    fn colors_are_named_when_the_encoder_does_not() {
        // From Intel's encoder: limited range signalled, colours not.
        let named = sample_sps();
        assert_eq!(name_colors(&named), None);
        for variant in [Variant::NoColors, Variant::NoVui] {
            let before = SpsInfo::parse(&build_sps(variant)).unwrap();
            assert_eq!(before.color, None);
            let sps = name_colors(&build_sps(variant)).unwrap();
            let after = SpsInfo::parse(&sps).unwrap();
            assert_eq!(after.color, Some((1, 1, 1)));
            assert_eq!(after.full_range, Some(false));
            assert_eq!((after.width, after.height), (1620, 1080));
            assert_eq!(after.reorder_frames, before.reorder_frames);
            assert_eq!(name_colors(&sps), None);
        }
        assert_eq!(name_colors(&build_sps(Variant::NoColors)).unwrap(), named);
    }

    #[test]
    fn damaged_sps_is_refused_not_a_panic() {
        let sps = sample_sps();
        for length in 0..12 {
            assert_eq!(SpsInfo::parse(&sps[..length]), None);
        }
        assert_eq!(SpsInfo::parse(&[0x67; 40]).map(|i| i.width > 0), None);
        let mut noise = 0x1234_5678_u32;
        for _ in 0..20_000 {
            let bytes: Vec<u8> = (0..40)
                .map(|index| {
                    noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    if index == 0 {
                        0x67
                    } else {
                        (noise >> 24) as u8
                    }
                })
                .collect();
            let _ = SpsInfo::parse(&bytes);
        }
    }

    #[test]
    fn splits_on_both_start_codes() {
        let data = [0, 0, 1, 9, 16, 0, 0, 0, 1, 0x65, 7, 0, 0, 1, 0x41, 8, 0, 0];
        let units: Vec<&[u8]> = nal_units(&data).collect();
        assert_eq!(units, [&[9, 16][..], &[0x65, 7], &[0x41, 8]]);
        assert_eq!(nal_units(&[]).count(), 0);
        assert_eq!(nal_units(&[1, 2, 3, 4]).count(), 0);
        assert_eq!(nal_units(&[0, 0, 1]).count(), 0);
    }

    #[test]
    fn key_frames_always_carry_parameter_sets() {
        let sps = sample_sps();
        let pps = [0x68, 0xce, 0x3c, 0x80];
        let mut parser = StreamParser::default();
        let first = parser
            .parse(annex_b(&[&[9, 16], &sps, &pps, &[0x65, 1]]))
            .unwrap();
        assert!(first.key);
        let config = first.config.unwrap();
        assert_eq!(config.codec(), "avc1.640028");
        assert_eq!(&config.avcc[..6], &[1, 100, 0, 40, 0xff, 0xe1]);
        assert_eq!(
            &config.avcc[config.avcc.len() - 4..],
            &[0xfd, 0xf8, 0xf8, 0]
        );

        let delta = parser.parse(annex_b(&[&[9, 48], &[0x41, 1]])).unwrap();
        assert!(!delta.key && delta.config.is_none());

        let second = parser.parse(annex_b(&[&[9, 16], &[0x65, 2]])).unwrap();
        let units: Vec<&[u8]> = nal_units(&second.annex_b).collect();
        assert_eq!(units, [&[9, 16][..], &sps, &pps, &[0x65, 2]]);
        assert!(second.config.is_some());
    }

    #[test]
    fn filler_and_empty_output_are_dropped() {
        let mut parser = StreamParser::default();
        let unit = parser
            .parse(annex_b(&[&[0x41, 1], &[12, 0xff, 0xff, 0x80]]))
            .unwrap();
        assert_eq!(unit.annex_b, annex_b(&[&[0x41, 1]]));
        assert!(parser.parse(annex_b(&[&[9, 16]])).is_none());
    }

    #[test]
    fn avcc_has_lengths_and_no_parameter_sets() {
        let data = annex_b(&[&[9, 16], &[0x67, 1], &[0x68, 1], &[6, 5, 1], &[0x65, 1, 2]]);
        let avcc = annex_b_to_avcc(&data);
        assert_eq!(&avcc[..], &[0, 0, 0, 3, 6, 5, 1, 0, 0, 0, 3, 0x65, 1, 2]);
    }
}
