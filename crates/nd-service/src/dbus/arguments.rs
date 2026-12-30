//! Reading what a caller sent: the files, the tracks and the playback it asks
//! for, each refused before the engine hears of it.

use std::collections::HashMap;

use futures::{StreamExt, TryStreamExt};

use nd_capture::Requester;
use nd_chromecast::file_server::MediaFile;
use nd_core::media::{MediaCommand, MediaSource, PlaybackStart, Subtitle, TrackChoice};
use nd_core::subtitles::{MAX_SUBTITLE_BYTES, StyleValue, SubtitleStyle};

use crate::wire::Refusal;

/// How many files one call reads at once, for a long list to be ready in the
/// time a caller waits.
const INSPECTED_AT_ONCE: usize = 8;

/// Reads the files to send, codecs included, off the bus's thread.
pub(super) async fn inspect_media(paths: Vec<String>) -> zbus::fdo::Result<Vec<MediaFile>> {
    if paths.is_empty() || paths.len() > nd_core::media::MAX_FILES {
        return Err(zbus::fdo::Error::InvalidArgs(format!(
            "select between 1 and {} files",
            nd_core::media::MAX_FILES
        )));
    }
    futures::stream::iter(paths)
        .map(|path| async move {
            tokio::task::spawn_blocking(move || {
                MediaFile::inspect(std::path::Path::new(&path))
                    .map(MediaFile::check_streams)
                    .map_err(|err| zbus::fdo::Error::InvalidArgs(format!("{path}: {err}")))
            })
            .await
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?
        })
        .buffered(INSPECTED_AT_ONCE)
        .try_collect()
        .await
}

/// The subtitle formats `subparse` reads, by extension.
const SUBTITLE_EXTENSIONS: [&str; 7] = ["srt", "sub", "smi", "sami", "ssa", "ass", "vtt"];

/// Reads the player's subtitle style: its `sub-*` settings by the names
/// [`SubtitleStyle::set`] takes, each left as the player's default when the
/// caller does not send it.
pub(super) fn subtitle_style(
    settings: &HashMap<String, zbus::OwnedVariant>,
) -> zbus::fdo::Result<SubtitleStyle> {
    let mut style = SubtitleStyle::default();
    for (key, value) in settings {
        let value = match &**value {
            zbus::Variant::Str(text) => StyleValue::Text(text.as_str()),
            zbus::Variant::I32(number) => StyleValue::Integer(i64::from(*number)),
            zbus::Variant::I64(number) => StyleValue::Integer(*number),
            zbus::Variant::F64(number) => StyleValue::Number(*number),
            zbus::Variant::Bool(flag) => StyleValue::Flag(*flag),
            _ => StyleValue::Other,
        };
        style
            .set(key, value)
            .map_err(|err| zbus::fdo::Error::InvalidArgs(err.to_string()))?;
    }
    Ok(style)
}

/// Reads the player's track choice: the audio track's place or -1 for none,
/// the subtitle track's place or -1 for none, and a subtitle file, which
/// wins over a subtitle track when not empty.
pub(super) async fn track_choice(
    (audio, subtitle, subtitle_file): (i32, i32, String),
    subtitle_style: SubtitleStyle,
) -> zbus::fdo::Result<TrackChoice> {
    let place = |place: i32| {
        u32::try_from(place)
            .ok()
            .filter(|place| *place <= nd_core::media::MAX_TRACK_PLACE)
            .ok_or_else(|| {
                zbus::fdo::Error::InvalidArgs(format!(
                    "track place {place} is not between -1 and {}",
                    nd_core::media::MAX_TRACK_PLACE
                ))
            })
    };
    let audio = if audio == -1 {
        None
    } else {
        Some(place(audio)?)
    };
    let subtitle = if !subtitle_file.is_empty() {
        Some(Subtitle::File(subtitle_path(subtitle_file).await?))
    } else if subtitle == -1 {
        None
    } else {
        Some(Subtitle::Track(place(subtitle)?))
    };
    Ok(TrackChoice {
        audio,
        subtitle,
        subtitle_style,
    })
}

/// A subtitle file a caller named: an absolute path to a regular file of a
/// format `subparse` reads, within [`MAX_SUBTITLE_BYTES`].
async fn subtitle_path(path: String) -> zbus::fdo::Result<std::path::PathBuf> {
    let path = std::path::PathBuf::from(path);
    let invalid = |why: &str| zbus::fdo::Error::InvalidArgs(format!("{}: {why}", path.display()));
    if !path.is_absolute() {
        return Err(invalid("not an absolute path"));
    }
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    if !extension.is_some_and(|extension| SUBTITLE_EXTENSIONS.contains(&extension.as_str())) {
        return Err(invalid("not a subtitle file"));
    }
    let checked = path.clone();
    let metadata = tokio::task::spawn_blocking(move || std::fs::metadata(checked))
        .await
        .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?
        .map_err(|err| invalid(&err.to_string()))?;
    if !metadata.is_file() {
        return Err(invalid("not a regular file"));
    }
    if metadata.len() > MAX_SUBTITLE_BYTES {
        return Err(invalid("too large for a subtitle file"));
    }
    Ok(path)
}

/// Only the window may name a screen: any other caller captures through the
/// portal, which asks the person and cannot be told one.
pub(super) fn check_screen_request(
    requester: Requester,
    screen: Option<&str>,
) -> Result<(), Refusal> {
    if requester == Requester::Other && screen.is_some() {
        return Err(Refusal::ScreenNeedsWindow);
    }
    Ok(())
}

pub(super) fn media_command(
    command: &str,
    argument: f64,
    path: &str,
) -> zbus::fdo::Result<MediaCommand> {
    crate::wire::media_command_from_args(command, argument, path)
        .ok_or_else(|| zbus::fdo::Error::InvalidArgs(format!("unknown media command `{command}`")))
}

pub(super) fn playback_start(
    (seconds, paused, volume, muted, height): (f64, bool, f64, bool, u32),
) -> zbus::fdo::Result<PlaybackStart> {
    PlaybackStart {
        seconds,
        paused,
        volume,
        muted,
        height,
    }
    .validate()
    .map_err(|err| zbus::fdo::Error::InvalidArgs(err.to_string()))
}

/// Gives `file` the tracks a player chose: a subtitle track must be there, and
/// another audio track changes how the file is sent.
pub(super) async fn take_tracks(
    file: &mut MediaFile,
    tracks: TrackChoice,
) -> zbus::fdo::Result<()> {
    if let Some(Subtitle::Track(place)) = tracks.subtitle {
        let source = MediaSource::File(file.path.clone());
        let is_text = move || nd_core::media::subtitle_is_text(&source, place);
        file.text_subtitle = tokio::task::spawn_blocking(is_text)
            .await
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?
            .ok_or_else(|| {
                zbus::fdo::Error::InvalidArgs(format!("the file has no subtitle track {place}"))
            })?;
    }
    let replan = tracks.audio != file.tracks.audio;
    file.tracks = tracks;
    if replan {
        let mut planned = file.clone();
        *file = tokio::task::spawn_blocking(move || {
            planned.plan_remux();
            planned
        })
        .await
        .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_named_by_window_only() {
        assert!(check_screen_request(Requester::Window, Some("DP-1")).is_ok());
        assert!(check_screen_request(Requester::Window, None).is_ok());
        assert!(check_screen_request(Requester::Other, None).is_ok());
        assert_eq!(
            check_screen_request(Requester::Other, Some("DP-1")),
            Err(Refusal::ScreenNeedsWindow)
        );
    }

    #[test]
    fn subtitle_settings_added_later_are_ignored() {
        let style = |key: &str| {
            let value = zbus::OwnedVariant::from(7_u32);
            subtitle_style(&HashMap::from([(key.to_owned(), value)]))
        };
        assert_eq!(style("added-later").unwrap(), SubtitleStyle::default());
        assert!(style("size").is_err(), "a known setting keeps its type");
    }

    /// Bounds from the D-Bus contract: an absolute seek is a finite position
    /// from the start, a volume a finite level from 0 to 1.
    #[test]
    fn media_arguments_bounded() {
        let cases = [
            ("seek-to", 0.0, Some(MediaCommand::SeekTo(0.0))),
            ("seek-to", 90.5, Some(MediaCommand::SeekTo(90.5))),
            ("seek-to", -1.0, None),
            ("seek-to", f64::NAN, None),
            ("seek-to", f64::INFINITY, None),
            ("volume", 0.0, Some(MediaCommand::SetVolume(0.0))),
            ("volume", 1.0, Some(MediaCommand::SetVolume(1.0))),
            ("volume", 0.4, Some(MediaCommand::SetVolume(0.4))),
            ("volume", -0.1, None),
            ("volume", 1.1, None),
            ("volume", f64::NAN, None),
            ("volume", f64::NEG_INFINITY, None),
            ("seek", -10.0, Some(MediaCommand::SeekRelative(-10.0))),
            ("seek", f64::NAN, None),
            ("seek", f64::INFINITY, None),
            ("pause", f64::NAN, Some(MediaCommand::SetPaused(true))),
            ("play", 0.0, Some(MediaCommand::SetPaused(false))),
            ("mute", 0.0, Some(MediaCommand::SetMute(true))),
            ("unmute", 0.0, Some(MediaCommand::SetMute(false))),
            ("toggle-pause", 0.0, Some(MediaCommand::TogglePause)),
            ("next", 0.0, Some(MediaCommand::Next)),
            ("rewind", 0.0, None),
        ];
        for (command, argument, expected) in cases {
            assert_eq!(
                media_command(command, argument, "").ok(),
                expected,
                "{command} {argument}"
            );
        }
        assert_eq!(
            media_command("remove", 0.0, "/music/a.mp3").ok(),
            Some(MediaCommand::Remove("/music/a.mp3".into()))
        );
    }

    #[tokio::test]
    async fn unusable_file_lists_refused() {
        for count in [0, nd_core::media::MAX_FILES + 1] {
            let refused = inspect_media(vec!["/nonexistent.mp3".into(); count]).await;
            assert!(
                refused.is_err_and(|err| err.to_string().contains("select between")),
                "{count}"
            );
        }
        let missing = inspect_media(vec!["/nonexistent.mp3".into()]).await;
        assert!(missing.is_err_and(|err| err.to_string().contains("/nonexistent.mp3")));
    }

    #[tokio::test]
    async fn subtitle_files_checked_before_reading() {
        let folder = std::env::temp_dir().join(format!("bns-subtitles-{}", std::process::id()));
        std::fs::create_dir_all(folder.join("folder.srt")).unwrap();
        for (name, size) in [
            ("at-the-limit.srt", MAX_SUBTITLE_BYTES),
            ("over.srt", MAX_SUBTITLE_BYTES + 1),
            ("letter.txt", 10),
        ] {
            let file = std::fs::File::create(folder.join(name)).unwrap();
            file.set_len(size).unwrap();
        }
        for (path, why) in [
            ("relative.srt".into(), "not an absolute path"),
            (folder.join("letter.txt"), "not a subtitle file"),
            (folder.join("folder.srt"), "not a regular file"),
            (folder.join("over.srt"), "too large"),
        ] {
            let refused = subtitle_path(path.display().to_string()).await;
            assert!(
                refused.is_err_and(|err| err.to_string().contains(why)),
                "{why}"
            );
        }
        let accepted = folder.join("at-the-limit.srt");
        assert_eq!(
            subtitle_path(accepted.display().to_string()).await.unwrap(),
            accepted
        );
        std::fs::remove_dir_all(folder).unwrap();
    }
}
