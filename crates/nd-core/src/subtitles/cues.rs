//! Subtitle lines with their times, written out as WebVTT.

use std::fmt::Write as _;

/// The most lines taken from one track: a film has one or two thousand.
pub(crate) const MAX_CUES: usize = 100_000;
/// The bytes a subtitle line is expected to fit: a compressed block is
/// inflated to four times this at most.
pub(crate) const MAX_LINE_BYTES: usize = 4096;
/// How long a line without a duration of its own stays up.
const DEFAULT_SECONDS: u64 = 4;

/// One subtitle line and when it shows, in nanoseconds from the start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Cue {
    pub start: u64,
    /// `None` until the next line, or [`DEFAULT_SECONDS`], gives it an end.
    pub end: Option<u64>,
    pub text: String,
}

/// The lines read from one track, bounded: an index may point thousands of
/// lines at the same bytes, so the file's size bounds nothing.
#[derive(Default)]
pub(crate) struct Lines {
    cues: Vec<Cue>,
    bytes: usize,
}

impl Lines {
    /// Takes a line, or refuses the track with `None` past [`MAX_CUES`] lines
    /// or [`MAX_SUBTITLE_BYTES`](super::MAX_SUBTITLE_BYTES) of text.
    pub(crate) fn push(&mut self, cue: Cue) -> Option<()> {
        self.bytes = self.bytes.saturating_add(cue.text.len());
        if self.cues.len() >= MAX_CUES || self.bytes as u64 > super::MAX_SUBTITLE_BYTES {
            return None;
        }
        self.cues.push(cue);
        Some(())
    }

    pub(crate) fn into_cues(self) -> Vec<Cue> {
        self.cues
    }
}

/// The lines in WebVTT, in time order. A line without an end lasts until the
/// next one starts, at most [`DEFAULT_SECONDS`].
pub(crate) fn webvtt(mut cues: Vec<Cue>) -> String {
    cues.retain(|cue| !cue.text.trim().is_empty());
    cues.sort_by_key(|cue| cue.start);
    let mut text = String::from("WEBVTT\n");
    for (index, cue) in cues.iter().enumerate() {
        let longest = cue.start.saturating_add(DEFAULT_SECONDS * 1_000_000_000);
        let next = cues.get(index.saturating_add(1)).map(|next| next.start);
        let end = match (cue.end, next) {
            (Some(end), _) => end,
            (None, Some(next)) => next.min(longest),
            (None, None) => longest,
        };
        if end <= cue.start {
            continue;
        }
        let _ = write!(
            text,
            "\n{} --> {}\n{}\n",
            timestamp(cue.start),
            timestamp(end),
            cue.text.trim()
        );
    }
    text
}

/// `HH:MM:SS.mmm`.
fn timestamp(nanoseconds: u64) -> String {
    let milliseconds = nanoseconds / 1_000_000;
    let (hours, rest) = (milliseconds / 3_600_000, milliseconds % 3_600_000);
    let (minutes, rest) = (rest / 60_000, rest % 60_000);
    let (seconds, milliseconds) = (rest / 1000, rest % 1000);
    format!("{hours:02}:{minutes:02}:{seconds:02}.{milliseconds:03}")
}

/// Subtitle text as WebVTT shows it: italic, bold and underline kept, other
/// markup (`<font>`, ASS overrides) dropped, and what WebVTT reads as markup
/// or a cue timing escaped.
pub(crate) fn plain_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let width = c.len_utf8();
        match c {
            '<' => {
                // Up to the next `<` at most, so a run of them is read once.
                let tag = rest
                    .get(1..)
                    .and_then(|after| after.find(['<', '>']))
                    .and_then(|end| rest.get(..end + 2))
                    .filter(|tag| tag.ends_with('>'));
                let skip = match tag {
                    Some(tag @ ("<i>" | "</i>" | "<b>" | "</b>" | "<u>" | "</u>")) => {
                        out.push_str(tag);
                        tag.len()
                    }
                    Some(tag) if is_markup(tag) => tag.len(),
                    _ => {
                        out.push_str("&lt;");
                        width
                    }
                };
                rest = rest.get(skip..).unwrap_or("");
                continue;
            }
            '&' => out.push_str("&amp;"),
            '>' => out.push_str("&gt;"),
            '\r' => {}
            c => out.push(c),
        }
        rest = rest.get(width..).unwrap_or("");
    }
    while out.contains("\n\n") {
        out = out.replace("\n\n", "\n");
    }
    out
}

/// Whether `tag`, from `<` to `>`, is markup: a letter or `/` and a letter
/// right after the `<`.
fn is_markup(tag: &str) -> bool {
    let mut name = tag.chars().skip(1);
    match name.next() {
        Some('/') => name.next().is_some_and(|c| c.is_ascii_alphabetic()),
        Some(c) => c.is_ascii_alphabetic(),
        None => false,
    }
}

/// The text of an ASS or SSA event: the field after the eighth comma, with
/// override blocks (`{\i1}`) and the drawings they start (`{\p1}m 0 0 …`)
/// dropped, and `\N` as a line break.
pub(crate) fn ass_text(event: &str) -> String {
    let text = event.splitn(9, ',').nth(8).unwrap_or(event);
    let mut out = String::with_capacity(text.len());
    let mut in_override = false;
    let mut drawing = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' => in_override = true,
            '}' if in_override => in_override = false,
            // `\p` and a number is the drawing scale, none or up to 0 for
            // text; `\pos` and `\pbo` are other tags.
            '\\' if in_override && chars.next_if_eq(&'p').is_some() => {
                chars.next_if_eq(&'(');
                let sign = chars.next_if(|c| matches!(c, '+' | '-'));
                if chars.peek().is_some_and(char::is_ascii_digit) {
                    drawing = false;
                    while let Some(digit) = chars.next_if(char::is_ascii_digit) {
                        drawing |= digit != '0' && sign != Some('-');
                    }
                } else if matches!(chars.peek(), Some('\\' | '}' | ')')) {
                    drawing = false;
                }
            }
            _ if in_override || drawing => {}
            '\\' if matches!(chars.peek(), Some('N' | 'n')) => {
                chars.next();
                out.push('\n');
            }
            '\\' if chars.peek() == Some(&'h') => {
                chars.next();
                out.push(' ');
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: u64 = 1_000_000_000;

    #[test]
    fn lines_become_webvtt_in_order() {
        let vtt = webvtt(vec![
            Cue {
                start: 4 * SECOND,
                end: None,
                text: "two".into(),
            },
            Cue {
                start: SECOND,
                end: Some(2 * SECOND + 500_000_000),
                text: "one".into(),
            },
            Cue {
                start: 3_725 * SECOND,
                end: None,
                text: " ".into(),
            },
        ]);
        assert_eq!(
            vtt,
            "WEBVTT\n\n00:00:01.000 --> 00:00:02.500\none\n\n00:00:04.000 --> 00:00:08.000\ntwo\n"
        );
    }

    #[test]
    fn track_text_is_bounded() {
        let cue = |bytes: usize| Cue {
            start: 0,
            end: None,
            text: "x".repeat(bytes),
        };
        let limit = usize::try_from(crate::subtitles::MAX_SUBTITLE_BYTES).unwrap();
        let mut lines = Lines::default();
        assert_eq!(lines.push(cue(limit)), Some(()));
        assert_eq!(lines.push(cue(1)), None);
        let mut lines = Lines::default();
        assert!((0..MAX_CUES).all(|_| lines.push(cue(0)).is_some()));
        assert_eq!(lines.push(cue(0)), None);
    }

    #[test]
    fn markup_is_kept_or_escaped() {
        assert_eq!(
            plain_text("<i>Hi</i> & <font color=\"red\">you</font> 1 < 2 -->"),
            "<i>Hi</i> &amp; you 1 &lt; 2 --&gt;"
        );
        assert_eq!(plain_text("a\r\n\r\nb"), "a\nb");
        assert_eq!(plain_text("<<i>a</i><b"), "&lt;<i>a</i>&lt;b");
    }

    #[test]
    fn ass_events_give_their_text() {
        assert_eq!(
            ass_text("12,0,Default,,0,0,0,,{\\i1}Hello{\\i0}\\Nworld, again"),
            "Hello\nworld, again"
        );
        assert_eq!(
            ass_text("0,0,Default,,0,0,0,,{\\pos(1,2)}a{\\an7\\p1}m 0 0 l 100 0{\\p0}b"),
            "ab"
        );
        assert_eq!(
            ass_text(
                "0,0,Default,,0,0,0,,{\\p1}m 0 0{\\p}a{\\p1}m 0 0{\\p\\b1}b{\\p1}m 0 0{\\p-1}c"
            ),
            "abc"
        );
        assert_eq!(
            ass_text("0,0,Default,,0,0,0,,{\\p01}m 0 0{\\p00}a{\\p+1}m 0 0{\\p(0)}b"),
            "ab"
        );
    }
}
