//! Where the application keeps its files, and atomic private writes there.

use std::path::{Path, PathBuf};

/// An XDG base directory.
#[derive(Clone, Copy, Debug)]
pub enum BaseDir {
    Config,
    Data,
    State,
}

/// This application's directory under `base`: `$XDG_*_HOME/bignetscreen`,
/// or the default under `$HOME`.
pub fn app_dir(base: BaseDir) -> Option<PathBuf> {
    let home = match base {
        BaseDir::Config => big_os_kit::settings::config_home_checked(),
        BaseDir::Data => big_os_kit::settings::data_home_checked(),
        BaseDir::State => big_os_kit::settings::state_home_checked(),
    };
    home.map(|dir| dir.join("bignetscreen"))
}

/// Replaces `path` with `contents`, readable by its owner only. A directory
/// this creates is one only its owner can open; an existing one keeps its mode.
///
/// Everything written here is program state (settings, a portal token,
/// remembered receivers, firewall leases): the rename keeps the file whole,
/// and a power cut costs at most the last change, so nothing is synced.
///
/// # Errors
///
/// `InvalidInput` when `path` has no parent, otherwise the failure to create
/// the directory, write the new file or rename it.
pub fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    create_private_dir(path.parent().ok_or(std::io::ErrorKind::InvalidInput)?)?;
    big_os_kit::storage::atomic_write_private(path, contents)
}

/// Creates `path` and what is missing above it, for its owner only; what is
/// there already keeps its mode.
///
/// # Errors
///
/// The failure to create a directory.
pub fn create_private_dir(path: &Path) -> std::io::Result<()> {
    let mut dir = std::fs::DirBuilder::new();
    dir.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        dir.mode(0o700);
    }
    dir.create(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replacement_is_private_and_complete() {
        let dir = std::env::temp_dir().join(format!("nd-private-write-{}", std::process::id()));
        let path = dir.join("token");
        write_private(&path, b"old").unwrap();
        write_private(&path, b"new secret").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new secret");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
