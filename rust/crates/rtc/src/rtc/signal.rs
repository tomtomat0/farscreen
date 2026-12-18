use serde::{Deserialize, Serialize};

/// Signaling between the two ends, relayed as JSON (`RtcSignal` in src/shared/engine.ts).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum RtcSignal {
    Offer {
        sdp: String,
    },
    Answer {
        sdp: String,
    },
    #[serde(rename_all = "camelCase")]
    Candidate {
        candidate: String,
        // Always written, as null when unknown: the page passes them straight to the browser.
        #[serde(default)]
        sdp_mid: Option<String>,
        #[serde(default, rename = "sdpMLineIndex")]
        sdp_mline_index: Option<u16>,
    },
    EndOfCandidates,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(json: &str, signal: RtcSignal) {
        assert_eq!(serde_json::from_str::<RtcSignal>(json).unwrap(), signal);
        assert_eq!(serde_json::to_string(&signal).unwrap(), json);
    }

    #[test]
    fn has_the_shapes_the_page_expects() {
        round_trip(
            r#"{"type":"offer","sdp":"v=0"}"#,
            RtcSignal::Offer { sdp: "v=0".into() },
        );
        round_trip(
            r#"{"type":"answer","sdp":"v=0"}"#,
            RtcSignal::Answer { sdp: "v=0".into() },
        );
        round_trip(
            r#"{"type":"end-of-candidates"}"#,
            RtcSignal::EndOfCandidates,
        );
        round_trip(
            r#"{"type":"candidate","candidate":"candidate:1","sdpMid":"0","sdpMLineIndex":0}"#,
            RtcSignal::Candidate {
                candidate: "candidate:1".into(),
                sdp_mid: Some("0".into()),
                sdp_mline_index: Some(0),
            },
        );
        round_trip(
            r#"{"type":"candidate","candidate":"candidate:1","sdpMid":null,"sdpMLineIndex":null}"#,
            RtcSignal::Candidate {
                candidate: "candidate:1".into(),
                sdp_mid: None,
                sdp_mline_index: None,
            },
        );
    }
}
