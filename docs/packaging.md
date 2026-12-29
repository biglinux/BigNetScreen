# Packaging

## Version

BigNetScreen has a release version (`version` in the workspace `Cargo.toml`) and a build date. `bignetscreen --version` and the About dialog show both: `1.0.0 (26.12.29)`.

- `pkgbuild/PKGBUILD` takes `pkgver` and `pkgrel` from the build clock, because BigLinux publishes rolling builds of the branch. `crates/nd-service/build.rs` stamps the same date into the programs; both follow `SOURCE_DATE_EPOCH`.
- The newest `<release>` of the AppStream file names the release version and holds its notes; `scripts/check-project.py` compares the two.

## Install

`make` builds and `make install` copies what it built. `make install` takes `PREFIX` and `DESTDIR`, and both take `CARGO_TARGET_DIR`. Install into an empty `DESTDIR` and inspect it before packaging. The programs find their translations relative to their own directory, so any prefix works.

Install `vendor/gst-plugin-ndi/LICENSE-MPL-2.0` beside `COPYING`: the plugin is linked into the service. Never ship the NDI runtime, which is proprietary.

The package has no install script. NDI needs `avahi-daemon.service`, and the window enables it when it installs NDI; a package that ships its own `libndi` leaves that to the administrator.

## Flatpak

`build-aux/flatpak` holds a manifest for experiments. It is not published, and Miracast over Wi-Fi Direct cannot work in it, because it needs NetworkManager on the system bus. Capture goes through the portal: give the sandbox no access to the PipeWire socket.

## Before publishing

Build in a clean environment, then install, upgrade from the previous package and remove it on the target distribution. Settings, saved screen permissions and remembered receivers must survive the upgrade.
