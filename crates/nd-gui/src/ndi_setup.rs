//! Optional runtime installation. No vendor code is shipped with the app.

use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Stdio;

use tokio::process::Command;

const INSTALL_SCRIPT: &str = include_str!("install_ndi.sh");
const TOOLS: [&str; 5] = [
    "/usr/bin/bash",
    "/usr/bin/pkexec",
    "/usr/bin/pacman",
    "/usr/bin/systemctl",
    "/usr/bin/timeout",
];
pub const AUR_URL: &str = "https://aur.archlinux.org/packages/ndi-sdk";
pub const GUIDE_URL: &str = "https://ndi.video/for-developers/ndi-sdk/";

fn arch_based(os_release: &str) -> bool {
    os_release.lines().any(|line| {
        let Some((key, value)) = line.split_once('=') else {
            return false;
        };
        matches!(key.trim(), "ID" | "ID_LIKE")
            && value
                .trim()
                .trim_matches(['\'', '"'])
                .split_whitespace()
                .any(|id| matches!(id, "arch" | "biglinux" | "bigcommunity" | "manjaro"))
    })
}

/// Whether the script can run on a system with this `os_release` and these
/// tools, outside a sandbox. Never as root: it builds what it downloads.
fn installable(
    root: bool,
    sandboxed: bool,
    os_release: &str,
    has_tool: impl Fn(&str) -> bool,
) -> bool {
    // The current AUR ndi-sdk recipe supports x86_64 only.
    cfg!(target_arch = "x86_64")
        && !root
        && !sandboxed
        && arch_based(os_release)
        && TOOLS.into_iter().all(has_tool)
}

pub async fn can_install() -> bool {
    tokio::task::spawn_blocking(|| {
        let Ok(process) = std::fs::metadata("/proc/self") else {
            return false;
        };
        std::fs::read_to_string("/etc/os-release")
            .or_else(|_| std::fs::read_to_string("/usr/lib/os-release"))
            .is_ok_and(|release| {
                installable(
                    process.uid() == 0,
                    nd_core::is_sandboxed(),
                    &release,
                    |path| Path::new(path).is_file(),
                )
            })
    })
    .await
    .unwrap_or(false)
}

pub async fn install() -> Result<(), String> {
    // GNU timeout bounds the entire subprocess group, not just our wait.
    let mut installer = Command::new("/usr/bin/timeout");
    installer.args([
        "--signal=TERM",
        "--kill-after=10s",
        "30m",
        "/usr/bin/bash",
        "--noprofile",
        "--norc",
        "-c",
        INSTALL_SCRIPT,
    ]);
    run_installer(can_install().await, installer).await
}

async fn run_installer(installable: bool, mut installer: Command) -> Result<(), String> {
    if !installable {
        return Err("Automatic NDI installation is unavailable on this system".into());
    }
    let mut child = installer
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| error.to_string())?;
    let stdout = child.stdout.take().ok_or("installer stdout unavailable")?;
    let stderr = child.stderr.take().ok_or("installer stderr unavailable")?;
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(31 * 60), async {
        tokio::join!(child.wait(), read_log_tail(stdout), read_log_tail(stderr))
    })
    .await
    .map_err(|_| "NDI installation exceeded its deadline".to_string())?;
    let (status, stdout, stderr) = outcome;
    let status = status.map_err(|error| error.to_string())?;
    let stdout = stdout.map_err(|error| error.to_string())?;
    let stderr = stderr.map_err(|error| error.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "{}\n{}\n{}",
            status,
            String::from_utf8_lossy(&stdout),
            String::from_utf8_lossy(&stderr)
        ))
    }
}

/// Drain both pipes continuously while retaining a bounded diagnostic tail.
async fn read_log_tail<R: tokio::io::AsyncRead + Unpin>(mut reader: R) -> std::io::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    const LIMIT: usize = 4096;
    let mut tail = Vec::with_capacity(LIMIT);
    let mut chunk = [0u8; LIMIT];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            return Ok(tail);
        }
        let discard = (tail.len() + n).saturating_sub(LIMIT);
        tail.drain(..discard);
        tail.extend_from_slice(&chunk[..n]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn installer_output_retention_is_bounded() {
        let mut data = vec![b'a'; 1024 * 1024];
        data.extend_from_slice(b"END");
        let tail = read_log_tail(data.as_slice()).await.unwrap();
        assert_eq!(tail.len(), 4096);
        assert!(tail.ends_with(b"END"));
        assert!(read_log_tail(&b""[..]).await.unwrap().is_empty());
    }

    #[test]
    fn unfit_systems_are_refused() {
        let offered = |root, sandboxed, missing| {
            installable(root, sandboxed, "ID=arch", |tool| tool != missing)
        };
        assert_eq!(offered(false, false, ""), cfg!(target_arch = "x86_64"));
        assert!(!offered(true, false, ""));
        assert!(!offered(false, true, ""));
        for tool in TOOLS {
            assert!(!offered(false, false, tool), "{tool}");
        }
        assert!(!installable(false, false, "ID=debian", |_| true));
    }

    /// The command stands for the installer, which no test may start.
    #[tokio::test]
    async fn installer_runs_only_where_offered() {
        let harmless = || Command::new("true");
        assert!(run_installer(false, harmless()).await.is_err());
        assert_eq!(run_installer(true, harmless()).await, Ok(()));
    }

    #[tokio::test]
    async fn failed_installer_says_why() {
        let mut failing = Command::new("sh");
        failing.args(["-c", "echo built; echo no network >&2; exit 3"]);
        let failure = run_installer(true, failing).await;
        assert_eq!(failure, Err("exit status: 3\nbuilt\n\nno network\n".into()));
    }

    #[test]
    fn installer_targets_arch_family_only() {
        for release in [
            "ID=arch",
            "ID=biglinux",
            "ID=bigcommunity\nID_LIKE=arch",
            "ID=endeavouros\nID_LIKE=\"arch\"",
            "ID=example\nID_LIKE='arch manjaro'",
        ] {
            assert!(arch_based(release), "{release}");
        }
        for release in [
            "ID=ubuntu\nID_LIKE=debian",
            "ID=fedora",
            "NAME=arch\nID=debian",
            "ID=archlinux-fake",
            "",
        ] {
            assert!(!arch_based(release), "{release}");
        }
    }
}
