//! What Media Foundation leaves out of MP4 and MOV files: the edit list, which says where a track
//! begins. Without it, films with B pictures are shown about 80 ms after their sound, and tracks
//! that begin later are out of step.

use std::io::{self, Read, Seek, SeekFrom};

/// What has to be added to the times of a track, in steps of 100 ns.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Shifts {
    pub sound: i64,
    pub picture: i64,
}

/// More boxes than this in one place are not a real file.
const MAX_BOXES: usize = 4096;

struct Mp4Box {
    kind: [u8; 4],
    start: u64,
    end: u64,
}

pub(super) fn is_mp4(begin: &[u8; 12]) -> bool {
    let kinds = [
        b"ftyp", b"moov", b"mdat", b"wide", b"free", b"skip", b"pnot",
    ];
    kinds.iter().any(|kind| begin[4..8] == **kind)
}

/// Zero for everything that is missing or damaged.
pub(super) fn shifts(file: &mut (impl Read + Seek)) -> Shifts {
    read(file).unwrap_or_default()
}

fn read<F: Read + Seek>(file: &mut F) -> io::Result<Shifts> {
    let length = file.seek(SeekFrom::End(0))?;
    let mut shifts = (None, None);
    let Some(moov) = child(file, 0, length, b"moov")? else {
        return Ok(Shifts::default());
    };
    let inside = children(file, moov.start, moov.end)?;
    let Some(header) = inside.iter().find(|b| b.kind == *b"mvhd") else {
        return Ok(Shifts::default());
    };
    let movie_scale = timescale(file, header)?;
    for track in inside.iter().filter(|b| b.kind == *b"trak") {
        let Some((kind, shift)) = track_shift(file, track, movie_scale)? else {
            continue;
        };
        // Only the first track of each kind is played.
        match &kind {
            b"soun" => shifts.0.get_or_insert(shift),
            b"vide" => shifts.1.get_or_insert(shift),
            _ => continue,
        };
    }
    Ok(Shifts {
        sound: shifts.0.unwrap_or(0),
        picture: shifts.1.unwrap_or(0),
    })
}

fn track_shift<F: Read + Seek>(
    file: &mut F,
    track: &Mp4Box,
    movie_scale: u32,
) -> io::Result<Option<([u8; 4], i64)>> {
    let Some(media) = child(file, track.start, track.end, b"mdia")? else {
        return Ok(None);
    };
    let (header, handler) = (
        child(file, media.start, media.end, b"mdhd")?,
        child(file, media.start, media.end, b"hdlr")?,
    );
    let (Some(header), Some(handler)) = (header, handler) else {
        return Ok(None);
    };
    let media_scale = timescale(file, &header)?;
    let [_, _, _, _, _, _, _, _, kind @ ..] = bytes::<12>(file, handler.start)?;

    let list = match child(file, track.start, track.end, b"edts")? {
        Some(edits) => child(file, edits.start, edits.end, b"elst")?,
        None => None,
    };
    let Some(list) = list else {
        return Ok(Some((kind, 0)));
    };
    let [version, _, _, _, count @ ..] = bytes::<8>(file, list.start)?;
    let mut shift = 0;
    for _ in 0..u32::from_be_bytes(count).min(16) {
        let (length, from) = if version == 1 {
            let [length, from] = [bytes::<8>(file, None)?, bytes::<8>(file, None)?];
            (u64::from_be_bytes(length), i64::from_be_bytes(from))
        } else {
            let [length, from] = [bytes::<4>(file, None)?, bytes::<4>(file, None)?];
            let from = i32::from_be_bytes(from);
            (u64::from(u32::from_be_bytes(length)), i64::from(from))
        };
        bytes::<4>(file, None)?; // The speed.
        if from >= 0 {
            // Later edits cut pieces out in the middle, which is not supported.
            return Ok(Some((kind, shift - ticks(from, media_scale))));
        }
        // An empty edit: the track begins later.
        shift += ticks(i64::try_from(length).unwrap_or(0), movie_scale);
    }
    Ok(Some((kind, 0)))
}

fn ticks(time: i64, scale: u32) -> i64 {
    let ticks = i128::from(time) * 10_000_000 / i128::from(scale.max(1));
    i64::try_from(ticks).unwrap_or(0)
}

/// At the same place in the headers of movies and tracks.
fn timescale<F: Read + Seek>(file: &mut F, header: &Mp4Box) -> io::Result<u32> {
    let [version] = bytes::<1>(file, header.start)?;
    let at = if version == 1 { 20 } else { 12 };
    Ok(u32::from_be_bytes(bytes(file, header.start + at)?))
}

fn child<F: Read + Seek>(
    file: &mut F,
    start: u64,
    end: u64,
    kind: &[u8; 4],
) -> io::Result<Option<Mp4Box>> {
    let found = children(file, start, end)?;
    Ok(found.into_iter().find(|b| b.kind == *kind))
}

fn children<F: Read + Seek>(file: &mut F, start: u64, end: u64) -> io::Result<Vec<Mp4Box>> {
    let (mut found, mut at) = (Vec::new(), start);
    while at + 8 <= end && found.len() < MAX_BOXES {
        let [a, b, c, d, kind @ ..] = bytes::<8>(file, at)?;
        let (header, size) = match u32::from_be_bytes([a, b, c, d]) {
            0 => (8, end - at),
            1 => (16, u64::from_be_bytes(bytes(file, None)?)),
            size => (8, u64::from(size)),
        };
        if size < header {
            break;
        }
        let next = at.saturating_add(size).min(end);
        found.push(Mp4Box {
            kind,
            start: at + header,
            end: next,
        });
        at = next;
    }
    Ok(found)
}

/// From this place, or from where the last call ended.
fn bytes<const N: usize>(
    file: &mut (impl Read + Seek),
    at: impl Into<Option<u64>>,
) -> io::Result<[u8; N]> {
    if let Some(at) = at.into() {
        file.seek(SeekFrom::Start(at))?;
    }
    let mut bytes = [0; N];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let size = (body.len() as u32 + 8).to_be_bytes();
        [&size, &kind[..], body].concat()
    }

    fn header(kind: &[u8; 4], scale: u32) -> Vec<u8> {
        mp4_box(kind, &[&[0; 12][..], &scale.to_be_bytes()].concat())
    }

    /// Edits with length and beginning.
    fn track(kind: &[u8; 4], scale: u32, edits: &[(u32, i32)]) -> Vec<u8> {
        let mut list = Vec::from([0; 4]);
        list.extend((edits.len() as u32).to_be_bytes());
        for (length, from) in edits {
            list.extend(length.to_be_bytes());
            list.extend(from.to_be_bytes());
            list.extend([0, 1, 0, 0]);
        }
        let edits = mp4_box(b"edts", &mp4_box(b"elst", &list));
        let handler = mp4_box(b"hdlr", &[&[0; 8][..], kind, &[0; 12]].concat());
        let media = mp4_box(b"mdia", &[header(b"mdhd", scale), handler].concat());
        mp4_box(b"trak", &[edits, media].concat())
    }

    fn movie(tracks: &[Vec<u8>]) -> Vec<u8> {
        let mut inside = header(b"mvhd", 1000);
        tracks.iter().for_each(|track| inside.extend(track));
        let data = mp4_box(b"mdat", &[7; 100]);
        [mp4_box(b"ftyp", b"isom"), data, mp4_box(b"moov", &inside)].concat()
    }

    #[test]
    fn reads_where_the_tracks_begin() {
        let file = movie(&[
            track(b"vide", 15_360, &[(6000, 1024)]),
            track(b"soun", 48_000, &[(500, -1), (6000, 1024)]),
            track(b"soun", 48_000, &[(9000, -1), (6000, 0)]),
        ]);
        let begin: [u8; 12] = file[..12].try_into().unwrap();
        assert!(is_mp4(&begin));
        let found = shifts(&mut Cursor::new(&file));
        assert_eq!(found.picture, -666_666);
        assert_eq!(found.sound, 5_000_000 - 213_333);
    }

    #[test]
    fn damaged_files_shift_nothing_and_do_not_panic() {
        let file = movie(&[track(b"vide", 15_360, &[(6000, 1024)])]);
        for length in 0..file.len() {
            shifts(&mut Cursor::new(&file[..length]));
            let mut bad = file.clone();
            bad[length] ^= 0xff;
            shifts(&mut Cursor::new(&bad));
        }
        assert_eq!(shifts(&mut Cursor::new(&[0; 64])), Shifts::default());
    }
}
