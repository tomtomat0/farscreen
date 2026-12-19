/// The fourth field of DLNA's protocolInfo, also sent as the header `contentFeatures.dlna.org`.
/// Here because the DLNA driver, files and live streams all need it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DlnaFeatures {
    pub seekable: bool,
    pub live: bool,
    pub converted: bool,
    pub image: bool,
}

impl DlnaFeatures {
    /// DLNA.ORG_PN is left out on purpose: a wrong profile name makes TVs refuse a file they
    /// could play.
    pub fn header(self) -> String {
        // First digit: seek by time, second: by bytes (ranges).
        let op = if self.seekable && !self.live {
            "01"
        } else {
            "00"
        };
        let converted = u8::from(self.converted || self.live);
        // Bits: 27 start moves, 24 streaming, 23 interactive, 22 background, 21 connection may
        // stall, 20 DLNA 1.5.
        let flags = match self {
            Self { live: true, .. } => 0x0950_0000_u32,
            Self { image: true, .. } => 0x00d0_0000,
            _ => 0x0170_0000,
        };
        let zeros = "0".repeat(24);
        format!("DLNA.ORG_OP={op};DLNA.ORG_CI={converted};DLNA.ORG_FLAGS={flags:08x}{zeros}")
    }
}

#[cfg(test)]
mod tests {
    use super::DlnaFeatures;

    /// Expected values come from running `src/main/core/dlna-features.ts`.
    #[test]
    fn the_header_is_the_same_as_before() {
        let features = |seekable, live, converted, image| DlnaFeatures {
            seekable,
            live,
            converted,
            image,
        };
        for (features, op, converted, flags) in [
            (features(true, false, false, false), "01", 0, "01700000"),
            (features(false, false, true, false), "00", 1, "01700000"),
            (features(true, true, false, false), "00", 1, "09500000"),
            (features(true, false, false, true), "01", 0, "00d00000"),
        ] {
            let zeros = "000000000000000000000000";
            let start = format!("DLNA.ORG_OP={op};DLNA.ORG_CI={converted};");
            let expected = format!("{start}DLNA.ORG_FLAGS={flags}{zeros}");
            assert_eq!(features.header(), expected);
        }
    }
}
