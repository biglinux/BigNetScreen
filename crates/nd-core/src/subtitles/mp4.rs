//! An MP4 subtitle track read through the sample table in the file's
//! header, without reading the film around it.
//!
//! Every MP4 lists where each sample of each track lies (`stco`/`co64`,
//! `stsc`, `stsz`) and when it plays (`stts`), so a track of a thousand lines
//! is a thousand small reads. A fragmented file keeps its tables in the
//! fragments instead and gives `None`, for a reader that goes through the
//! whole file.

#![cfg_attr(
    not(test),
    deny(
        clippy::arithmetic_side_effects,
        clippy::cast_possible_truncation,
        clippy::indexing_slicing,
        clippy::string_slice
    )
)]

use std::collections::HashSet;
use std::fs::File;
use std::os::unix::fs::FileExt;

use super::cues::{Cue, Lines, MAX_CUES, plain_text};

/// The largest `moov` read whole: its tables run to a few megabytes for a
/// long film.
const MAX_MOOV_BYTES: u64 = 64 << 20;
/// The largest sample read: one line with its style records.
const MAX_SAMPLE_BYTES: u32 = 64 << 10;
/// How many top-level boxes are looked through for `moov`.
const MAX_TOP_LEVEL_BOXES: usize = 64;

/// The lines of the `place`-th subtitle track, counted in the order the file
/// lists its tracks. `None` when the file is not an MP4, the track is not
/// `tx3g` text, its samples are not in the header's tables, or an edit list
/// moves them.
pub(super) fn mp4_cues(file: &File, place: u32) -> Option<Vec<Cue>> {
    let moov = moov(file)?;
    if boxes(&moov).any(|(kind, _)| kind == *b"mvex") {
        return None;
    }
    let chapters = chapter_tracks(&moov);
    let track = boxes(&moov)
        .filter(|(kind, _)| kind == b"trak")
        .filter(|(_, trak)| is_subtitle(trak) && !lists_chapters(trak, &chapters))
        .nth(usize::try_from(place).ok()?)?
        .1;
    if !plays_from_its_start(track) {
        return None;
    }
    let media = child(track, b"mdia")?;
    let timescale = media_timescale(child(media, b"mdhd")?)?;
    let table = child(child(media, b"minf")?, b"stbl")?;
    let description = child(table, b"stsd")?;
    if description.get(12..16)? != b"tx3g" {
        return None;
    }
    let durations = time_to_sample(child(table, b"stts")?)?;
    let sizes = sample_sizes(child(table, b"stsz")?)?;
    let offsets = sample_offsets(table, &sizes)?;
    if offsets.len() != sizes.len() || durations.len() < sizes.len() {
        return None;
    }
    let mut lines = Lines::default();
    let mut ticks = 0u64;
    for ((offset, size), duration) in offsets.iter().zip(&sizes).zip(&durations) {
        let start = nanoseconds(ticks, timescale)?;
        ticks = ticks.checked_add(u64::from(*duration))?;
        let end = nanoseconds(ticks, timescale)?;
        if *size > MAX_SAMPLE_BYTES {
            return None;
        }
        let mut sample = vec![0; usize::try_from(*size).ok()?];
        file.read_exact_at(&mut sample, *offset).ok()?;
        let length = usize::from(u16::from_be_bytes([*sample.first()?, *sample.get(1)?]));
        let text = sample.get(2..length.checked_add(2)?)?;
        lines.push(Cue {
            start,
            end: Some(end),
            text: plain_text(&String::from_utf8_lossy(text)),
        })?;
    }
    Some(lines.into_cues())
}

/// The `moov` box's contents, found among the top-level boxes by their
/// headers alone.
fn moov(file: &File) -> Option<Vec<u8>> {
    let length = file.metadata().ok()?.len();
    let mut at = 0u64;
    let mut ftyp = false;
    for _ in 0..MAX_TOP_LEVEL_BOXES {
        let mut header = [0; 16];
        let read = file.read_at(&mut header, at).ok()?;
        let (kind, body, size) = box_header(header.get(..read)?, length.checked_sub(at)?)?;
        match &kind {
            b"ftyp" => ftyp = true,
            b"moov" if ftyp => {
                let body_length = size.checked_sub(body)?;
                if body_length > MAX_MOOV_BYTES {
                    return None;
                }
                let mut moov = vec![0; usize::try_from(body_length).ok()?];
                file.read_exact_at(&mut moov, at.checked_add(body)?).ok()?;
                return Some(moov);
            }
            _ if !ftyp => return None,
            _ => {}
        }
        at = at.checked_add(size)?;
    }
    None
}

/// A box's type, header length and whole size, from its first bytes;
/// `remaining` is what is left of its container, where a size of 0 runs.
fn box_header(header: &[u8], remaining: u64) -> Option<([u8; 4], u64, u64)> {
    let size = u32::from_be_bytes(header.get(..4)?.try_into().ok()?);
    let kind: [u8; 4] = header.get(4..8)?.try_into().ok()?;
    let (body, size) = match size {
        0 => (8, remaining),
        1 => (16, u64::from_be_bytes(header.get(8..16)?.try_into().ok()?)),
        size => (8, u64::from(size)),
    };
    (size >= body && size <= remaining).then_some((kind, body, size))
}

/// The boxes inside a box's contents, stopping at the first that does not fit.
fn boxes(data: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    let mut rest = data;
    std::iter::from_fn(move || {
        let (kind, body, size) = box_header(rest, rest.len() as u64)?;
        let contents = rest.get(usize::try_from(body).ok()?..usize::try_from(size).ok()?)?;
        rest = rest.get(usize::try_from(size).ok()?..)?;
        Some((kind, contents))
    })
}

fn child<'a>(data: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    boxes(data)
        .find(|(found, _)| found == kind)
        .map(|(_, contents)| contents)
}

/// Whether a track's handler is one of subtitles: `sbtl` (3GPP timed text),
/// `text` (QuickTime), `subt` (MPEG-4 Part 30), `subp` (DVD pictures) or
/// `clcp` (closed captions), all of which the demuxer counts.
fn is_subtitle(trak: &[u8]) -> bool {
    child(trak, b"mdia")
        .and_then(|media| child(media, b"hdlr"))
        .and_then(|handler| handler.get(8..12))
        .is_some_and(|kind| matches!(kind, b"sbtl" | b"text" | b"subt" | b"subp" | b"clcp"))
}

/// The ids of the tracks that others name as their chapter list
/// (`tref`/`chap`): QuickTime text tracks players show as chapters, not as
/// subtitles.
fn chapter_tracks(moov: &[u8]) -> HashSet<[u8; 4]> {
    boxes(moov)
        .filter(|(kind, _)| kind == b"trak")
        .filter_map(|(_, trak)| child(child(trak, b"tref")?, b"chap"))
        .flat_map(|chapters| chapters.as_chunks::<4>().0)
        .copied()
        .collect()
}

fn lists_chapters(trak: &[u8], chapters: &HashSet<[u8; 4]>) -> bool {
    child(trak, b"tkhd")
        .and_then(|header| match header.first()? {
            0 => word(header, 12),
            1 => word(header, 20),
            _ => None,
        })
        .is_some_and(|id| chapters.contains(&id.to_be_bytes()))
}

/// Whether a track has no edit list (`edts`/`elst`), or one that plays it whole
/// from its first sample.
fn plays_from_its_start(trak: &[u8]) -> bool {
    let Some(edits) = child(trak, b"edts").and_then(|edits| child(edits, b"elst")) else {
        return true;
    };
    let media_time = match edits.first() {
        Some(0) => word(edits, 12).map(u64::from),
        Some(1) => word(edits, 16)
            .zip(word(edits, 20))
            .map(|(high, low)| u64::from(high) << 32 | u64::from(low)),
        _ => None,
    };
    word(edits, 4) == Some(1) && media_time == Some(0)
}

/// Ticks a second, from `mdhd` of version 0 or 1.
fn media_timescale(header: &[u8]) -> Option<u32> {
    let at: usize = match *header.first()? {
        0 => 12,
        1 => 20,
        _ => return None,
    };
    let timescale = u32::from_be_bytes(header.get(at..at.checked_add(4)?)?.try_into().ok()?);
    (timescale > 0).then_some(timescale)
}

fn nanoseconds(ticks: u64, timescale: u32) -> Option<u64> {
    let nanoseconds = u128::from(ticks)
        .checked_mul(1_000_000_000)?
        .checked_div(u128::from(timescale))?;
    u64::try_from(nanoseconds).ok()
}

/// The big-endian `u32` at `at`.
fn word(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        data.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

/// Each sample's duration in ticks, from `stts`.
fn time_to_sample(stts: &[u8]) -> Option<Vec<u32>> {
    let entries = word(stts, 4)?;
    let mut durations = Vec::new();
    for entry in 0..usize::try_from(entries).ok()? {
        let at = entry.checked_mul(8)?.checked_add(8)?;
        let (count, delta) = (word(stts, at)?, word(stts, at.checked_add(4)?)?);
        let total = durations.len().checked_add(usize::try_from(count).ok()?)?;
        if total > MAX_CUES {
            return None;
        }
        durations.resize(total, delta);
    }
    Some(durations)
}

/// Each sample's size in bytes, from `stsz`.
fn sample_sizes(stsz: &[u8]) -> Option<Vec<u32>> {
    let (fixed, count) = (word(stsz, 4)?, usize::try_from(word(stsz, 8)?).ok()?);
    if count > MAX_CUES {
        return None;
    }
    if fixed != 0 {
        return Some(vec![fixed; count]);
    }
    (0..count)
        .map(|sample| word(stsz, sample.checked_mul(4)?.checked_add(12)?))
        .collect()
}

/// Each sample's place in the file, from its chunk's offset (`stco` or
/// `co64`), the samples per chunk (`stsc`) and the sizes before it.
fn sample_offsets(table: &[u8], sizes: &[u32]) -> Option<Vec<u64>> {
    let chunks: Vec<u64> = match (child(table, b"stco"), child(table, b"co64")) {
        (Some(stco), _) => (0..usize::try_from(word(stco, 4)?).ok()?)
            .map(|chunk| word(stco, chunk.checked_mul(4)?.checked_add(8)?).map(u64::from))
            .collect::<Option<_>>()?,
        (None, Some(co64)) => (0..usize::try_from(word(co64, 4)?).ok()?)
            .map(|chunk| {
                let at = chunk.checked_mul(8)?.checked_add(8)?;
                Some(u64::from_be_bytes(
                    co64.get(at..at.checked_add(8)?)?.try_into().ok()?,
                ))
            })
            .collect::<Option<_>>()?,
        (None, None) => return None,
    };
    let stsc = child(table, b"stsc")?;
    let runs: Vec<(u32, u32)> = (0..usize::try_from(word(stsc, 4)?).ok()?)
        .map(|run| {
            let at = run.checked_mul(12)?.checked_add(8)?;
            Some((word(stsc, at)?, word(stsc, at.checked_add(4)?)?))
        })
        .collect::<Option<_>>()?;
    // Runs start at chunk 1, in order, each with samples: anything else
    // would not be walked once.
    if runs.first().map(|(first, _)| *first) != Some(1)
        || runs
            .array_windows::<2>()
            .any(|[(first, _), (next, _)]| first >= next)
        || runs.iter().any(|(_, samples)| *samples == 0)
    {
        return None;
    }
    let mut offsets = Vec::with_capacity(sizes.len());
    let mut sizes = sizes.iter();
    let mut run: usize = 0;
    for (index, chunk_offset) in chunks.iter().enumerate() {
        let chunk = u32::try_from(index.checked_add(1)?).ok()?;
        while runs
            .get(run.checked_add(1)?)
            .is_some_and(|(first, _)| *first <= chunk)
        {
            run = run.checked_add(1)?;
        }
        let per_chunk = runs.get(run)?.1;
        let mut offset = *chunk_offset;
        for _ in 0..per_chunk {
            let Some(size) = sizes.next() else {
                return Some(offsets);
            };
            offsets.push(offset);
            offset = offset.checked_add(u64::from(*size))?;
        }
    }
    Some(offsets)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full_box(kind: &[u8; 4], entries: &[&[u32]]) -> Vec<u8> {
        let mut body = vec![0, 0, 0, 0];
        body.extend(u32::try_from(entries.len()).unwrap().to_be_bytes());
        for entry in entries {
            for word in *entry {
                body.extend(word.to_be_bytes());
            }
        }
        let size = body.len().checked_add(8).unwrap();
        let mut whole = u32::try_from(size).unwrap().to_be_bytes().to_vec();
        whole.extend(kind);
        whole.extend(body);
        whole
    }

    fn a_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let size = u32::try_from(body.len().checked_add(8).unwrap()).unwrap();
        [&size.to_be_bytes(), kind.as_slice(), body].concat()
    }

    /// A track with that id in its `tkhd`, and the boxes after it (ISO/IEC
    /// 14496-12, 8.3.2).
    fn track(id: u8, rest: &[u8]) -> Vec<u8> {
        let mut header = [0; 84];
        header[15] = id;
        a_box(b"trak", &[&a_box(b"tkhd", &header), rest].concat())
    }

    /// QuickTime File Format, "Track reference atoms": `chap` names the track
    /// with the chapter titles.
    #[test]
    fn chapter_track_is_no_subtitle() {
        let film = a_box(b"tref", &a_box(b"chap", &[0, 0, 0, 2]));
        let moov = [track(1, &film), track(2, &[]), track(3, &[])].concat();
        let named = chapter_tracks(&moov);
        let chapters: Vec<bool> = boxes(&moov)
            .map(|(_, trak)| lists_chapters(trak, &named))
            .collect();
        assert_eq!(chapters, [false, true, false]);
    }

    /// ISO/IEC 14496-12, 8.6.6: a media time of -1 delays the track.
    #[test]
    fn demuxer_reads_edited_track() {
        let plays =
            |entries: &[&[u32]]| plays_from_its_start(&a_box(b"edts", &full_box(b"elst", entries)));
        assert!(plays_from_its_start(&[]));
        assert!(plays(&[&[6000, 0, 0x1_0000]]));
        assert!(!plays(&[&[6000, 500, 0x1_0000]]));
        assert!(!plays(&[&[3000, u32::MAX, 0x1_0000], &[6000, 0, 0x1_0000]]));
    }

    /// Three chunks at 100, 200 and 300; two samples in the first, one in
    /// each after (ISO/IEC 14496-12, 8.7.4 and 8.7.5).
    #[test]
    fn sample_offsets_follow_the_chunk_runs() {
        let stco = full_box(b"stco", &[&[100], &[200], &[300]]);
        let sizes = [10, 20, 30, 40];
        let table = |runs: &[&[u32]]| [stco.clone(), full_box(b"stsc", runs)].concat();
        assert_eq!(
            sample_offsets(&table(&[&[1, 2, 1], &[2, 1, 1]]), &sizes),
            Some(vec![100, 110, 200, 300])
        );
        for refused in [
            &[&[2, 1, 1][..]][..],
            &[&[1, 1, 1], &[1, 2, 1]],
            &[&[1, 0, 1]],
        ] {
            assert_eq!(sample_offsets(&table(refused), &sizes), None, "{refused:?}");
        }
    }
    fn words(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|word| word.to_be_bytes()).collect()
    }

    /// An MP4 of one text track with one line, "line", from 0 to 1 s.
    struct Film {
        brand: &'static [u8; 4],
        after_tracks: &'static [u8; 4],
        text: &'static [u8; 4],
        /// Entries of `stts`, `stsz` and `stco`.
        durations: Vec<[u32; 2]>,
        sizes: Vec<u32>,
        chunks: usize,
        /// Where an edit list starts the track, in its own ticks.
        media_time: Option<u32>,
        /// Another track names it as its chapter list.
        chapters: bool,
    }

    impl Default for Film {
        fn default() -> Self {
            Self {
                brand: b"ftyp",
                after_tracks: b"free",
                text: b"tx3g",
                durations: vec![[1, 1000]],
                sizes: vec![6],
                chunks: 1,
                media_time: None,
                chapters: false,
            }
        }
    }

    impl Film {
        fn moov(&self, sample_at: u32) -> Vec<u8> {
            let durations: Vec<&[u32]> = self.durations.iter().map(|run| &run[..]).collect();
            let stsz = [
                words(&[0, 0, u32::try_from(self.sizes.len()).expect("few samples")]),
                words(&self.sizes),
            ];
            let mut stsd = words(&[0, 1, 16]);
            stsd.extend(self.text);
            let table = [
                a_box(b"stsd", &stsd),
                full_box(b"stts", &durations),
                a_box(b"stsz", &stsz.concat()),
                full_box(b"stco", &vec![&[sample_at][..]; self.chunks]),
                full_box(b"stsc", &[&[1, 1, 1]]),
            ];
            let media = [
                a_box(b"mdhd", &words(&[0, 0, 0, 1000, 1000, 0])),
                a_box(b"hdlr", &[&words(&[0, 0])[..], b"sbtl"].concat()),
                a_box(b"minf", &a_box(b"stbl", &table.concat())),
            ];
            let edits = self.media_time.map(|media_time| {
                a_box(
                    b"edts",
                    &full_box(b"elst", &[&[1000, media_time, 0x1_0000]]),
                )
            });
            let text = [edits.unwrap_or_default(), a_box(b"mdia", &media.concat())];
            let film = a_box(b"tref", &a_box(b"chap", &words(&[1])));
            let body = [
                track(1, &text.concat()),
                track(2, if self.chapters { &film } else { &[] }),
                a_box(self.after_tracks, &[]),
            ];
            a_box(b"moov", &body.concat())
        }

        fn lines(&self) -> Option<Vec<Cue>> {
            let head = a_box(self.brand, b"isom");
            // Past the header of `mdat`, eight bytes.
            let sample_at: usize = [head.len(), self.moov(0).len(), 8].iter().sum();
            let sample_at = u32::try_from(sample_at).expect("a small film");
            let sample = a_box(b"mdat", b"\0\x04line");
            let film = [head, self.moov(sample_at), sample].concat();
            let path = std::env::temp_dir().join(format!("nd-mp4-{}", std::process::id()));
            std::fs::write(&path, film).expect("the film is written");
            let file = File::options().read(true).write(true).open(&path);
            let file = file.expect("it opens");
            file.set_len(MAX_SAMPLE_BYTES.checked_mul(2).expect("a size").into())
                .expect("it grows");
            let lines = mp4_cues(&file, 0);
            std::fs::remove_file(&path).expect("it goes");
            lines
        }
    }

    #[test]
    fn unreadable_text_track_refused() {
        let expected = Cue {
            start: 0,
            end: Some(1_000_000_000),
            text: "line".into(),
        };
        let whole = Film {
            media_time: Some(0),
            ..Film::default()
        };
        assert_eq!(whole.lines(), Some(vec![expected]));
        assert_eq!(Film::default().lines(), whole.lines());
        type Change = (&'static str, fn(&mut Film));
        let refused: [Change; 8] = [
            ("not an MP4", |film| film.brand = b"free"),
            ("fragmented", |film| film.after_tracks = b"mvex"),
            ("WebVTT", |film| film.text = b"wvtt"),
            ("cut by an edit list", |film| film.media_time = Some(500)),
            ("chapter titles", |film| film.chapters = true),
            ("a line without a time", |film| film.durations = vec![]),
            ("a line without a place", |film| film.chunks = 0),
            ("a line too long", |film| {
                film.sizes = vec![MAX_SAMPLE_BYTES + 1]
            }),
        ];
        for (why, change) in refused {
            let mut film = Film::default();
            change(&mut film);
            assert_eq!(film.lines(), None, "{why}");
        }
    }

    /// Read whole, it would fill the memory.
    #[test]
    fn oversized_header_is_refused() {
        let path = std::env::temp_dir().join(format!("nd-moov-{}", std::process::id()));
        for (length, taken) in [(MAX_MOOV_BYTES, true), (MAX_MOOV_BYTES + 1, false)] {
            let size = u32::try_from(length + 8).unwrap().to_be_bytes();
            let ftyp = a_box(b"ftyp", b"isom");
            std::fs::write(&path, [&ftyp[..], &size, b"moov"].concat()).unwrap();
            let file = File::options().read(true).write(true).open(&path).unwrap();
            let start = u64::try_from(ftyp.len()).unwrap();
            file.set_len(start + 8 + length).unwrap();
            assert_eq!(moov(&file).is_some(), taken, "{length}");
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn oversized_tables_refused() {
        let most = u32::try_from(MAX_CUES).unwrap();
        assert!(sample_sizes(&words(&[0, 1, most])).is_some());
        assert_eq!(sample_sizes(&words(&[0, 1, most + 1])), None);
        assert!(time_to_sample(&words(&[0, 1, most, 1])).is_some());
        assert_eq!(time_to_sample(&words(&[0, 1, most + 1, 1])), None);
        assert_eq!(box_header(&words(&[7, 0]), 100), None, "under its header");
        assert_eq!(
            box_header(&words(&[101, 0]), 100),
            None,
            "past its container"
        );
    }
}
