//! What a request to the file server asks for. Every path starts with the
//! session's token and names an index or a part, never a file.

#![cfg_attr(
    not(test),
    deny(
        clippy::arithmetic_side_effects,
        clippy::cast_possible_truncation,
        clippy::indexing_slicing,
        clippy::string_slice
    )
)]

/// The path, after the token, of the first file's subtitles.
pub(super) const SUBTITLES_PATH: &str = "subtitles.vtt";

/// Whether `target` asks for the subtitles, with the session's token.
pub(super) fn is_subtitles(target: &str, token: &str) -> bool {
    let path = target.split('?').next().unwrap_or(target);
    path.strip_prefix('/')
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(given, name)| {
            name == SUBTITLES_PATH && nd_core::secret::same_secret(given, token)
        })
}

/// A part of a film sent as HLS segments.
pub(super) enum SegmentPart {
    Playlist,
    Segment(usize),
}

/// `/{token}/{index}/index.m3u8` or `/{token}/{index}/{n}.ts`.
pub(super) fn parse_segment_target(target: &str, token: &str) -> Option<(usize, SegmentPart)> {
    let path = target.split('?').next().unwrap_or(target);
    let mut parts = path.strip_prefix('/')?.split('/');
    let (given, index, name) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || !nd_core::secret::same_secret(given, token) {
        return None;
    }
    let part = match name {
        "index.m3u8" => SegmentPart::Playlist,
        name => SegmentPart::Segment(name.strip_suffix(".ts")?.parse().ok()?),
    };
    Some((index.parse().ok()?, part))
}

/// Extracts the file's index from `/<token>/<index>`. `None` for anything else,
/// a correct token with more after the index included.
pub(super) fn parse_target(target: &str, token: &str) -> Option<usize> {
    let path = target.split('?').next().unwrap_or(target);
    let rest = path.strip_prefix('/')?;
    let (given, index) = rest.split_once('/')?;
    if !nd_core::secret::same_secret(given, token) {
        return None;
    }
    index.parse().ok()
}

/// A valid byte range with nothing of the file in it.
#[derive(Debug, PartialEq)]
pub(super) struct Unsatisfiable;

/// The first and last byte a `Range` header asks for. `None` for one this
/// server answers with the whole file, as RFC 9110 (14.2) has it for another
/// unit, a malformed range and, by choice, several ranges at once.
pub(super) fn parse_range(
    value: &str,
    size: u64,
) -> std::result::Result<Option<(u64, u64)>, Unsatisfiable> {
    let Some((unit, range)) = value.split_once('=') else {
        return Ok(None);
    };
    let Some((start, end)) = range.split_once('-') else {
        return Ok(None);
    };
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return Ok(None);
    }
    let (start, end) = (start.trim(), end.trim());
    let digits = |text: &str| text.bytes().all(|byte| byte.is_ascii_digit());
    if !digits(start) || !digits(end) || (start.is_empty() && end.is_empty()) {
        return Ok(None);
    }
    // Digits past `u64` are past the end of any file.
    let number = |text: &str| text.parse::<u64>().unwrap_or(u64::MAX);
    let last = size.checked_sub(1);
    if start.is_empty() {
        return match (number(end), last) {
            (0, _) => Err(Unsatisfiable),
            (_, None) => Ok(None),
            (suffix, Some(last)) => Ok(Some((size.saturating_sub(suffix), last))),
        };
    }
    let start = number(start);
    let end = if end.is_empty() {
        u64::MAX
    } else {
        number(end)
    };
    if start > end {
        return Ok(None);
    }
    match last {
        Some(last) if start <= last => Ok(Some((start, end.min(last)))),
        _ => Err(Unsatisfiable),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrong_token_gets_no_file() {
        assert_eq!(parse_target("/abc123/2", "abc123"), Some(2));
        assert_eq!(parse_target("/wrong/2", "abc123"), None);
        assert_eq!(parse_target("/abc123", "abc123"), None);
        assert_eq!(parse_target("/", "abc123"), None);
        // The parts of a film sent as segments.
        assert!(parse_segment_target("/abc123/2/0.ts", "abc123").is_some());
        for refused in [
            "/wrong/2/0.ts",
            "/wrong/2/index.m3u8",
            "/abc123/2/0.ts/x",
            "/abc123/2/0.mp4",
        ] {
            assert!(
                parse_segment_target(refused, "abc123").is_none(),
                "{refused}"
            );
        }
    }

    #[test]
    fn only_indexes_are_served() {
        // The path holds an index and no file name, and none of these is a
        // number.
        for attack in [
            "/abc123/../../etc/passwd",
            "/abc123/%2e%2e%2fetc%2fpasswd",
            "/abc123//etc/passwd",
            "/abc123/~/.ssh/id_rsa",
        ] {
            assert_eq!(
                parse_target(attack, "abc123"),
                None,
                "{attack} must not address anything"
            );
        }
    }

    #[test]
    fn query_string_keeps_the_index() {
        // Receivers append cache-busting parameters.
        assert_eq!(parse_target("/abc123/0?t=1699", "abc123"), Some(0));
    }

    #[test]
    fn seek_requests_the_file_rest() {
        let range = |start, end| Ok(Some((start, end)));
        assert_eq!(parse_range("bytes=0-99", 1000), range(0, 99));
        assert_eq!(parse_range("Bytes=500-", 1000), range(500, 999));
        assert_eq!(parse_range("bytes=-100", 1000), range(900, 999));
        assert_eq!(parse_range("bytes=-2000", 1000), range(0, 999));
        // Clamped to the file rather than refused: a receiver asking for more
        // than there is should get what there is.
        assert_eq!(parse_range("bytes=0-9999", 1000), range(0, 999));
        // RFC 9110, 14.1.2: nothing of the file is in these.
        for beyond in [
            "bytes=2000-3000",
            "bytes=1000-",
            "bytes=-0",
            "bytes=99999999999999999999-",
        ] {
            assert_eq!(parse_range(beyond, 1000), Err(Unsatisfiable), "{beyond}");
        }
        assert_eq!(parse_range("bytes=0-10", 0), Err(Unsatisfiable));
        // 14.2: ignored, the whole file is sent.
        for ignored in [
            "items=0-10",
            "bytes=900-100",
            "bytes=0-1,5-9",
            "bytes=x-",
            "bytes=-",
            "bytes",
        ] {
            assert_eq!(parse_range(ignored, 1000), Ok(None), "{ignored}");
        }
    }
}
