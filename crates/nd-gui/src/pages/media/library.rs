//! Where the files on the media page come from: the standard folder for each
//! kind, and the files or folder picked in the desktop's chooser.
//!
//! Scanning and inspection read the disk, so the page runs them on blocking
//! threads; only [`open_file_dialog`] runs on the GTK thread.

use super::MediaMsg;
use crate::{tr, tr_n};
use big_os_kit::settings::{UserDir, home_dir, user_dir};
use nd_core::media::MediaKind;
use nd_service::MediaFile;
use relm4::gtk::{self, prelude::*};
use std::path::{Path, PathBuf};

/// The most files the grid shows, newest first.
pub(super) const GRID_LIMIT: usize = 60;

/// The playable files among `paths`, a folder standing for the files directly
/// in it, and a reason for each one refused. Stops at the queue's file limit.
pub(super) fn inspect_paths(paths: Vec<PathBuf>) -> (Vec<MediaFile>, Vec<String>) {
    let mut files = Vec::new();
    let mut refused = Vec::new();
    let mut inspected = 0;
    for path in paths {
        let candidates = if path.is_dir() {
            folder_files(&path, &mut refused)
        } else {
            vec![path]
        };
        for candidate in candidates {
            if inspected == nd_core::media::MAX_FILES {
                refused.push(too_many_files());
                return (files, refused);
            }
            inspected += 1;
            // The service takes paths as D-Bus strings, which are UTF-8.
            if candidate.to_str().is_none() {
                refused.push(
                    tr!("{}: a file with this name cannot be sent. Rename it and try again.")
                        .replace("{}", &candidate.display().to_string()),
                );
                continue;
            }
            match MediaFile::inspect(&candidate) {
                Ok(file) => files.push(file),
                Err(_) if !MediaFile::names_media(&candidate) => refused.push(
                    tr!("{}: this is not a photo, video or music file that can be sent.")
                        .replace("{}", &candidate.display().to_string()),
                ),
                Err(reason) => refused.push(format!("{}: {reason}", candidate.display())),
            }
        }
    }
    (files, refused)
}

/// The media files directly in `folder`, by name, up to one past the queue's
/// limit; what was left out goes to `refused`.
fn folder_files(folder: &Path, refused: &mut Vec<String>) -> Vec<PathBuf> {
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(err) => {
            tracing::warn!(folder = %folder.display(), %err, "could not list a folder");
            refused.push(
                tr!("{}: this folder could not be opened. Check that you have permission to read it.")
                    .replace("{}", &folder.display().to_string()),
            );
            return Vec::new();
        }
    };
    let mut paths: Vec<_> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .take(64 * nd_core::media::MAX_FILES)
        .collect();
    let listed = paths.len();
    paths.retain(|path| MediaFile::names_media(path));
    let skipped = listed - paths.len();
    if skipped > 0 {
        refused.push(
            tr_n!(
                "{folder}: {} file that is not a photo, video or music was left out.",
                "{folder}: {} files that are not photos, videos or music were left out.",
                skipped
            )
            .replace("{}", &skipped.to_string())
            .replace("{folder}", &folder.display().to_string()),
        );
    }
    // Sorted before the queue limit applies, so a large folder contributes
    // its first files by name rather than arbitrary ones.
    paths.sort();
    paths.truncate(nd_core::media::MAX_FILES + 1);
    paths
}

/// Why files past the queue's limit were left out.
pub(super) fn too_many_files() -> String {
    let limit = nd_core::media::MAX_FILES;
    tr_n!(
        "Select up to {} file at a time.",
        "Select up to {} files at a time.",
        limit
    )
    .replace("{}", &limit.to_string())
}

/// Lists the standard folder for this kind of file.
pub(super) fn scan_library(
    kind: MediaKind,
    cancel: &std::sync::atomic::AtomicBool,
) -> Vec<MediaFile> {
    let Some(directory) = user_directory(kind) else {
        return Vec::new();
    };
    let files: Vec<(std::time::SystemTime, MediaFile)> = std::fs::read_dir(&directory)
        .into_iter()
        .flatten()
        .flatten()
        .take_while(|_| !cancel.load(std::sync::atomic::Ordering::Relaxed))
        .filter_map(|entry| {
            let path = entry.path();
            if path.to_str().is_none() || !path.is_file() {
                return None;
            }
            let file = MediaFile::inspect(&path).ok()?;
            if file.kind != kind {
                return None;
            }
            let modified = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            Some((modified, file))
        })
        // Newest first, keeping only what the grid shows: the photo taken
        // this afternoon is the one being shown to the room.
        .fold(Vec::with_capacity(GRID_LIMIT + 1), |mut newest, entry| {
            newest.push(entry);
            newest.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
            newest.truncate(GRID_LIMIT);
            newest
        });
    files.into_iter().map(|(_, file)| file).collect()
}

/// The XDG folder for this kind of file, falling back to the home directory.
pub(super) fn user_directory(kind: MediaKind) -> Option<PathBuf> {
    let directory = match kind {
        MediaKind::Photo => user_dir(UserDir::Pictures),
        MediaKind::Video => user_dir(UserDir::Videos),
        MediaKind::Music => user_dir(UserDir::Music),
    };
    directory.or_else(home_dir)
}

/// Opens the desktop's file chooser.
pub(super) fn open_file_dialog(
    root: &impl IsA<gtk::Widget>,
    sender: relm4::Sender<MediaMsg>,
    folder: bool,
) {
    use big_gtk_kit::file_dialog::{self, FileRequest};
    let window = root.root().and_downcast::<gtk::Window>();
    let request = if folder {
        FileRequest::select_folder().titled(tr!("Choose a folder"))
    } else {
        FileRequest::open_files().titled(tr!("Choose files"))
    };
    file_dialog::present_multiple(window.as_ref(), request, move |answer| {
        let paths = file_dialog::local_paths(answer);
        if !paths.is_empty() {
            sender.emit(MediaMsg::Picked(paths));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn full_folder_fills_the_queue() {
        let folder = std::env::temp_dir().join(format!("bignetscreen-full-{}", std::process::id()));
        std::fs::create_dir_all(&folder).expect("fixture folder");
        std::fs::write(folder.join("notes.txt"), b"x").expect("fixture file");
        for photo in 0..nd_core::media::MAX_FILES {
            std::fs::write(folder.join(format!("{photo}.jpg")), b"x").expect("fixture file");
        }
        let (files, refused) = inspect_paths(vec![folder.clone()]);
        std::fs::remove_dir_all(folder).expect("fixture folder");
        assert_eq!(files.len(), nd_core::media::MAX_FILES);
        assert_eq!(refused.len(), 1, "{refused:?}");
    }

    #[test]
    fn folder_says_what_it_left_out() {
        let folder =
            std::env::temp_dir().join(format!("bignetscreen-names-{}", std::process::id()));
        std::fs::create_dir_all(&folder).expect("fixture folder");
        let bad = folder.join(std::ffi::OsStr::from_bytes(b"f\xe9rias.jpg"));
        std::fs::write(&bad, b"x").expect("fixture file");
        std::fs::write(folder.join("good.jpg"), b"x").expect("fixture file");
        for document in ["notes.txt", "list.pdf"] {
            std::fs::write(folder.join(document), b"x").expect("fixture file");
        }

        let (files, refused) = inspect_paths(vec![folder.clone()]);
        std::fs::remove_dir_all(&folder).expect("remove fixture");
        assert_eq!(files.len(), 1);
        assert_eq!(refused.len(), 2, "one line for both documents: {refused:?}");
        let documents = tr_n!(
            "{folder}: {} file that is not a photo, video or music was left out.",
            "{folder}: {} files that are not photos, videos or music were left out.",
            2_usize
        );
        let folder = folder.display().to_string();
        let documents = documents.replace("{}", "2").replace("{folder}", &folder);
        assert_eq!(refused[0], documents);
        assert!(refused[1].contains("rias.jpg"), "{refused:?}");
    }
}
