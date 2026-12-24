//! The exit statuses docs/command-line.md promises.

use std::process::Command;

fn status<S: AsRef<std::ffi::OsStr>>(program: &str, args: &[S]) -> i32 {
    Command::new(program)
        .args(args)
        // No session bus: a command that reaches it fails as an unreachable
        // service would, and nothing here can start the real one.
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/nonexistent/bignetscreen-test-bus",
        )
        .output()
        .expect("the program runs")
        .status
        .code()
        .expect("the program exits rather than being killed")
}

#[test]
fn client_exit_statuses() {
    let ctl = env!("CARGO_BIN_EXE_bignetscreenctl");
    assert_eq!(status(ctl, &["--help"]), 0);
    assert_eq!(status(ctl, &["frobnicate"]), 2);
    assert_eq!(status(ctl, &["cast"]), 2);
    assert_eq!(status(ctl, &["media", "seek", "abc"]), 2);
    assert_eq!(status(ctl, &["media", "frob"]), 2);
    assert_eq!(status(ctl, &["media", "volume", "5"]), 2);
    assert_eq!(status(ctl, &["media", "seek-to", "-3"]), 2);
    assert_eq!(status(ctl, &["cast", "tv", "bogus"]), 2);
    assert_eq!(status(ctl, &["list"]), 1);
}

/// Words a command would ignore are refused, and a help request anywhere is
/// answered: `stop --help` must not end somebody's share.
#[test]
fn stray_words_run_nothing() {
    let ctl = env!("CARGO_BIN_EXE_bignetscreenctl");
    for line in [
        &["stop", "now"][..],
        &["restart", "now"],
        &["list", "all"],
        &["discovery", "on", "off"],
        &["cast", "tv", "screen", "extra"],
    ] {
        assert_eq!(status(ctl, line), 2, "{line:?}");
    }
    assert_eq!(status(ctl, &["stop", "--help"]), 0);
    assert_eq!(status(ctl, &["cast", "tv", "-h"]), 0);
    assert_eq!(status(ctl, &["--version"]), 0);
}

#[test]
fn odd_arguments_and_pipes_end_quietly() {
    use std::os::unix::ffi::OsStrExt;
    let ctl = env!("CARGO_BIN_EXE_bignetscreenctl");
    let name = std::ffi::OsStr::from_bytes(b"film-\xff.mkv");
    assert_eq!(status(ctl, &["send".as_ref(), "tv".as_ref(), name]), 2);
    // `| true`: the read end is closed before the usage is written.
    let (reader, writer) = std::io::pipe().expect("a pipe opens");
    drop(reader);
    let piped = Command::new(ctl)
        .arg("help")
        .stdout(writer)
        .status()
        .expect("the program runs");
    assert_eq!(piped.code(), Some(0));
}

#[test]
fn service_exit_statuses() {
    let service = env!("CARGO_BIN_EXE_bignetscreend");
    assert_eq!(status(service, &["--help"]), 0);
    assert_eq!(status(service, &["--version"]), 0);
    assert_eq!(status(service, &["--frobnicate"]), 2);
}
