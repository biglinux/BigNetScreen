//! Which device answers for each Cast receiver, remembered on first use.
//!
//! Trust on first use, as VLC does with a Chromecast: the first connection to
//! a receiver records the key that proved its identity, and a later
//! connection that proves a different key, or stops proving one, is
//! refused. VLC remembers the TLS key; a Chromecast rotates that every two
//! days, so what is remembered here is the device key from DeviceAuth (see
//! `cast::device_auth`), which stays with the hardware.
//!
//! This does not establish that the first device was genuine, only that it
//! is still the same one. Receivers are keyed by the identity the person
//! chose from discovery, not by anything the device says about itself: an
//! impostor at the same address may name itself anything.

use std::fs::File;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use nd_core::{NdError, Result};

/// The token the interface turns into a sentence (`describe_refusal`).
pub const IDENTITY_CHANGED: &str = "receiver-identity-changed";

/// How the refusal of a receiver that has a remembered key and did not answer
/// in time ends: nothing says it is another device.
pub const IDENTITY_UNANSWERED: &str = "the receiver did not answer in time, try again";

/// Whether `error` is the refusal of a receiver that proved another identity.
pub fn refused_for_identity(error: &str) -> bool {
    error.ends_with(IDENTITY_CHANGED)
}

/// Receivers remembered; past this the oldest are forgotten.
const MAX_REMEMBERED: usize = 256;

/// Serialises read-modify-write of the store at `path` between sessions, and
/// between the window that forgets a receiver and the service that remembers
/// one, until the file returned is dropped. The store itself is replaced on each
/// write, so the lock is on a file beside it. Blocks.
fn hold_store(path: &Path) -> Result<File> {
    let hold = || {
        let folder = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(folder)?;
        let beside = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path.with_added_extension("lock"))?;
        beside.lock()?;
        Ok::<_, std::io::Error>(beside)
    };
    hold().map_err(|err| {
        NdError::Protocol(format!(
            "the remembered receiver identities could not be locked: {err}"
        ))
    })
}

/// The test build's store for `receiver`: a folder of this process for each
/// receiver, which the test that connects to it removes. Tests that connect to
/// a local receiver must not touch the real file.
#[cfg(test)]
fn store_path(receiver: &str) -> Option<PathBuf> {
    Some(test_store(receiver).join("cast-receivers"))
}

#[cfg(test)]
pub(crate) fn test_store(receiver: &str) -> PathBuf {
    let name: String = receiver
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    // Beside the test binary, in the build tree, rather than a shared temp
    // folder another user could plant the name in first.
    std::env::current_exe()
        .expect("the test binary's path")
        .with_file_name(format!("nd-cast-identity-{}-{name}", std::process::id()))
}

#[cfg(not(test))]
fn store_path(_receiver: &str) -> Option<PathBuf> {
    nd_core::persistence::app_dir(nd_core::persistence::BaseDir::Data)
        .map(|dir| dir.join("cast-receivers"))
}

/// Accepts the receiver when it proves the key it proved before, and
/// remembers the key of one seen for the first time.
///
/// # Errors
///
/// The receiver proved another key or none ([`IDENTITY_CHANGED`]), or the store
/// cannot be read or written.
pub fn check_and_remember(receiver: &str, device_key: Option<&[u8]>) -> Result<()> {
    let Some(path) = store_path(receiver) else {
        tracing::warn!("no data directory; the receiver's identity cannot be remembered");
        return Ok(());
    };
    check_in(&path, receiver, device_key)
}

/// Judges a receiver that left the identity challenge unanswered: refused
/// when it proved a key before, which is asked again on the next connection,
/// and accepted without a check when it never did.
///
/// # Errors
///
/// A key is remembered for `receiver` ([`IDENTITY_UNANSWERED`]), or the store
/// cannot be read.
pub(crate) fn check_silent(receiver: &str) -> Result<()> {
    let Some(path) = store_path(receiver) else {
        return Ok(());
    };
    if known_key(&read_store(&path)?, receiver).is_some() {
        return Err(NdError::Protocol(format!(
            "the receiver's identity could not be checked: {IDENTITY_UNANSWERED}"
        )));
    }
    tracing::warn!("the receiver did not answer the identity check; nothing to remember");
    Ok(())
}

/// Forgets the key remembered for `receiver`, so that whichever device
/// answers next is remembered in its place. The person's decision, after the
/// receiver was refused for [`IDENTITY_CHANGED`].
///
/// # Errors
///
/// The store cannot be read or written.
pub fn forget(receiver: &str) -> Result<()> {
    match store_path(receiver) {
        Some(path) => forget_in(&path, receiver),
        None => Ok(()),
    }
}

fn forget_in(path: &Path, receiver: &str) -> Result<()> {
    if known_key(&read_store(path)?, receiver).is_none() {
        return Ok(());
    }
    let _held = hold_store(path)?;
    let text = read_store(path)?;
    let name = nd_core::secret::hex(receiver.as_bytes());
    let kept: String = text
        .lines()
        .filter(|line| line.split_once(' ').is_none_or(|(n, _)| n != name))
        .map(|line| format!("{line}\n"))
        .collect();
    nd_core::persistence::write_private(path, kept.as_bytes()).map_err(|err| {
        NdError::Protocol(format!(
            "the receiver's identity could not be forgotten: {err}"
        ))
    })
}

fn read_store(path: &Path) -> Result<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        // Unreadable is not empty: treating it so would trust any device again.
        Err(err) => Err(NdError::Protocol(format!(
            "the remembered receiver identities could not be read: {err}"
        ))),
    }
}

fn check_in(path: &Path, receiver: &str, device_key: Option<&[u8]>) -> Result<()> {
    // Only remembering a new key writes. The store is replaced atomically, so
    // a check reads it without waiting behind another receiver's write; a
    // write takes the lock and decides again on a fresh read.
    if remembered(&read_store(path)?, receiver, device_key)?.is_none() {
        return Ok(());
    }
    let _held = hold_store(path)?;
    let Some(contents) = remembered(&read_store(path)?, receiver, device_key)? else {
        return Ok(());
    };
    nd_core::persistence::write_private(path, contents.as_bytes()).map_err(|err| {
        NdError::Protocol(format!(
            "the receiver's identity could not be remembered: {err}"
        ))
    })?;
    tracing::info!("remembered the receiver's identity key");
    Ok(())
}

/// The key the store's `text` holds for `receiver`, in hexadecimal.
fn known_key<'a>(text: &'a str, receiver: &str) -> Option<&'a str> {
    let name = nd_core::secret::hex(receiver.as_bytes());
    text.lines()
        .filter_map(|line| line.split_once(' '))
        .find_map(|(n, key)| (n == name).then_some(key))
}

/// The verdict on `receiver` against the store's `text`: an error when the
/// device proves another key or none after proving one, the new store
/// contents when its key is to be remembered, and `None` when nothing changes.
fn remembered(text: &str, receiver: &str, device_key: Option<&[u8]>) -> Result<Option<String>> {
    match (known_key(text, receiver), device_key) {
        (Some(known), Some(key)) if known == nd_core::secret::hex(key) => Ok(None),
        (Some(_), Some(_)) => Err(NdError::Protocol(format!(
            "the device answering for this receiver proved a different identity key \
             than the first time, as an impostor would, or a speaker group now led by \
             another speaker: {IDENTITY_CHANGED}"
        ))),
        // A device that proved itself before cannot drop the proof: that is
        // how an impostor would get around the check.
        (Some(_), None) => Err(NdError::Protocol(format!(
            "the device answering for this receiver no longer proves its identity: \
             {IDENTITY_CHANGED}"
        ))),
        (None, None) => {
            tracing::warn!("the receiver did not prove its identity; nothing to remember");
            Ok(None)
        }
        (None, Some(key)) => {
            let name = nd_core::secret::hex(receiver.as_bytes());
            let key = nd_core::secret::hex(key);
            let mut entries: Vec<(&str, &str)> =
                text.lines().filter_map(|l| l.split_once(' ')).collect();
            entries.push((&name, &key));
            let skip = entries.len().saturating_sub(MAX_REMEMBERED);
            let mut contents = String::new();
            for (n, k) in &entries[skip..] {
                contents.push_str(n);
                contents.push(' ');
                contents.push_str(k);
                contents.push('\n');
            }
            Ok(Some(contents))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A store folder of one test's own, removed when the test ends.
    struct Store(PathBuf);

    impl Drop for Store {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn store(name: &str) -> (Store, PathBuf) {
        let dir = test_store(name);
        let path = dir.join("cast-receivers");
        (Store(dir), path)
    }

    #[test]
    fn check_waits_only_to_write() {
        let (_store, path) = store("no-wait");
        check_in(&path, "tv", Some(b"key")).unwrap();
        // Another receiver is mid-write.
        let _held = hold_store(&path).unwrap();
        let (done, checked) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send((
                check_in(&path, "tv", Some(b"key")).is_ok(),
                check_in(&path, "other", None).is_ok(),
            ));
        });
        assert_eq!(
            checked.recv_timeout(std::time::Duration::from_secs(5)),
            Ok((true, true))
        );
    }

    /// The window and the service each rewrite the store in a process of its
    /// own: the one that waits must not write back what it read before.
    #[test]
    fn concurrent_writes_keep_every_receiver() {
        use std::time::Duration;
        let (_store, path) = store("two-writers");
        check_in(&path, "forgotten", Some(b"key")).unwrap();
        for forgetting in [false, true] {
            let held = hold_store(&path).unwrap();
            let (done, written) = std::sync::mpsc::channel();
            let ours = path.clone();
            std::thread::spawn(move || {
                let _ = done.send(if forgetting {
                    forget_in(&ours, "forgotten")
                } else {
                    check_in(&ours, "remembered", Some(b"key"))
                });
            });
            let early = written.recv_timeout(Duration::from_millis(200));
            assert!(early.is_err(), "wrote while the store was held");
            // What the other process writes meanwhile.
            let name = nd_core::secret::hex(format!("other-{forgetting}").as_bytes());
            let text = read_store(&path).unwrap() + &format!("{name} 6b6579\n");
            nd_core::persistence::write_private(&path, text.as_bytes()).unwrap();
            drop(held);
            written
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap();
        }
        let text = read_store(&path).unwrap();
        for known in ["remembered", "other-false", "other-true"] {
            assert!(known_key(&text, known).is_some(), "{known} was lost");
        }
        assert!(known_key(&text, "forgotten").is_none());
    }

    #[test]
    fn only_first_key_is_accepted() {
        let (_store, path) = store("tofu");
        check_in(&path, "tv._googlecast._tcp.local.", Some(b"key-a")).unwrap();
        check_in(&path, "tv._googlecast._tcp.local.", Some(b"key-a")).unwrap();
        let changed = check_in(&path, "tv._googlecast._tcp.local.", Some(b"key-b")).unwrap_err();
        assert!(changed.to_string().ends_with(IDENTITY_CHANGED));
        let dropped = check_in(&path, "tv._googlecast._tcp.local.", None).unwrap_err();
        assert!(dropped.to_string().ends_with(IDENTITY_CHANGED));
        // Another receiver is its own first use.
        check_in(&path, "other._googlecast._tcp.local.", Some(b"key-b")).unwrap();
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    /// Read as empty, it would trust any device again.
    #[test]
    fn unreadable_store_refuses_receivers() {
        let (_store, path) = store("unreadable");
        std::fs::create_dir_all(&path).unwrap();
        assert!(check_in(&path, "tv", Some(b"key")).is_err());
        assert!(check_in(&path, "tv", None).is_err());
        assert!(forget_in(&path, "tv").is_err());
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, b"\xff\xfe").unwrap();
        assert!(check_in(&path, "tv", Some(b"key")).is_err());
    }

    #[test]
    fn forgotten_receiver_pins_next_key() {
        let (_store, path) = store("forget");
        check_in(&path, "tv", Some(b"key-a")).unwrap();
        check_in(&path, "other", Some(b"key-a")).unwrap();
        forget_in(&path, "tv").unwrap();
        check_in(&path, "tv", Some(b"key-b")).unwrap();
        check_in(&path, "tv", Some(b"key-a")).unwrap_err();
        // The other receiver keeps its key.
        check_in(&path, "other", Some(b"key-b")).unwrap_err();
        // Nothing to forget is not an error.
        forget_in(&path, "never-seen").unwrap();
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn unproved_receiver_stays_unknown() {
        let (_store, path) = store("none");
        check_in(&path, "tv", None).unwrap();
        assert!(!path.exists());
        check_in(&path, "tv", Some(b"key-a")).unwrap();
        check_in(&path, "tv", Some(b"key-a")).unwrap();
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn store_evicts_the_oldest() {
        let (_store, path) = store("bound");
        for i in 0..=MAX_REMEMBERED {
            check_in(&path, &format!("tv-{i}"), Some(b"key")).unwrap();
        }
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), MAX_REMEMBERED);
        let first = format!("{} ", nd_core::secret::hex(b"tv-0"));
        assert!(!text.lines().any(|line| line.starts_with(&first)));
        // Forgotten, so a new key is a first use again.
        check_in(&path, "tv-0", Some(b"other")).unwrap();
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
