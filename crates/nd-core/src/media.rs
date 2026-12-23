//! Files and URLs played to a receiver: what they contain, the frame a
//! television is sent them in, and control of a file pipeline once it plays.
//!
//! Shared by every protocol because the kind of file decides how it is
//! played: a Chromecast is handed the file and decodes it, a Miracast receiver
//! is a screen and is sent a picture (`crate::pipeline::VideoSource::Media`).
//! A photo has no sound, a song has no picture, and a film may lack either,
//! each of which stalls a pipeline built for the other.

use gstreamer as gst;

mod inspect;
mod playback;

pub use inspect::{
    AvcFilm, AvcProfile, FilmAudio, avc_film, cast_plays_streams, duration, frame_rate,
    subtitle_is_text, tv_frame,
};
pub(crate) use inspect::{cast_plays_stream, discover, mp3_or_aac};
pub use playback::{FilePlaybackControl, seek_target};

/// Maximum files in one playback queue, including additions to a selection.
pub const MAX_FILES: usize = 1000;

#[derive(Clone, PartialEq, Eq)]
pub enum MediaSource {
    File(std::path::PathBuf),
    Url(String),
}

impl std::fmt::Debug for MediaSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File(path) => f.debug_tuple("File").field(path).finish(),
            // Stream URLs can contain credentials and temporary access tokens.
            Self::Url(_) => f.write_str("Url(<redacted>)"),
        }
    }
}

/// What a media file contains.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Photo,
    Video,
    Music,
}

/// Playback controls, independent of the protocol carrying the file.
#[derive(Clone, Debug, PartialEq)]
pub enum MediaCommand {
    TogglePause,
    SetPaused(bool),
    SeekRelative(f64),
    SeekTo(f64),
    SetVolume(f64),
    SetMute(bool),
    Next,
    Remove(std::path::PathBuf),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlaybackState {
    pub paused: bool,
    pub seconds: f64,
    pub duration: Option<f64>,
    pub can_pause: bool,
    pub can_seek: bool,
    /// Per-media level, 0..=1. None means this output cannot report/control it.
    pub volume: Option<f64>,
    pub muted: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlaybackStart {
    pub seconds: f64,
    pub paused: bool,
    pub volume: f64,
    pub muted: bool,
    /// The height of the frame a decoded file is sent in, 0 for the file's
    /// own size. See [`tv_frame`].
    pub height: u32,
}

impl PlaybackStart {
    /// # Errors
    ///
    /// [`NdError::Unsupported`](crate::NdError::Unsupported) when the position,
    /// the volume or the height is out of range.
    pub fn validate(self) -> crate::Result<Self> {
        if !self.volume.is_finite()
            || !(0.0..=1.0).contains(&self.volume)
            || gst::ClockTime::try_from_seconds_f64(self.seconds).is_err()
            || !(self.height == 0 || (240..=inspect::TV_FRAME_MAX.1).contains(&self.height))
        {
            return Err(crate::NdError::Unsupported(
                "invalid initial playback position, volume or resolution".into(),
            ));
        }
        Ok(self)
    }
}

/// The tracks of a file a decoder sends, as the person chose them in a player.
///
/// A place counts the file's tracks of that kind in the order its container
/// lists them, which is the order a player's track menu shows them in.
#[derive(Clone, Debug, PartialEq)]
pub struct TrackChoice {
    /// The audio track's place, or `None` to send no sound.
    pub audio: Option<u32>,
    /// The subtitle shown over the picture.
    pub subtitle: Option<Subtitle>,
    /// How the subtitle looks.
    pub subtitle_style: crate::subtitles::SubtitleStyle,
}

impl Default for TrackChoice {
    /// The first audio track and no subtitle: what a receiver fetching the
    /// file itself plays.
    fn default() -> Self {
        Self {
            audio: Some(0),
            subtitle: None,
            subtitle_style: crate::subtitles::SubtitleStyle::default(),
        }
    }
}

impl TrackChoice {
    /// Whether a receiver that fetches the file itself plays these tracks:
    /// the first sound, and no subtitle, so no style to draw.
    pub fn is_default(&self) -> bool {
        self.audio == Some(0) && self.subtitle.is_none()
    }
}

/// The highest track place a [`TrackChoice`] may name: each place before the
/// chosen one costs the pipeline a branch.
pub const MAX_TRACK_PLACE: u32 = 63;

/// A subtitle drawn into the picture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Subtitle {
    /// The place among the file's subtitle tracks.
    Track(u32),
    /// A subtitle file beside the video, such as an `.srt`.
    File(std::path::PathBuf),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_out_of_range_refused() {
        let start = PlaybackStart {
            seconds: 0.0,
            paused: false,
            volume: 1.0,
            muted: false,
            height: 0,
        };
        assert!(start.validate().is_ok());
        type Change = fn(&mut PlaybackStart);
        let accepted: [Change; 2] = [|start| start.height = 1080, |start| start.volume = 0.0];
        let refused: [Change; 7] = [
            |start| start.height = 100,
            |start| start.height = 4320,
            |start| start.volume = 1.1,
            |start| start.volume = -0.1,
            |start| start.volume = f64::NAN,
            |start| start.seconds = -1.0,
            |start| start.seconds = f64::INFINITY,
        ];
        for (changes, valid) in [(&accepted[..], true), (&refused[..], false)] {
            for change in changes {
                let mut start = start;
                change(&mut start);
                assert_eq!(start.validate().is_ok(), valid, "{start:?}");
            }
        }
    }
}
