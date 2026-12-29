# Testing

## Gates

`make check` runs the formatter check, Clippy with warnings denied, the workspace tests and the project checks (documentation links, release metadata, source hygiene). It leaves these out, and a change ready to merge needs them too:

```sh
cargo build --locked --release
make locale                            # msgfmt --check on every catalog
python3 scripts/test-project-tools.py
typos                                  # typos.toml: American English
python3 <big-gtk-kit checkout>/scripts/kit_revision.py --check
cargo deny check
```

`kit_revision.py` requires one big-gtk-kit revision in every manifest and lockfile. `cargo deny check` applies the license, source and advisory policy of `deny.toml`; without a current advisory database it counts as not run.

[CI](../.github/workflows/ci.yml) runs the same checks except `kit_revision.py`, and adds the minimum Rust version, the service tests below that need a private session bus, the desktop entry and AppStream validators, and a check that `po/bignetscreen.pot` is up to date.

While working, run the tests of the crate you changed first: `cargo test --locked -p nd-chromecast`.

## Ignored tests

A test that needs more than a plain process is ignored, with the reason in its attribute. List them with `cargo test --workspace -- --list --ignored`, and run one with `--ignored --nocapture` and its name.

| Tests | What they need |
| --- | --- |
| `nd-service`: `caller`, `dbus` and `tests/watch.rs` | A private session bus and settings of their own, one test at a time |
| `nd-gui` | A private graphical session with its own D-Bus, one process per test |
| `nd-core`: `virtual_sink`, `pipeline/source` | A running PipeWire; for the second, one without the virtual sound card |
| `nd-core`: `pipeline/mirror` | GStreamer's NVIDIA plugins and an NVIDIA card |
| `nd-ndi` | The NDI runtime and Avahi, or for one test their absence |
| `nd-net`: `firewall` | A host without firewalld |

The service tests take the bus name, so two on one bus fail. This runs them in order:

```sh
cargo test --locked -p nd-service --no-run
home=$(mktemp -d)
XDG_CONFIG_HOME="$home/config" XDG_DATA_HOME="$home/data" XDG_STATE_HOME="$home/state" \
BNS_TEST_PRIVATE_BUS=1 dbus-run-session -- \
cargo test --locked -p nd-service -- --ignored --test-threads=1
```

Never run the service, firewall or sound tests against the session or host you work on: they take the service's bus name over and change real rules and devices.

### Graphical tests

- `window_tree_finalizes_after_close` opens the real window, its options and a dialog, destroys it and requires every widget to be freed. `BIGNETSCREEN_LEAK_CYCLES=25` raises the default of five cycles. When it fails, look for a signal handler on a child that holds its ancestor.
- `save_error_dialog_releases_its_window` needs `XDG_CONFIG_HOME=/proc/bns-leak-test`: that path cannot be written, so saving fails for real without touching anyone's settings.
- `missing_service_named_and_search_off` needs a bus that cannot start `bignetscreend`.

### Layout screenshots

The layout harness draws each part of the window at each width through GTK's Broadway backend and captures it from a headless browser. Give both halves the same new, empty directory. The script waits 90 seconds for the pictures, so build the test first; it needs the Python Playwright package.

```sh
cargo test -p nd-gui --locked --no-run
dir=$(mktemp -d)
gtk4-broadwayd -a 127.0.0.1 -p 19091 :91 &
scripts/layout-screenshots.py "$dir" --browser /path/to/chromium &
GDK_BACKEND=broadway BROADWAY_DISPLAY=:91 GSK_RENDERER=broadway GTK_A11Y=none \
BIGNETSCREEN_LAYOUT_DIR="$dir" \
cargo test -p nd-gui --locked layout_pages_and_breakpoints -- --ignored --nocapture
```

## Trying one part by hand

Each example's header has its arguments. Those that take a receiver start and stop programs on it.

| Example | What it does |
| --- | --- |
| `nd-capture`: `virtual_monitor` | Creates a virtual screen and counts the frames it gives |
| `nd-capture`: `cursor_probe` | Tells whether the compositor draws the pointer into the capture |
| `nd-chromecast`: `mdns_scan` | Prints every mDNS service this computer sees |
| `nd-chromecast`: `cast_status` | Reads a Chromecast's status over its control channel |
| `nd-chromecast`: `cc_mirror` | Mirrors a test pattern or the screen to a Chromecast |
| `nd-chromecast`: `cc_cast` | The same over the HTTP fallback |
| `nd-chromecast`: `cc_stream_local` | Serves the HTTP stream on this computer, with no receiver |
| `nd-dlna`: `dlna_probe` | Tries the control of the first DLNA television found, step by step |
| `nd-webrtc`: `web_publish` | Publishes a test pattern to web browsers |
| `nd-wfd`: `wfd_negotiate` | Connects over Wi-Fi Direct and prints what the receiver accepts |
| `nd-wfd`: `wfd_cast` | A whole Miracast session over Wi-Fi Direct |
| `nd-wfd`: `wfd_loopback` | Sends the Miracast stream to this computer, for `ffprobe` or `ffplay` |

## Idle cost

The service must do nothing while nothing is shared. Measure it after changing a timer, a poll or the engine loop:

1. Start `bignetscreend --foreground` on a private session bus with its own XDG directories, `auto_discovery = false` and `virtual_audio = false`, `DBUS_SYSTEM_BUS_ADDRESS` set to that private bus and `PULSE_SERVER` to a socket that does not exist, so it reaches neither the host's network nor its sound.
2. Wait five seconds, then read `stat`, `smaps_rollup`, `io`, `fd` and `task` under `/proc/PID`. Read them again after 60 seconds. Repeat three times.
3. Compare the context switches of threads present in both readings only. Expect no periodic work, no disk writes and no new file descriptors.

## Hardware matrix

Automated tests use simulated peers, so a release also needs real receivers. For each kind of receiver the README names, record the model, firmware, desktop, encoder and driver, and network. Then:

- share for at least 30 minutes with motion and sound;
- connect, share, stop and reconnect 20 times;
- repeat with the window closed, with a cancel during connection, with the receiver turned off, and with the network interrupted and restored.

| Receiver | Also check |
| --- | --- |
| Chromecast | Mirroring and the HTTP fallback apart; frame rate and delay; recovery after lost frames; an older and a current device |
| Miracast over Wi-Fi Direct | The Wi-Fi Direct group and the firewall rule are gone after Stop |
| Browser | Another device; a wrong PIN and the lockout; closing the page |
| NDI | OBS or another receiver on a second computer |
| Screen capture | A GNOME, a KDE Plasma and a portal-only desktop |

Keep credentials and screen content out of public reports, and list every check that was not run with its reason.
