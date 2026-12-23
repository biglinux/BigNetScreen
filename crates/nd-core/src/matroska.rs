//! What a Matroska file's headers and index say, read without reading the
//! film: where its picture's key frames are, and its subtitle lines.
//!
//! mkvmerge and FFmpeg list every video key frame in the Cues, and every
//! subtitle block with its place in the cluster (`CueRelativePosition`), so
//! a track of a thousand lines is a thousand small reads of a file of
//! gigabytes. A file whose Cues do not list what is asked gives `None`.

#![deny(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::indexing_slicing
)]

use std::collections::BTreeMap;
use std::fs::File;
use std::os::unix::fs::FileExt;

use crate::subtitles::cues::{Cue, Lines, MAX_CUES, MAX_LINE_BYTES, ass_text, plain_text};

const EBML: u32 = 0x1A45_DFA3;
const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114D_9B74;
const SEEK: u32 = 0x4DBB;
const SEEK_ID: u32 = 0x53AB;
const SEEK_POSITION: u32 = 0x53AC;
const INFO: u32 = 0x1549_A966;
const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
const DURATION: u32 = 0x4489;
const TRACKS: u32 = 0x1654_AE6B;
const TRACK_ENTRY: u32 = 0xAE;
const TRACK_NUMBER: u32 = 0xD7;
const TRACK_TYPE: u32 = 0x83;
const CODEC_ID: u32 = 0x86;
const CONTENT_ENCODINGS: u32 = 0x6D80;
const CONTENT_ENCODING: u32 = 0x6240;
const CONTENT_ENCODING_TYPE: u32 = 0x5033;
const CONTENT_COMPRESSION: u32 = 0x5034;
const CONTENT_COMP_ALGO: u32 = 0x4254;
const CONTENT_COMP_SETTINGS: u32 = 0x4255;
const CUES: u32 = 0x1C53_BB6B;
const CUE_POINT: u32 = 0xBB;
const CUE_TRACK_POSITIONS: u32 = 0xB7;
const CUE_TRACK: u32 = 0xF7;
const CUE_CLUSTER_POSITION: u32 = 0xF1;
const CUE_RELATIVE_POSITION: u32 = 0xF0;
const CUE_DURATION: u32 = 0xB2;
const CLUSTER_TIMESTAMP: u32 = 0xE7;
const CRC_32: u32 = 0xBF;
const VOID: u32 = 0xEC;
const SIMPLE_BLOCK: u32 = 0xA3;
const BLOCK_GROUP: u32 = 0xA0;
const BLOCK: u32 = 0xA1;
const BLOCK_DURATION: u32 = 0x9B;

const SUBTITLE_TRACK: u64 = 0x11;
const VIDEO_TRACK: u64 = 0x01;
const CUE_TIME: u32 = 0xB3;
/// The largest Tracks, SeekHead or Info element read whole.
const MAX_HEADER_BYTES: u64 = 1 << 20;
/// The largest Cues element read whole: a few hundred kilobytes for a film
/// with a dozen indexed tracks.
const MAX_CUES_BYTES: u64 = 16 << 20;
/// The largest block read: a line with its ASS fields and header.
const MAX_BLOCK_BYTES: u64 = 64 << 10;
/// How far into the segment the elements before the first cluster are
/// looked for.
const MAX_LEADING_ELEMENTS: usize = 64;
/// The most key frames kept, once thinned: hours of film at one a second.
const MAX_KEYFRAMES: usize = 20_000;

/// What a malformed or unexpected file gives: no lines through the index.
type Found<T> = Option<T>;

/// The lines of the `place`-th subtitle track, counted in the order the file
/// lists its tracks. `None` when the file is not Matroska, the track is not
/// text, or the Cues do not lead to its blocks.
pub(crate) fn subtitle_cues(file: &File, place: u32) -> Found<Vec<Cue>> {
    let reader = Reader { file };
    let (segment, leading) = reader.segment()?;
    let tracks = reader.whole(leading.get(&TRACKS)?, MAX_HEADER_BYTES)?;
    let track = subtitle_track(&tracks, place)?;
    let scale = match leading.get(&INFO) {
        Some(info) => {
            let info = reader.whole(info, MAX_HEADER_BYTES)?;
            children(&info)
                .find(|(id, _)| *id == TIMESTAMP_SCALE)
                .map_or(Some(1_000_000), |(_, value)| uint(value))?
        }
        None => 1_000_000,
    };
    let cues = reader.whole(leading.get(&CUES)?, MAX_CUES_BYTES)?;
    let positions = block_positions(&cues, track.number)?;
    let mut clusters = BTreeMap::new();
    let mut lines = Lines::default();
    for (cluster, relative, cue_duration) in positions {
        let cluster_at = segment.start.checked_add(cluster)?;
        let (data_start, timestamp) = match clusters.get(&cluster_at) {
            Some(found) => *found,
            None => {
                let found = reader.cluster(cluster_at)?;
                clusters.insert(cluster_at, found);
                found
            }
        };
        let block_at = data_start.checked_add(relative)?;
        let block = reader.block(block_at)?;
        if block.track != track.number {
            return None;
        }
        let ticks = timestamp.checked_add_signed(i64::from(block.offset))?;
        let start = ticks.checked_mul(scale)?;
        let duration = block.duration.or(cue_duration);
        let end = duration.and_then(|ticks| start.checked_add(ticks.checked_mul(scale)?));
        let payload = track.decode(block.payload)?;
        let text = String::from_utf8_lossy(&payload);
        let text = match track.codec {
            Codec::Utf8 => plain_text(&text),
            Codec::Ass => plain_text(&ass_text(&text)),
        };
        lines.push(Cue { start, end, text })?;
    }
    Some(lines.into_cues())
}

/// The times, in nanoseconds, of the first video track's key frames the
/// Cues list, each at least `min_gap` after the one before, and the film's
/// duration. `None` when the file is not Matroska, or its Cues list none or
/// list them out of order.
pub(crate) fn video_keyframes(file: &File, min_gap: u64) -> Found<(Vec<u64>, u64)> {
    let reader = Reader { file };
    let (_, leading) = reader.segment()?;
    let tracks = reader.whole(leading.get(&TRACKS)?, MAX_HEADER_BYTES)?;
    let video = children(&tracks)
        .filter(|(id, _)| *id == TRACK_ENTRY)
        .find(|(_, entry)| {
            children(entry)
                .find(|(id, _)| *id == TRACK_TYPE)
                .and_then(|(_, value)| uint(value))
                == Some(VIDEO_TRACK)
        })?
        .1;
    let number = children(video)
        .find(|(id, _)| *id == TRACK_NUMBER)
        .and_then(|(_, value)| uint(value))?;
    let info = reader.whole(leading.get(&INFO)?, MAX_HEADER_BYTES)?;
    let scale = children(&info)
        .find(|(id, _)| *id == TIMESTAMP_SCALE)
        .map_or(Some(1_000_000), |(_, value)| uint(value))?;
    let ticks = children(&info)
        .find(|(id, _)| *id == DURATION)
        .and_then(|(_, value)| float(value))?;
    let duration = ticks * scale as f64;
    if !(duration.is_finite() && duration > 0.0 && duration < 1e18) {
        return None;
    }
    let cues = reader.whole(leading.get(&CUES)?, MAX_CUES_BYTES)?;
    let mut times: Vec<u64> = Vec::new();
    for (id, point) in children(&cues) {
        if id != CUE_POINT {
            continue;
        }
        let listed = children(point)
            .filter(|(id, _)| *id == CUE_TRACK_POSITIONS)
            .any(|(_, position)| {
                children(position)
                    .find(|(id, _)| *id == CUE_TRACK)
                    .and_then(|(_, value)| uint(value))
                    == Some(number)
            });
        if !listed {
            continue;
        }
        let time = children(point)
            .find(|(id, _)| *id == CUE_TIME)
            .and_then(|(_, value)| uint(value))?;
        let time = time.checked_mul(scale)?;
        match times.last() {
            // Cues out of order are not ones to cut a film by.
            Some(&last) if time < last => return None,
            Some(&last) if time < last.saturating_add(min_gap) => continue,
            _ => times.push(time),
        }
        if times.len() > MAX_KEYFRAMES {
            return None;
        }
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "finite, positive and under 1e18, checked above"
    )]
    let duration = duration as u64;
    (!times.is_empty()).then_some((times, duration))
}

/// Where an element's data lies in the file.
#[derive(Clone, Copy, Debug)]
struct Span {
    start: u64,
    end: u64,
}

struct Reader<'a> {
    file: &'a File,
}

impl Reader<'_> {
    /// Up to `length` bytes at `at`, fewer at the end of the file.
    fn bytes(&self, at: u64, length: u64) -> Found<Vec<u8>> {
        let mut buffer = vec![0; usize::try_from(length).ok()?];
        let mut filled = 0;
        while filled < buffer.len() {
            let read = self
                .file
                .read_at(buffer.get_mut(filled..)?, at.checked_add(filled as u64)?)
                .ok()?;
            if read == 0 {
                break;
            }
            filled = filled.checked_add(read)?;
        }
        buffer.truncate(filled);
        Some(buffer)
    }

    /// The element whose header starts at `at`: its id and data span. An
    /// unknown size runs to the end of the file.
    fn element(&self, at: u64) -> Found<(u32, Span)> {
        let header = self.bytes(at, 12)?;
        let (id, id_length) = element_id(&header)?;
        let (size, size_length) = vint(header.get(id_length..)?)?;
        let start = at
            .checked_add(u64::try_from(id_length).ok()?)?
            .checked_add(u64::try_from(size_length).ok()?)?;
        let end = match size {
            Some(size) => start.checked_add(size)?,
            None => self.file.metadata().ok()?.len(),
        };
        Some((id, Span { start, end }))
    }

    /// The data of `span`, refused past `limit` bytes.
    fn whole(&self, span: &Span, limit: u64) -> Found<Vec<u8>> {
        let length = span.end.checked_sub(span.start)?;
        if length > limit {
            return None;
        }
        let data = self.bytes(span.start, length)?;
        (data.len() as u64 == length).then_some(data)
    }

    /// Where the data of the file's segment lies, and its leading elements.
    fn segment(&self) -> Found<(Span, BTreeMap<u32, Span>)> {
        let (id, header) = self.element(0)?;
        if id != EBML {
            return None;
        }
        let (id, segment) = self.element(header.end)?;
        if id != SEGMENT {
            return None;
        }
        Some((segment, self.leading_elements(segment.start)?))
    }

    /// The segment's elements that come before its clusters, by id, with the
    /// Cues the SeekHead points to wherever they are.
    fn leading_elements(&self, segment: u64) -> Found<BTreeMap<u32, Span>> {
        let mut found = BTreeMap::new();
        let mut at = segment;
        for _ in 0..MAX_LEADING_ELEMENTS {
            let Some((id, span)) = self.element(at) else {
                break;
            };
            if id == 0x1F43_B675 {
                break;
            }
            if id == SEEK_HEAD {
                let seeks = self.whole(&span, MAX_HEADER_BYTES)?;
                for (seek_id, seek) in children(&seeks) {
                    if seek_id != SEEK {
                        continue;
                    }
                    let target = children(seek)
                        .find(|(id, _)| *id == SEEK_ID)
                        .and_then(|(_, value)| element_id(value).map(|(id, _)| id));
                    let position = children(seek)
                        .find(|(id, _)| *id == SEEK_POSITION)
                        .and_then(|(_, value)| uint(value));
                    if let (Some(target), Some(position)) = (target, position)
                        && let Some((id, span)) = segment
                            .checked_add(position)
                            .and_then(|at| self.element(at))
                        && id == target
                    {
                        found.entry(id).or_insert(span);
                    }
                }
            }
            found.entry(id).or_insert(span);
            at = span.end;
        }
        Some(found)
    }

    /// Where a cluster's data starts, and the timestamp its blocks count
    /// from: its first child.
    fn cluster(&self, cluster: u64) -> Found<(u64, u64)> {
        let (_, span) = self.element(cluster)?;
        let mut at = span.start;
        // FFmpeg opens each cluster with a CRC-32, and padding may come first.
        for _ in 0..MAX_LEADING_ELEMENTS {
            if at >= span.end {
                return None;
            }
            let (id, child) = self.element(at)?;
            match id {
                CLUSTER_TIMESTAMP => return Some((span.start, uint(&self.whole(&child, 8)?)?)),
                CRC_32 | VOID => at = child.end,
                _ => return None,
            }
        }
        None
    }

    /// The SimpleBlock or BlockGroup at `at`.
    fn block(&self, at: u64) -> Found<Block> {
        let (id, span) = self.element(at)?;
        let data = self.whole(&span, MAX_BLOCK_BYTES)?;
        match id {
            SIMPLE_BLOCK => Block::parse(&data, None),
            BLOCK_GROUP => {
                let duration = children(&data)
                    .find(|(id, _)| *id == BLOCK_DURATION)
                    .and_then(|(_, value)| uint(value));
                let (_, block) = children(&data).find(|(id, _)| *id == BLOCK)?;
                Block::parse(block, duration)
            }
            _ => None,
        }
    }
}

/// A block of one subtitle line.
struct Block {
    track: u64,
    /// Ticks from the cluster's timestamp.
    offset: i16,
    duration: Option<u64>,
    payload: Vec<u8>,
}

impl Block {
    fn parse(data: &[u8], duration: Option<u64>) -> Found<Self> {
        let (track, length) = vint(data)?;
        let rest = data.get(length..)?;
        let offset = i16::from_be_bytes([*rest.first()?, *rest.get(1)?]);
        let flags = *rest.get(2)?;
        // Laced subtitle blocks are not written by any muxer.
        if flags & 0x06 != 0 {
            return None;
        }
        Some(Self {
            track: track?,
            offset,
            duration,
            payload: rest.get(3..)?.to_vec(),
        })
    }
}

enum Codec {
    Utf8,
    Ass,
}

enum Compression {
    None,
    Zlib,
    /// Bytes the muxer stripped from the start of every frame.
    HeaderStripping(Vec<u8>),
}

struct Track {
    number: u64,
    codec: Codec,
    compression: Compression,
}

impl Track {
    fn decode(&self, payload: Vec<u8>) -> Found<Vec<u8>> {
        match &self.compression {
            Compression::None => Some(payload),
            Compression::HeaderStripping(header) => {
                let mut frame = header.clone();
                frame.extend_from_slice(&payload);
                Some(frame)
            }
            Compression::Zlib => inflate(&payload),
        }
    }
}

/// The `place`-th subtitle track, when it is text this reader decodes.
fn subtitle_track(tracks: &[u8], place: u32) -> Found<Track> {
    let entry = children(tracks)
        .filter(|(id, _)| *id == TRACK_ENTRY)
        .filter(|(_, entry)| {
            children(entry)
                .find(|(id, _)| *id == TRACK_TYPE)
                .and_then(|(_, value)| uint(value))
                == Some(SUBTITLE_TRACK)
        })
        .nth(usize::try_from(place).ok()?)?
        .1;
    let field = |wanted| {
        children(entry)
            .find(|(id, _)| *id == wanted)
            .map(|(_, value)| value)
    };
    let number = uint(field(TRACK_NUMBER)?)?;
    let codec = match std::str::from_utf8(field(CODEC_ID)?).ok()? {
        "S_TEXT/UTF8" => Codec::Utf8,
        "S_TEXT/ASS" | "S_TEXT/SSA" | "S_ASS" | "S_SSA" => Codec::Ass,
        _ => return None,
    };
    let compression = match field(CONTENT_ENCODINGS) {
        None => Compression::None,
        Some(encodings) => {
            let mut encodings = children(encodings).filter(|(id, _)| *id == CONTENT_ENCODING);
            let (_, encoding) = encodings.next()?;
            if encodings.next().is_some() {
                return None;
            }
            let kind = children(encoding)
                .find(|(id, _)| *id == CONTENT_ENCODING_TYPE)
                .map_or(Some(0), |(_, value)| uint(value))?;
            let (_, compression) = children(encoding).find(|(id, _)| *id == CONTENT_COMPRESSION)?;
            if kind != 0 {
                return None;
            }
            let algorithm = children(compression)
                .find(|(id, _)| *id == CONTENT_COMP_ALGO)
                .map_or(Some(0), |(_, value)| uint(value))?;
            match algorithm {
                0 => Compression::Zlib,
                3 => Compression::HeaderStripping(
                    children(compression)
                        .find(|(id, _)| *id == CONTENT_COMP_SETTINGS)
                        .map(|(_, value)| value.to_vec())
                        .unwrap_or_default(),
                ),
                _ => return None,
            }
        }
    };
    Some(Track {
        number,
        codec,
        compression,
    })
}

/// Each indexed block of `track`: its cluster's place in the segment, its
/// place in the cluster's data, and the duration the Cues give it. `None`
/// when a block of the track is listed without its place in the cluster.
fn block_positions(cues: &[u8], track: u64) -> Found<Vec<(u64, u64, Option<u64>)>> {
    let mut positions = Vec::new();
    for (id, point) in children(cues) {
        if id != CUE_POINT {
            continue;
        }
        for (id, position) in children(point) {
            if id != CUE_TRACK_POSITIONS {
                continue;
            }
            let field = |wanted| {
                children(position)
                    .find(|(id, _)| *id == wanted)
                    .and_then(|(_, value)| uint(value))
            };
            if field(CUE_TRACK) != Some(track) {
                continue;
            }
            positions.push((
                field(CUE_CLUSTER_POSITION)?,
                field(CUE_RELATIVE_POSITION)?,
                field(CUE_DURATION),
            ));
            if positions.len() > MAX_CUES {
                return None;
            }
        }
    }
    positions.sort_unstable();
    positions.dedup_by_key(|(cluster, relative, _)| (*cluster, *relative));
    (!positions.is_empty()).then_some(positions)
}

/// The child elements of an element's data, stopping at the first that does
/// not fit.
fn children(data: &[u8]) -> impl Iterator<Item = (u32, &[u8])> {
    let mut rest = data;
    std::iter::from_fn(move || {
        let (id, id_length) = element_id(rest)?;
        let (size, size_length) = vint(rest.get(id_length..)?)?;
        let start = id_length.checked_add(size_length)?;
        let end = start.checked_add(usize::try_from(size?).ok()?)?;
        let value = rest.get(start..end)?;
        rest = rest.get(end..)?;
        Some((id, value))
    })
}

/// An element id, its length marker kept, and how many bytes it takes.
fn element_id(data: &[u8]) -> Found<(u32, usize)> {
    let first = *data.first()?;
    let length = usize::try_from(first.leading_zeros())
        .ok()?
        .checked_add(1)?;
    if length > 4 {
        return None;
    }
    let mut id = 0u32;
    for byte in data.get(..length)? {
        id = (id << 8) | u32::from(*byte);
    }
    Some((id, length))
}

/// A variable-length integer and how many bytes it takes; `None` inside for
/// the reserved all-ones value, an unknown size.
fn vint(data: &[u8]) -> Found<(Option<u64>, usize)> {
    let first = *data.first()?;
    let length = usize::try_from(first.leading_zeros())
        .ok()?
        .checked_add(1)?;
    if length > 8 {
        return None;
    }
    let value_bits = u32::try_from(length.checked_mul(7)?).ok()?;
    let mut value = u64::from(first) & 0xFFu64.checked_shr(u32::try_from(length).ok()?)?;
    for byte in data.get(1..length)? {
        value = (value << 8) | u64::from(*byte);
    }
    let unknown = 1u64.checked_shl(value_bits)?.checked_sub(1)?;
    Some(((value != unknown).then_some(value), length))
}

/// An unsigned integer element of up to eight bytes.
fn uint(data: &[u8]) -> Found<u64> {
    if data.len() > 8 {
        return None;
    }
    Some(
        data.iter()
            .fold(0u64, |value, byte| (value << 8) | u64::from(*byte)),
    )
}

/// A float element: four or eight bytes, big-endian.
fn float(data: &[u8]) -> Found<f64> {
    match data.len() {
        4 => Some(f64::from(f32::from_be_bytes(data.try_into().ok()?))),
        8 => Some(f64::from_be_bytes(data.try_into().ok()?)),
        _ => None,
    }
}

/// A zlib frame inflated, within [`MAX_LINE_BYTES`] times four.
fn inflate(data: &[u8]) -> Found<Vec<u8>> {
    use gio::prelude::*;
    let decompressor = gio::ZlibDecompressor::new(gio::ZlibCompressorFormat::Zlib);
    let mut out = vec![0; MAX_LINE_BYTES.checked_mul(4)?];
    let (result, _, written) = decompressor
        .convert(data, &mut out, gio::ConverterFlags::INPUT_AT_END)
        .ok()?;
    if result != gio::ConverterResult::Finished {
        return None;
    }
    out.truncate(written);
    Some(out)
}
