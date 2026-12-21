//! The window cases of `test/streams/service.test.ts`, and playlists of the TypeScript window.

mod common;

use bytes::Bytes;
use farscreen_streams::hls::{HlsOptions, HlsWindow};
use farscreen_streams::packets::Packet;

fn packet(data: Vec<u8>, start: bool, time: f64, end: f64) -> Packet {
    Packet {
        data: Bytes::from(data),
        start,
        time,
        end,
    }
}

#[test]
fn hls_window_rolling_sequence_numbers_discontinuity_count_ts_segments_are_self_contained() {
    let options = HlsOptions {
        listed: 3,
        grace: 2,
        segment_sec: 1.0,
    };
    let mut w = HlsWindow::new(false, options);
    w.header(None);
    let second = |w: &mut HlsWindow, t: u8| {
        w.push(&packet(vec![t], true, f64::from(t), f64::from(t) + 1.0));
    };
    for t in 0..4 {
        second(&mut w, t);
    }
    w.header(None);
    for t in 10..13 {
        second(&mut w, t);
    }
    // 0..3 from the first encoding (3 cut by the restart), then 10, 11.
    let list = w.playlist();
    assert!(
        list.contains("MEDIA-SEQUENCE:3\n#EXT-X-DISCONTINUITY-SEQUENCE:0\n"),
        "{list}"
    );
    assert!(
        list.contains("seg-3.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:1.000,\nseg-4.ts\n"),
        "{list}"
    );
    second(&mut w, 13);
    second(&mut w, 14);
    let list = w.playlist();
    assert!(
        list.contains("MEDIA-SEQUENCE:5\n#EXT-X-DISCONTINUITY-SEQUENCE:1\n"),
        "{list}"
    );
    assert!(w.file("seg-4.ts").is_some());
    assert!(w.file("seg-1.ts").is_none());
    assert!(w.file("../seg-4.ts").is_none());
    assert!(w.file("seg-4.m4s").is_none());
    assert!(w.file("seg-+4.ts").is_none());
}

#[test]
fn hls_window_cuts_without_a_key_frame_rather_than_exceeding_the_target_duration() {
    let mut w = HlsWindow::new(false, HlsOptions::default());
    w.header(None);
    for i in 0..100 {
        let time = f64::from(i) / 10.0;
        w.push(&packet(vec![0], i == 0, time, time + 0.1));
    }
    let list = w.playlist();
    let durations: Vec<f64> = (list.lines())
        .filter_map(|l| l.strip_prefix("#EXTINF:"))
        .map(|d| d.trim_end_matches(',').parse().unwrap())
        .collect();
    assert!(durations.len() >= 2 && durations.iter().all(|d| d.round() <= 3.0));
    assert!(!list.contains("INDEPENDENT"));
}

#[test]
fn playlists_are_those_of_the_typescript_window() {
    let options = HlsOptions {
        listed: 3,
        grace: 2,
        segment_sec: 2.0,
    };
    let mut w = HlsWindow::new(true, options);
    let mut lists = Vec::new();
    w.header(Some(Bytes::from_static(b"init-a")));
    for i in 0..40u8 {
        if i == 25 {
            w.header(Some(Bytes::from_static(b"init-b")));
        }
        let time = f64::from(i) * 0.5;
        w.push(&packet(vec![i], i % 5 == 0, time, time + 0.5));
        if i % 7 == 6 {
            lists.push(w.playlist());
        }
    }
    lists.push(w.playlist());
    let golden = String::from_utf8(common::data_file("hls-playlists.txt")).unwrap();
    let golden: Vec<&str> = golden.split("----\n").collect();
    assert_eq!(lists, golden);
    assert_eq!(w.file("init-1.mp4").as_deref(), Some(&b"init-b"[..]));
    assert!(
        w.file("init.mp4").is_some(),
        "kept while a kept segment needs it"
    );
    let last = (w.playlist().lines())
        .filter_map(|l| l.strip_prefix("seg-"))
        .next_back()
        .map(|l| format!("seg-{l}"))
        .unwrap();
    assert!(w.file(&last).is_some());
}
