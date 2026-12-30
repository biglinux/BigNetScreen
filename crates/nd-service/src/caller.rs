//! Which program sent a call to the service: BigNetScreen's window, or
//! anything else on the session bus.
//!
//! The bus names the sender's process (`GetConnectionCredentials`), and the
//! window is the `bignetscreen` executable in the directory the service runs
//! from. A caller that cannot be identified is not the window. [`crate::dbus`]
//! asks this for each Cast, and `nd_capture::select_backend_for` makes the
//! desktop portal ask the person for any other caller. It also refuses
//! `ForgetIdentity` to them. SECURITY.md says what this does not protect from.

use std::ffi::OsStr;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use nd_capture::Requester;
use zbus::fdo::ConnectionCredentials;

/// The window's executable, installed beside `bignetscreend`.
const WINDOW_EXECUTABLE: &str = "bignetscreen";

pub(crate) async fn requester(
    header: &zbus::message::Header<'_>,
    connection: &zbus::Connection,
) -> Requester {
    let credentials = async {
        let sender = header.sender().ok_or("the call has no sender")?;
        let bus = zbus::fdo::DBusProxy::new(connection)
            .await
            .map_err(|err| err.to_string())?;
        bus.get_connection_credentials(sender.clone().into())
            .await
            .map_err(|err| err.to_string())
    }
    .await;
    requester_from(credentials, std::env::current_exe())
}

fn requester_from(
    credentials: Result<ConnectionCredentials, String>,
    service: std::io::Result<PathBuf>,
) -> Requester {
    let identified = credentials
        .and_then(|credentials| caller_executable(&credentials))
        .and_then(|caller| Ok((caller, service.map_err(|err| err.to_string())?)));
    match identified {
        Ok((caller, service)) if is_window_executable(&caller, &service) => Requester::Window,
        Ok(_) => Requester::Other,
        Err(err) => {
            tracing::info!(
                ?err,
                "the caller could not be identified; it is not the window"
            );
            Requester::Other
        }
    }
}

/// The executable of the process the bus vouches for. A pidfd pins it while
/// the executable is read; a bare pid (Linux before 6.5) can be reused once
/// the caller exits.
fn caller_executable(credentials: &ConnectionCredentials) -> Result<PathBuf, String> {
    let Some(pidfd) = credentials.process_fd() else {
        let pid = credentials
            .process_id()
            .ok_or("the bus named no process for the caller")?;
        return read_executable(pid);
    };
    read_while_alive(|| pidfd_pid(pidfd.as_fd()), read_executable)
}

/// What `read` finds under the pid, which named the caller during the read
/// only if the caller still lives after it.
fn read_while_alive(
    caller: impl Fn() -> Result<u32, String>,
    read: impl FnOnce(u32) -> Result<PathBuf, String>,
) -> Result<PathBuf, String> {
    let executable = read(caller()?)?;
    caller().map_err(|_| "the caller exited while being identified")?;
    Ok(executable)
}

/// The pid behind a pidfd, from its fdinfo: -1 once the process has exited, 0
/// when it is outside this pid namespace (a Flatpak sandbox).
fn pidfd_pid(pidfd: BorrowedFd<'_>) -> Result<u32, String> {
    let fdinfo = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", pidfd.as_raw_fd()))
        .map_err(|err| format!("the caller's pidfd: {err}"))?;
    let pid = fdinfo
        .lines()
        .find_map(|line| line.strip_prefix("Pid:"))
        .ok_or("the caller's fd is not a pidfd")?
        .trim();
    match pid.parse::<u32>() {
        Ok(pid) if pid > 0 => Ok(pid),
        _ => Err(format!(
            "the caller's process is not visible here (pid {pid})"
        )),
    }
}

fn read_executable(pid: u32) -> Result<PathBuf, String> {
    std::fs::read_link(format!("/proc/{pid}/exe"))
        .map_err(|err| format!("the executable of process {pid}: {err}"))
}

/// Both paths come from the kernel already resolved. A window whose binary an
/// upgrade replaced while it ran reads with ` (deleted)` appended; only who can
/// write the service's directory can put a file there.
fn is_window_executable(caller: &Path, service: &Path) -> bool {
    let Some(directory) = service.parent() else {
        return false;
    };
    let caller = caller.as_os_str().as_bytes();
    let caller = caller.strip_suffix(b" (deleted)").unwrap_or(caller);
    Path::new(OsStr::from_bytes(caller)) == directory.join(WINDOW_EXECUTABLE)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    const SERVICE: &str = "/usr/bin/bignetscreend";

    #[test]
    fn window_beside_service_is_window() {
        let service = Path::new(SERVICE);
        assert!(is_window_executable(
            Path::new("/usr/bin/bignetscreen"),
            service
        ));
        assert!(is_window_executable(
            Path::new("/usr/bin/bignetscreen (deleted)"),
            service
        ));
        // A checkout runs both from its build tree.
        assert!(is_window_executable(
            Path::new("/src/target/debug/bignetscreen"),
            Path::new("/src/target/debug/bignetscreend")
        ));
    }

    #[test]
    fn other_programs_ask_the_desktop() {
        let service = Path::new(SERVICE);
        for caller in [
            "/usr/bin/bignetscreenctl",
            "/usr/bin/gdbus",
            "/home/someone/bin/bignetscreen",
            "/usr/bin/bignetscreen-other",
            "/usr/bin/bignetscreen (deleted) (deleted)",
        ] {
            assert!(
                !is_window_executable(Path::new(caller), service),
                "{caller}"
            );
        }
        assert!(!is_window_executable(
            Path::new("/usr/bin/bignetscreen"),
            Path::new("/")
        ));
        let this_test = ConnectionCredentials::default().set_process_id(std::process::id());
        assert_eq!(
            requester_from(Ok(this_test), Ok(PathBuf::from(SERVICE))),
            Requester::Other
        );
    }

    #[test]
    fn unidentified_caller_asks_the_desktop() {
        let window = || Ok(PathBuf::from(SERVICE));
        assert_eq!(
            requester_from(Err("the bus refused".into()), window()),
            Requester::Other
        );
        assert_eq!(
            requester_from(Ok(ConnectionCredentials::default()), window()),
            Requester::Other
        );
        // Above the kernel's pid limit (2^22), so never a live process.
        let unknown = ConnectionCredentials::default().set_process_id(u32::MAX);
        assert_eq!(requester_from(Ok(unknown), window()), Requester::Other);
        let this_test = ConnectionCredentials::default().set_process_id(std::process::id());
        assert_eq!(
            requester_from(Ok(this_test), Err(std::io::Error::other("no exe"))),
            Requester::Other
        );
    }

    #[test]
    fn the_pid_names_its_executable() {
        let this_test = ConnectionCredentials::default().set_process_id(std::process::id());
        assert_eq!(
            caller_executable(&this_test).unwrap(),
            std::env::current_exe().unwrap()
        );
    }

    #[test]
    fn caller_gone_midway_is_refused() {
        let alive = Cell::new(true);
        let caller = || alive.get().then_some(7).ok_or("gone".to_string());
        let window = || Ok(PathBuf::from("/usr/bin/bignetscreen"));
        assert_eq!(read_while_alive(caller, |_| window()), window());
        let reused = read_while_alive(caller, |_| {
            alive.set(false);
            window()
        });
        assert!(reused.is_err(), "{reused:?}");
    }

    /// Runs this test's own program under each name, waiting to be let go.
    #[test]
    fn only_the_window_beside_the_service_is_the_window() {
        const NAME: &str = "caller::tests::only_the_window_beside_the_service_is_the_window";
        const WAITING: &str = "BNS_TEST_WAITING_CALLER";
        if std::env::var_os(WAITING).is_some() {
            std::io::stdin().read_line(&mut String::new()).unwrap();
            return;
        }
        let tests = std::env::current_exe().unwrap();
        let directory = tests.with_file_name(format!("callers-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let service = directory.join("bignetscreend");
        let asked = [WINDOW_EXECUTABLE, "bignetscreenctl"].map(|name| {
            let program = directory.join(name);
            std::fs::hard_link(&tests, &program).unwrap();
            let mut caller = std::process::Command::new(&program)
                .args(["--exact", NAME])
                .env(WAITING, "1")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let credentials = ConnectionCredentials::default().set_process_id(caller.id());
            let requester = requester_from(Ok(credentials), Ok(service.clone()));
            drop(caller.stdin.take());
            caller.wait().unwrap();
            requester
        });
        std::fs::remove_dir_all(&directory).unwrap();
        assert_eq!(asked, [Requester::Window, Requester::Other]);
    }

    #[tokio::test]
    #[ignore = "requires BNS_TEST_PRIVATE_BUS=1 and a private dbus-run-session"]
    async fn bus_pidfd_names_executable() {
        assert_eq!(std::env::var("BNS_TEST_PRIVATE_BUS").as_deref(), Ok("1"));
        let connection = zbus::Connection::session().await.unwrap();
        let bus = zbus::fdo::DBusProxy::new(&connection).await.unwrap();
        let name = connection.unique_name().unwrap().clone();
        let credentials = bus.get_connection_credentials(name.into()).await.unwrap();
        assert!(
            credentials.process_fd().is_some(),
            "the bus sent no ProcessFD"
        );
        assert_eq!(
            caller_executable(&credentials).unwrap(),
            std::env::current_exe().unwrap()
        );
    }
}
