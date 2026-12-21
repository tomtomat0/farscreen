//! Ported from the subtitle cases of `test/media/subtitles-queue.test.ts`.

use super::*;
use farscreen_core::testing::TempFolder;
use farscreen_model::SubtitleOrigin;

const SRT: &str = "\u{feff}1\r\n00:00:01,500 --> 00:00:03,000\r\n<font color=\"red\">Hello</font> & <i>welcome</i>\r\n{\\an8}up top\r\n\r\n2\r\n00:01:00,25 --> 00:01:02,000\r\nSecond\r\n\r\n3\r\nbroken --> line\r\nno\r\n";

#[test]
fn subrip_becomes_webvtt_dots_tags_escaping_bom() {
    assert_eq!(
        to_vtt(SRT.as_bytes(), SubtitleFormat::Srt, 0.0),
        "WEBVTT\n\n00:00:01.500 --> 00:00:03.000\nHello &amp; <i>welcome</i>\nup top\n\n00:01:00.250 --> 00:01:02.000\nSecond\n"
    );
}

#[test]
fn ass_dialogue_lines_with_commas_overrides_and_line_breaks() {
    let ass = [
        "[Script Info]",
        "Title: x",
        "",
        "[V4+ Styles]",
        "Format: Name, Fontname",
        "Style: Default,Arial",
        "",
        "[Events]",
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text",
        "Dialogue: 0,0:00:05.10,0:00:07.00,Default,,0,0,0,,{\\i1}Well,{\\i0} hello\\Nthere",
        "Comment: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,not shown",
        "Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,first",
    ]
    .join("\n");
    assert_eq!(
        to_vtt(ass.as_bytes(), SubtitleFormat::Ass, 0.0),
        "WEBVTT\n\n00:00:02.000 --> 00:00:03.000\nfirst\n\n00:00:05.100 --> 00:00:07.000\nWell, hello\nthere\n"
    );
}

#[test]
fn shifting_for_converted_streams_drops_past_cues_and_keeps_cue_settings() {
    let vtt = "WEBVTT\n\nSTYLE\n::cue {}\n\n00:10.000 --> 00:12.000 line:0\nA\n\n00:00:30.000 --> 00:00:31.000\nB\n";
    assert_eq!(
        shift_vtt(vtt, 11.0),
        "WEBVTT\n\n00:00:00.000 --> 00:00:01.000 line:0\nA\n\n00:00:19.000 --> 00:00:20.000\nB\n"
    );
    assert_eq!(shift_vtt(vtt, 0.0), vtt);
    assert_eq!(
        to_vtt(SRT.as_bytes(), SubtitleFormat::Srt, 100.0),
        "WEBVTT\n"
    );
}

#[test]
fn text_decoding_utf16_byte_order_marks_and_windows_1252() {
    let mut le = vec![0xff, 0xfe];
    le.extend("Grüße".encode_utf16().flat_map(u16::to_le_bytes));
    assert_eq!(decode_subtitle(&le), "Grüße");
    let mut be = vec![0xfe, 0xff];
    be.extend("Grüße".encode_utf16().flat_map(u16::to_be_bytes));
    assert_eq!(decode_subtitle(&be), "Grüße");
    assert_eq!(decode_subtitle(&[0x47, 0x72, 0xfc, 0xdf, 0x65]), "Grüße");
    assert_eq!(
        decode_subtitle(&[0x80, 0x93, 0x81]),
        "\u{20ac}\u{201c}\u{81}"
    );
}

#[test]
fn time_stamps_like_the_regular_expression() {
    assert_eq!(
        timing("00:00:01,500 --> 00:00:03,000"),
        Some((1.5, 3.0, ""))
    );
    assert_eq!(
        timing("1:02:03.4 --> 1:02:04 x"),
        Some((3723.4, 3724.0, " x"))
    );
    assert_eq!(timing("cue 00:05.000-->00:06.000"), Some((5.0, 6.0, "")));
    assert_eq!(timing("broken --> line"), None);
    assert_eq!(timing("00:01.0000 --> 00:02.000"), None);
    assert_eq!(timing("1000:00:00 --> 0:00:01"), Some((0.0, 1.0, "")));
}

#[test]
fn sidecar_discovery_same_base_name_language_codes_forced_unique_labels() {
    let dir = TempFolder::new();
    let names = [
        "Movie.mkv",
        "Movie.srt",
        "Movie.en.srt",
        "Movie.EN.forced.srt",
        "Movie.de.ass",
        "Movie.director.vtt",
        "Movie2.srt",
        "Movie.en.srt.bak",
        "Other.srt",
    ];
    for name in names {
        let body = if name.ends_with(".mkv") {
            "x"
        } else {
            "1\n00:00:01,000 --> 00:00:02,000\nx\n"
        };
        std::fs::write(dir.path().join(name), body).unwrap();
    }
    std::fs::write(dir.path().join("Movie.fr.srt"), "").unwrap(); // empty files are skipped
    let found = find_sidecars(&dir.path().join("Movie.mkv"));
    let seen: Vec<_> = found
        .iter()
        .map(|s| (s.label.as_str(), s.language.as_deref(), s.format))
        .collect();
    assert_eq!(
        seen,
        [
            ("Subtitles", None, SubtitleFormat::Srt),
            ("German", Some("de"), SubtitleFormat::Ass),
            ("English", Some("en"), SubtitleFormat::Srt),
            ("director", None, SubtitleFormat::Vtt),
            ("English (forced)", Some("en"), SubtitleFormat::Srt),
        ]
    );
    let track = |label: &str| SubtitleTrack {
        id: "x".into(),
        label: label.into(),
        language: Some("en".into()),
        origin: SubtitleOrigin::Sidecar,
    };
    let mut tracks = [track("English"), track("English")];
    unique_labels(&mut tracks);
    assert_eq!(tracks.map(|t| t.label), ["English", "English (2)"]);
    assert!(find_sidecars(&dir.path().join("missing").join("x.mkv")).is_empty());
}
