# Development

## Native setup

You need Linux, Rust 1.100.0 or newer (the MSRV in `Cargo.toml`), a C compiler and linker, pkg-config, gettext and the development files of:

| Library | Minimum | Why that version |
| --- | --- | --- |
| GTK 4 | 4.22 | `big-gtk-kit` enables the `v4_22` API |
| libadwaita | 1.9 | `big-gtk-kit` enables the `v1_9` API |
| GStreamer, gst-plugins-base | 1.18 | the NDI plugin enables the `v1_18` API |

`big-gtk-kit` is the shared BigLinux widget crate, and `big-os-kit` its GTK-free companion for files and folders; both are fetched from <https://github.com/biglinux/big-gtk-kit> at the commit pinned in `Cargo.lock`, so the first build needs network access.

Runtime plugins vary by transport: base/good/bad/ugly/libav, PipeWire capture, audio capture and encoders; browser viewing also needs `whepserversink` from gst-plugins-rs (`gst-plugin-rswebrtc` on Arch) and the GStreamer libnice plugin; its tests fail without them. `pkgbuild/PKGBUILD` lists the full set. Native Miracast requires NetworkManager with Wi-Fi Direct support. The NDI runtime and hardware encoders are optional, not substitutes for the software test path.

## Build and run from a checkout

The window is a D-Bus client of the session service, `bignetscreend`. An installed package lets D-Bus start the service on demand; a checkout does not install that activation file, so start the service yourself first:

```sh
git clone https://github.com/biglinux/BigNetScreen.git
cd BigNetScreen
cargo run --locked -p nd-service --bin bignetscreend -- --foreground
```

`--foreground` keeps it from exiting when idle; the [command-line reference](command-line.md) lists every option of the service and of `bignetscreenctl`. In a second terminal, compile the translations and open the window:

```sh
make run
```

On a machine with the `bignetscreen` package installed, start yours before opening the window: otherwise D-Bus activates the installed service. A service started later takes the bus name over from a running one, which stops its sessions and exits.

The service takes a cast as the window's only when the caller's executable is `bignetscreen` in the service's own directory. Both commands above build into the same target directory, so the window casts as installed. A checkout's window talking to the installed service is another program to it: every cast opens the desktop's screen-sharing dialog, and a named screen is refused.

## Install from source

On Arch and its derivatives, build a package. It installs the dependencies and `pacman` can remove it later:

```sh
cd pkgbuild
makepkg -si
```

Elsewhere, install the libraries and plugins above, then:

```sh
make
sudo make PREFIX=/usr/local install
```

`sudo make PREFIX=/usr/local uninstall` removes it. [Packaging](packaging.md) has the other variables.

## Tests

Give tests a `HOME` and XDG directories of their own, with `CARGO_HOME` and `RUSTUP_HOME` still pointing at the real ones, and run the gates one after another in one Cargo target directory. `vendor/gst-plugin-ndi` and `vendor/relm4` are project source; target directories, toolchains and Cargo caches are not.
