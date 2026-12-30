# Native dependency exceptions

Native code BigNetScreen builds from source rather than taking from a system
package, and why. Each entry names its owner, reason, pacman search, license,
update path and removal trigger.

## ring

- ring: compiles its own C and assembly cryptography.
- Owner: BigNetScreen maintainers (`nd-chromecast`).
- Reason: rustls verifies the Cast receiver's TLS certificate and device
  signature (`nd-chromecast` `cast/device_auth.rs`), and ring is the
  rustls crypto provider with the smallest native footprint; the alternative,
  aws-lc-rs, builds more C.
- Pacman: no package provides ring or a rustls provider backed by a system
  library.
- License: Apache-2.0 AND ISC.
- Update: through `Cargo.lock` with rustls; `cargo deny check` watches its
  advisories.
- Removal: when rustls offers a provider over a system library packaged in
  pacman.

## gst-plugin-ndi

- gst-plugin-ndi: `vendor/gst-plugin-ndi`, linked statically into `nd-ndi`
  (`features = ["static"]`).
- Owner: BigNetScreen maintainers (`nd-ndi`).
- Reason: the NDI elements carry local additions (receiver count,
  runtime_info) that upstream has not released; `vendor/gst-plugin-ndi/PATCHES.md`
  lists them. The plugin loads the proprietary NDI runtime at run time and
  ships none of it.
- Pacman: `pacman -Ss gst-plugin-ndi` finds nothing; Arch splits
  gst-plugins-rs into `gst-plugin-*` packages without an NDI one.
- License: MPL-2.0 (`vendor/gst-plugin-ndi/LICENSE-MPL-2.0`).
- Update: rebase the patches on a new gst-plugins-rs release, as
  `PATCHES.md` describes.
- Removal: when an upstream release carries the patches
  (`vendor/gst-plugin-ndi/upstream/`), depend on it from crates.io, or on a
  pacman package once one exists.
