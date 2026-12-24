//! The exit statuses docs/command-line.md promises for the window.

#[test]
fn stray_words_open_no_window() {
    for (words, status) in [
        (&["--version"][..], 0),
        (&["--help"], 0),
        (&["--version", "junk"], 2),
        (&["junk", "--help"], 2),
    ] {
        let run = std::process::Command::new(env!("CARGO_BIN_EXE_bignetscreen"))
            .args(words)
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .output()
            .unwrap();
        assert_eq!(run.status.code(), Some(status), "{words:?}");
    }
}
