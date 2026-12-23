//! A file of this computer that can be sent: its format, whether a receiver
//! fetches it as it is, and the tracks the player chose for it.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use nd_core::media::MediaKind;

/// A file that can be sent, with everything the receiver needs to know.
#[derive(Clone, Debug)]
pub struct MediaFile {
    pub path: PathBuf,
    pub kind: MediaKind,
    pub content_type: &'static str,
    /// Size in bytes when the file was chosen.
    pub size: u64,
    /// Whether a Chromecast can fetch this file as it is; otherwise it is
    /// decoded here and streamed. See [`Self::check_streams`].
    pub native: bool,
    /// The tracks to send, as chosen in the player that sent the file.
    pub tracks: nd_core::media::TrackChoice,
    /// Whether a chosen subtitle track is text, which a Chromecast draws
    /// itself; see [`Self::cast_fetches`].
    pub text_subtitle: bool,
    /// How a Matroska film a Chromecast decodes but cannot open goes as HLS
    /// segments ([`Self::plan_remux`]).
    pub remux: Option<Arc<nd_core::remux::RemuxPlan>>,
}

impl MediaFile {
    /// Describes a file a receiver plays, or explains why none can.
    ///
    /// The extension decides only whether the file is media at all: formats
    /// the Default Media Receiver fetches are marked native, and the rest
    /// (`.mkv`, `.avi`…) go through the decoding path DLNA and screen
    /// mirroring use. [`Self::check_streams`] reads the codecs.
    ///
    /// # Errors
    ///
    /// The message for the person when the extension is of no format this
    /// computer plays.
    pub fn inspect(path: &Path) -> std::result::Result<Self, String> {
        let extension = extension(path);
        let (format, native) = match native_format(&extension) {
            Some(format) => (format, true),
            None => (
                decodable_format(&extension).ok_or_else(|| unplayable(&extension))?,
                false,
            ),
        };
        Self::describe(path, format, native)
    }

    /// Whether the name says a photo, video or music [`Self::inspect`] takes.
    pub fn names_media(path: &Path) -> bool {
        let extension = extension(path);
        native_format(&extension).is_some() || decodable_format(&extension).is_some()
    }

    /// Marks the file for decoding when a stream inside is one a Chromecast
    /// does not play, such as AV1 in a `.webm`. Blocking: it reads the
    /// file's headers, for up to five seconds.
    pub fn check_streams(mut self) -> Self {
        if self.native
            && self.kind != MediaKind::Photo
            && nd_core::media::cast_plays_streams(&nd_core::media::MediaSource::File(
                self.path.clone(),
            )) == Some(false)
        {
            self.native = false;
        }
        self.plan_remux();
        self
    }

    /// Plans sending a Matroska film as HLS segments with the chosen sound,
    /// the picture copied: a Chromecast decodes its H.264 but cannot open
    /// the container. Blocking: it reads the file's index.
    pub fn plan_remux(&mut self) {
        self.remux = (!self.native
            && self.kind == MediaKind::Video
            && matches!(extension(&self.path).as_str(), "mkv" | "mk3d"))
        .then(|| nd_core::remux::RemuxPlan::new(&self.path, self.tracks.audio))
        .flatten()
        .map(Arc::new);
    }

    fn describe(
        path: &Path,
        (kind, content_type): (MediaKind, &'static str),
        native: bool,
    ) -> std::result::Result<Self, String> {
        let metadata = std::fs::metadata(path).map_err(|e| e.to_string())?;
        if !metadata.is_file() {
            return Err("not a regular file".into());
        }
        Ok(Self {
            path: path.to_path_buf(),
            kind,
            content_type,
            size: metadata.len(),
            native,
            tracks: nd_core::media::TrackChoice::default(),
            text_subtitle: false,
            remux: None,
        })
    }

    /// Whether a receiver can fetch this file as it is: it plays a file's
    /// first audio track and no subtitle, so any other choice is decoded here.
    pub fn plays_natively(&self) -> bool {
        self.native && self.tracks.is_default()
    }

    /// Whether a Chromecast can fetch this file as it is: the first audio
    /// track, and a subtitle only as text, which it is sent beside the file
    /// and draws itself.
    pub fn cast_fetches(&self) -> bool {
        let subtitle_as_text = match &self.tracks.subtitle {
            None | Some(nd_core::media::Subtitle::File(_)) => true,
            Some(nd_core::media::Subtitle::Track(_)) => self.text_subtitle,
        };
        let as_it_is = self.native && self.tracks.audio == Some(0);
        subtitle_as_text && (as_it_is || self.remux.is_some())
    }

    /// The content type a Chromecast is told: the file's, or HLS for a film
    /// sent as segments.
    pub fn cast_content_type(&self) -> &'static str {
        if self.remux.is_some() {
            "application/x-mpegURL"
        } else {
            self.content_type
        }
    }

    /// The name to show on the receiver.
    pub fn title(&self) -> String {
        self.path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("File")
            .to_string()
    }
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// The Default Media Receiver's supported formats. Anything outside them
/// fails on the device, so it is decoded here instead.
fn native_format(extension: &str) -> Option<(MediaKind, &'static str)> {
    Some(match extension {
        "jpg" | "jpeg" => (MediaKind::Photo, "image/jpeg"),
        "png" => (MediaKind::Photo, "image/png"),
        "gif" => (MediaKind::Photo, "image/gif"),
        "webp" => (MediaKind::Photo, "image/webp"),
        "bmp" => (MediaKind::Photo, "image/bmp"),
        "mp4" | "m4v" => (MediaKind::Video, "video/mp4"),
        "webm" => (MediaKind::Video, "video/webm"),
        "mp3" => (MediaKind::Music, "audio/mpeg"),
        "m4a" => (MediaKind::Music, "audio/mp4"),
        "aac" => (MediaKind::Music, "audio/aac"),
        "wav" => (MediaKind::Music, "audio/wav"),
        "ogg" | "opus" => (MediaKind::Music, "audio/ogg"),
        "flac" => (MediaKind::Music, "audio/flac"),
        _ => return None,
    })
}

/// Containers only the decoding path plays.
fn decodable_format(extension: &str) -> Option<(MediaKind, &'static str)> {
    Some(match extension {
        "mkv" | "avi" | "mov" | "ts" | "m2ts" | "mts" | "wmv" | "flv" | "mpg" | "mpeg" | "3gp"
        | "ogv" | "vob" => (MediaKind::Video, "video/x-matroska"),
        "mka" | "wma" | "ape" | "aiff" | "aif" | "wv" | "ac3" | "dts" | "mp2" | "m4b" => {
            (MediaKind::Music, "audio/x-matroska")
        }
        _ => return None,
    })
}

fn unplayable(extension: &str) -> String {
    if extension.is_empty() {
        "a file with no extension".to_string()
    } else {
        format!(".{extension} is not a format this receiver plays")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inspect_fixture(path: &Path) -> std::result::Result<MediaFile, String> {
        static CALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let name = path.file_name().unwrap();
        // One folder per call: the tests run in parallel in one process, and
        // two of them may inspect the same name.
        let call = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "nd-file-test-{}-{call}-{}",
            std::process::id(),
            name.to_string_lossy()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, []).unwrap();
        let result = MediaFile::inspect(&path);
        std::fs::remove_dir_all(&dir).unwrap();
        result
    }

    #[test]
    fn files_classified_by_receiver_support() {
        assert_eq!(
            inspect_fixture(Path::new("/tmp/holiday.JPG")).unwrap().kind,
            MediaKind::Photo,
            "the extension's case must not matter"
        );
        assert_eq!(
            inspect_fixture(Path::new("/tmp/film.mp4")).unwrap().kind,
            MediaKind::Video
        );
        assert_eq!(
            inspect_fixture(Path::new("/tmp/song.flac")).unwrap().kind,
            MediaKind::Music
        );
        assert!(
            inspect_fixture(Path::new("/tmp/film.mp4"))
                .unwrap()
                .plays_natively()
        );
        // Only the decoding path plays it.
        let decoded = inspect_fixture(Path::new("/tmp/film.mkv")).unwrap();
        assert_eq!(decoded.kind, MediaKind::Video);
        assert!(!decoded.plays_natively());
        let raw_aac = inspect_fixture(Path::new("/tmp/song.aac")).unwrap();
        assert_eq!(raw_aac.content_type, "audio/aac");
        assert!(inspect_fixture(Path::new("/tmp/notes.txt")).is_err());
        assert!(inspect_fixture(Path::new("/tmp/notes")).is_err());
    }

    #[test]
    fn folder_with_media_name_refused() {
        let folder = crate::identity::test_store("folder").join("film.mp4");
        std::fs::create_dir_all(&folder).unwrap();
        let inspected = MediaFile::inspect(&folder);
        std::fs::remove_dir_all(folder.parent().unwrap()).unwrap();
        assert!(inspected.is_err(), "{inspected:?}");
    }

    /// A Chromecast plays a file's first audio track and no subtitle.
    #[test]
    fn chosen_tracks_are_decoded_here() {
        let mut film = inspect_fixture(Path::new("/tmp/film.mp4")).unwrap();
        film.tracks.audio = Some(1);
        assert!(!film.plays_natively());
        film.tracks = nd_core::media::TrackChoice {
            subtitle: Some(nd_core::media::Subtitle::Track(0)),
            ..Default::default()
        };
        assert!(!film.plays_natively());
        film.tracks = nd_core::media::TrackChoice::default();
        assert!(film.plays_natively());
    }

    /// A Chromecast draws a subtitle sent as text, never one of pictures,
    /// and plays only a file's first sound.
    #[test]
    fn cast_fetches_text_subtitles() {
        use nd_core::media::{Subtitle, TrackChoice};
        let mut film = inspect_fixture(Path::new("/tmp/film.mp4")).unwrap();
        film.tracks = TrackChoice {
            subtitle: Some(Subtitle::File("/tmp/film.srt".into())),
            ..TrackChoice::default()
        };
        assert!(film.cast_fetches());
        assert!(
            !film.plays_natively(),
            "a DLNA television draws no text track"
        );
        film.tracks.subtitle = Some(Subtitle::Track(0));
        assert!(!film.cast_fetches(), "a subtitle of pictures is drawn here");
        film.text_subtitle = true;
        assert!(film.cast_fetches());
        film.tracks.audio = Some(1);
        assert!(!film.cast_fetches());
        let decoded = inspect_fixture(Path::new("/tmp/film.mkv")).unwrap();
        assert!(!decoded.cast_fetches());
    }

    #[test]
    fn title_drops_the_extension() {
        let file = inspect_fixture(Path::new("/tmp/Sunset at the lake.jpg")).unwrap();
        assert_eq!(file.title(), "Sunset at the lake");
    }
}
