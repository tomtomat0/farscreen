//! Cases of `test/streams/formats.test.ts`, and golden output of the TypeScript writers
//! (`tests/data/golden.ts` made the files).

mod common;

use bytes::Bytes;
use common::*;
use farscreen_streams::aac::AacConfig;
use farscreen_streams::fmp4::{self, Mp4Tracks};
use farscreen_streams::h264;
use farscreen_streams::packets::{Container, Item, Packager, Packet, Tracks};
use farscreen_streams::ts::{TS_BASE, TsInterleaver, TsMuxer, crc32_mpeg};

fn aac() -> AacConfig {
    AacConfig::stereo(48000)
}

fn packets(items: &[Item]) -> Vec<Packet> {
    (items.iter())
        .filter_map(|i| match i {
            Item::Packet(p) => Some(p.clone()),
            Item::Header { .. } => None,
        })
        .collect()
}

fn concat(packets: &[Packet]) -> Vec<u8> {
    packets.iter().flat_map(|p| p.data.to_vec()).collect()
}

/// Feeds the interleaver what `TsPacketizer` got from `makeSecond(n)`: all sound of a second,
/// then all its pictures, then a drain.
fn synth_ts(seconds: i64, video: bool, audio_track: bool, audio_data: bool) -> Vec<Packet> {
    let mut ts = TsInterleaver::new(video, audio_track.then(aac));
    let config = config(1920);
    let mut out = Vec::new();
    for n in 0..seconds {
        if audio_data {
            let from = ceil_div(n * 48000, 1024);
            let to = ceil_div((n + 1) * 48000, 1024);
            for k in from..to {
                ts.queue_audio(k * 1920, 1920, Bytes::from(vec![(k & 0xff) as u8; 200]));
            }
        }
        if video {
            for i in 0..30 {
                let nal = frame_nal(i == 0, ((n * 30 + i) & 0x7f) as u8, 300);
                let unit = h264::ts_access_unit(&[&nal], &config, i == 0);
                let dts = n * 90000 + i * 3000;
                ts.queue_video(dts, dts, 3000, i == 0, unit);
            }
        }
        ts.drain(false, &mut out);
    }
    out
}

fn assert_golden(name: &str, packets: &[Packet]) {
    let expected = data_file(&format!("{name}.bin"));
    let index = golden_index(&format!("{name}.json"));
    assert_eq!(packets.len(), index.len(), "{name}: number of packets");
    for (n, (p, (len, start, time, end))) in packets.iter().zip(&index).enumerate() {
        assert_eq!(
            (p.data.len(), p.start),
            (*len, *start),
            "{name}: packet {n}"
        );
        assert!(
            (p.time - time).abs() < 1e-9 && (p.end - end).abs() < 1e-9,
            "{name}: {n}"
        );
    }
    assert!(concat(packets) == expected, "{name}: bytes differ");
}

#[test]
fn golden_transport_streams_of_the_typescript_packetizer() {
    assert_golden("ts-av", &synth_ts(4, true, true, true));
    assert_golden("ts-a", &synth_ts(2, false, true, true));
    assert_golden("ts-v-silent", &synth_ts(4, true, true, false));
}

#[test]
fn golden_single_muxer_calls() {
    let mut mux = TsMuxer::new(true, true);
    let mut out = Vec::new();
    out.extend_from_slice(&mux.tables());
    out.extend_from_slice(&mux.video(6000, 3000, true, &[7; 400]));
    out.extend_from_slice(&mux.audio(1920, aac(), &[9; 150]));
    out.extend_from_slice(&mux.video(9000, 9000, false, &[5; 100]));
    out.extend_from_slice(&TsMuxer::new(false, true).tables());
    out.extend_from_slice(&TsMuxer::new(true, false).tables());
    assert!(out == data_file("ts-calls.bin"));
}

#[test]
fn reference_values_crc_32_mpeg_2_and_adts_header() {
    assert_eq!(crc32_mpeg(b"123456789"), 0x0376_e6e7);
    let header: String = (aac().adts_header(100).iter())
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(header, "fff14c800d7ffc");
}

#[test]
fn mpeg_ts_output_parses_back_tables_continuity_timestamps_nal_units_adts() {
    let out = synth_ts(4, true, true, true);
    let first_start = out.iter().position(|p| p.start).unwrap();
    let ts = read_ts(&concat(&out[first_start..])).unwrap();
    assert_eq!(ts.first_pids[..3], [0, 0x1000, 0x100]);
    assert_eq!(ts.pmt, [(0x1b, 0x100), (0x0f, 0x101)]);
    let video: Vec<_> = ts.pes.iter().filter(|p| p.pid == 0x100).collect();
    let audio: Vec<_> = ts.pes.iter().filter(|p| p.pid == 0x101).collect();
    assert!(video.len() >= 90 && audio.len() >= 130);
    assert_eq!(video[0].pts, TS_BASE);
    assert_eq!(video[30].pts, TS_BASE + 90000);
    let types = |data: &[u8]| nals(data).iter().map(|n| n[0] & 31).collect::<Vec<_>>();
    assert_eq!(types(&video[0].data), [9, 7, 8, 5]);
    assert_eq!(types(&video[1].data), [9, 1]);
    assert_eq!(nals(&video[1].data)[1], frame_nal(false, 1, 300));
    assert!(video[0].random_access && !video[1].random_access);
    let a = &audio[0].data;
    assert_eq!([a[0], a[1]], [0xff, 0xf1]);
    let declared =
        (usize::from(a[3] & 3) << 11) | (usize::from(a[4]) << 3) | usize::from(a[5] >> 5);
    assert_eq!(declared, a.len());
    assert_eq!(a.len(), 207);
    // The clock must never run ahead of the data and never pause for long.
    for pair in ts.pcrs.windows(2) {
        assert!(pair[1] > pair[0] && pair[1] - pair[0] <= 9000);
    }
    // Sound and pictures are interleaved, not one second of one after the other.
    let order: Vec<u16> = ts.pes.iter().take(20).map(|p| p.pid).collect();
    assert!(order.contains(&0x100) && order.contains(&0x101));
}

#[test]
fn mpeg_ts_does_not_wait_forever_for_a_silent_track() {
    assert!(synth_ts(4, true, true, false).len() >= 60);
}

/// Adapted from "MPEG-TS: B-frame offsets, restart keeps time and continuity, audio only". There
/// are no B-frames: the engine gives one time stamp per picture.
#[test]
fn mpeg_ts_new_parameter_sets_keep_time_and_continuity_audio_only() {
    let mut p = Packager::new(
        Container::Ts,
        Tracks {
            video: true,
            audio: false,
        },
        aac(),
    );
    let mut items = Vec::new();
    for packet in second(0, true, false, 1920, 300) {
        items.extend(p.push(packet));
    }
    let narrow = config(640);
    let changed = p.push(picture(true, 1, 10_000_000, &narrow, 300));
    let header = changed.iter().find_map(|i| match i {
        Item::Header { compatible, .. } => Some(*compatible),
        Item::Packet(_) => None,
    });
    assert_eq!(header, Some(true), "new parameter sets travel in band");
    items.extend(changed);
    items.extend(p.push(picture(false, 2, 10_333_333, &narrow, 300)));
    let mut tail = Vec::new();
    p.finish(&mut tail);
    items.extend(tail);
    let ts = read_ts(&concat(&packets(&items))).unwrap();
    let dts: Vec<i64> = ts.pes.iter().map(|x| x.dts - TS_BASE).collect();
    assert_eq!(dts.len(), 32);
    assert_eq!(dts[30], 90000);
    assert!(dts.windows(2).all(|w| w[1] > w[0]));

    let mut q = Packager::new(
        Container::Ts,
        Tracks {
            video: false,
            audio: true,
        },
        aac(),
    );
    let mut out = Vec::new();
    for packet in second(0, false, true, 1920, 300) {
        out.extend(packets(&q.push(packet)));
    }
    assert!(out[0].start);
    assert!(out.iter().filter(|x| x.start).count() >= 2);
    let parsed = read_ts(&concat(&out)).unwrap();
    assert_eq!(parsed.pmt, [(0x0f, 0x101)]);
    assert!(parsed.pcrs.len() >= 10);
}

/// Adapted from "init segment: codecs, parameter sets, defaults": the writer's init segment.
#[test]
fn init_segment_codecs_parameter_sets_defaults() {
    let tracks = Mp4Tracks {
        video: Some((*config(1920)).clone()),
        audio: Some(aac()),
    };
    assert_eq!(tracks.codecs(), ["avc1.64002a", "mp4a.40.2"]);
    let init = fmp4::init_segment(&tracks);
    let top: Vec<String> = boxes(&init, 0, init.len())
        .into_iter()
        .map(|b| b.0)
        .collect();
    assert_eq!(top, ["ftyp", "moov"]);
    let moov = find(&init, &["moov"]).unwrap();
    let traks: Vec<_> = boxes(moov, 0, moov.len())
        .into_iter()
        .filter(|b| b.0 == "trak")
        .collect();
    assert_eq!(traks.len(), 2);
    let video = &moov[traks[0].1..traks[0].2];
    let entry = ["mdia", "minf", "stbl", "stsd", "avc1"];
    let avc1 = find(video, &entry).unwrap();
    assert_eq!(
        (
            u16::from_be_bytes([avc1[24], avc1[25]]),
            u16::from_be_bytes([avc1[26], avc1[27]])
        ),
        (1920, 1080)
    );
    let avcc = find(video, &[&entry[..], &["avcC"]].concat()).unwrap();
    assert_eq!(avcc[..6], [1, 0x64, 0x00, 0x2a, 0xff, 0xe1]);
    assert_eq!(avcc[8..14], SPS);
    assert_eq!(avcc[14], 1);
    assert_eq!(avcc[17..], PPS);
    let mdhd = find(video, &["mdia", "mdhd"]).unwrap();
    assert_eq!(u32_at(mdhd, 12), 90000);
    let sound = &moov[traks[1].1..traks[1].2];
    let entry = ["mdia", "minf", "stbl", "stsd", "mp4a", "esds"];
    let esds = find(sound, &entry).unwrap();
    let asc = esds.windows(2).position(|w| w == [5, 2]).unwrap();
    assert_eq!(esds[asc + 2..asc + 4], [0x11, 0x90]);
    assert_eq!(u32_at(find(sound, &["mdia", "mdhd"]).unwrap(), 12), 48000);
    let mvex = find(&init, &["moov", "mvex"]).unwrap();
    let trex: Vec<u32> = (boxes(mvex, 0, mvex.len()).iter())
        .map(|b| u32_at(mvex, b.1 + 4))
        .collect();
    assert_eq!(trex, [1, 2]);
    assert_eq!(
        fmp4::init_segment(&tracks),
        init,
        "the same tracks give the same bytes"
    );
}

/// Adapted from "samples of two tracks in one moof".
#[test]
fn samples_of_two_tracks_in_one_moof() {
    let mut p = Packager::new(
        Container::Mp4,
        Tracks {
            video: true,
            audio: true,
        },
        aac(),
    );
    let mut items = Vec::new();
    for packet in interleaved(0, true, true)
        .into_iter()
        .chain(interleaved(1, true, true))
    {
        items.extend(p.push(packet));
    }
    let out = packets(&items);
    let (_, runs) = read_fragment(&out[0].data);
    assert_eq!(runs.iter().map(|r| r.track).collect::<Vec<_>>(), [1, 2]);
    let (video, sound) = (&runs[0], &runs[1]);
    assert_eq!(video.base, 0);
    assert!(video.samples[0].1 && !video.samples[1].1);
    assert_eq!(
        length_prefixed(&video.samples[1].2),
        [frame_nal(false, 1, 300)]
    );
    assert_eq!(sound.base, 0);
    assert_eq!(sound.samples[1].2, vec![1; 200]);
    assert!(sound.samples.iter().all(|s| s.0 == 1024));
}

/// Adapted from "MP4 packets: audio stays with the key frame that follows; stale generations are
/// dropped". Sound goes into the fragment of the pictures it plays with; generations are gone.
#[test]
fn mp4_packets_audio_stays_with_the_pictures_it_belongs_to() {
    let mut p = Packager::new(
        Container::Mp4,
        Tracks {
            video: true,
            audio: true,
        },
        aac(),
    );
    let mut items = Vec::new();
    for n in 0..3 {
        for packet in interleaved(n, true, true) {
            items.extend(p.push(packet));
        }
    }
    assert!(matches!(
        items[0],
        Item::Header {
            first: true,
            compatible: false,
            ..
        }
    ));
    let out = packets(&items);
    let mut sound_seen = 0;
    let mut last_end = 0.0;
    for packet in &out {
        let (_, runs) = read_fragment(&packet.data);
        let video = runs
            .iter()
            .find(|r| r.track == 1)
            .expect("each fragment has pictures");
        let start = video.base as f64 / 90000.0;
        let end = start + video.samples.iter().map(|s| f64::from(s.0)).sum::<f64>() / 90000.0;
        assert_eq!(packet.start, video.samples[0].1);
        assert!((packet.time - start).abs() < 1e-9 && (packet.end - end).abs() < 1e-9);
        assert!(
            (start - last_end).abs() < 1e-9,
            "pictures follow without a gap"
        );
        last_end = end;
        for run in runs.iter().filter(|r| r.track == 2) {
            let at = run.base as f64 / 48000.0;
            assert!(
                at < end,
                "sound at {at} is not in a fragment that ends at {end}"
            );
            assert_eq!(run.base, sound_seen * 1024, "sound without gaps");
            sound_seen += run.samples.len() as u64;
        }
    }
    // Every key picture begins a fragment, and fragments are never longer than a quarter second
    // plus a picture.
    assert_eq!(out.iter().filter(|p| p.start).count(), 3);
    assert!(out.iter().all(|p| p.end - p.time <= 0.25 + 0.034));
}

/// Adapted from "continuous MP4: a restart with the same configuration continues the timeline".
#[test]
fn mp4_the_same_configuration_continues_a_new_size_needs_a_new_header() {
    let mut p = Packager::new(
        Container::Mp4,
        Tracks {
            video: true,
            audio: false,
        },
        aac(),
    );
    let mut items = Vec::new();
    for n in 0..3 {
        for packet in second(n, true, false, 1920, 300) {
            items.extend(p.push(packet));
        }
    }
    let headers = items
        .iter()
        .filter(|i| matches!(i, Item::Header { .. }))
        .count();
    assert_eq!(headers, 1, "equal parameter sets keep the header");
    let out = packets(&items);
    let starts: Vec<f64> = out.iter().filter(|p| p.start).map(|p| p.time).collect();
    assert_eq!(starts, [0.0, 1.0, 2.0]);
    let changed = second(3, true, false, 800, 300);
    let items = changed
        .into_iter()
        .flat_map(|packet| p.push(packet))
        .collect::<Vec<_>>();
    let header = items
        .iter()
        .position(|i| matches!(i, Item::Header { .. }))
        .unwrap();
    assert!(matches!(
        items[header],
        Item::Header {
            compatible: false,
            first: false,
            data: Some(_)
        }
    ));
    // What came before the header completes the old stream, up to the new key frame.
    let before = packets(&items[..header]);
    assert!((before.last().unwrap().end - 3.0).abs() < 1e-9);
    let after = packets(&items[header..]);
    assert!(
        after[0].start && (after[0].time - 3.0).abs() < 1e-9,
        "the timeline goes on"
    );
    assert_eq!(p.codecs(), ["avc1.64002a"]);
}

#[test]
fn time_stamps_follow_the_clock_of_capture_from_the_first_key_picture() {
    let mut p = Packager::new(
        Container::Mp4,
        Tracks {
            video: true,
            audio: true,
        },
        aac(),
    );
    let config = config(1920);
    let origin = 7_000_000_000;
    // Sound before the first key picture is dropped, pictures before it too.
    assert!(p.push(sound(1, origin - 100_000)).is_empty());
    assert!(
        p.push(picture(false, 1, origin - 50_000, &config, 50))
            .is_empty()
    );
    let first = p.push(picture(true, 2, origin, &config, 50));
    assert!(matches!(first[0], Item::Header { first: true, .. }));
    // Jittery sound stays gapless; a long gap starts a new run.
    let mut items = Vec::new();
    for k in 0..6 {
        items.extend(p.push(sound(
            3,
            origin + sound_time(k) + if k % 2 == 1 { 30_000 } else { 0 },
        )));
    }
    items.extend(p.push(sound(4, origin + sound_time(9))));
    items.extend(p.push(picture(false, 5, origin + 1_000_000, &config, 50)));
    items.extend(p.push(picture(true, 6, origin + 2_000_000, &config, 50)));
    let out = packets(&items);
    let (_, runs) = read_fragment(&out[0].data);
    let video = &runs[0];
    assert_eq!(video.base, 0);
    assert_eq!(
        video.samples.iter().map(|s| s.0).collect::<Vec<_>>(),
        [9000, 9000]
    );
    let sound: Vec<_> = runs[1..]
        .iter()
        .map(|r| (r.base, r.samples.len()))
        .collect();
    assert_eq!(sound, [(0, 6), (9 * 1024, 1)]);
}
