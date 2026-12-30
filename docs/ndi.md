# NDI publishing

BigNetScreen publishes the screen over NDI for OBS and other production tools. The GStreamer NDI plugin is built into it. The NDI runtime, `libndi`, is proprietary: it is not included, and nothing else in BigNetScreen needs it.

## Install the runtime

On Arch Linux and its derivatives (x86_64), press **Share** in the NDI row. Without the runtime, a dialog offers to install it. **Install**:

1. installs `base-devel`, `git` and `avahi` with `pacman`, when missing;
2. enables and starts `avahi-daemon.service`, which receivers use to find this computer. A masked service is left alone and stops the installation;
3. builds the AUR package [ndi-sdk](https://aur.archlinux.org/packages/ndi-sdk) as your user, in a temporary directory, and installs it;
4. restarts the BigNetScreen service, at once or when the current share ends, because the runtime is only looked for when the service starts.

The desktop asks for the administrator password at each step that needs it. The dialog shows the output when a step fails.

Everywhere else, or when the runtime is already there, install what is missing yourself, an NDI 5 or 6 runtime and Avahi, then:

```sh
sudo systemctl enable --now avahi-daemon.service
bignetscreenctl restart
```

When the runtime is outside the library search path, set `NDI_RUNTIME_DIR_V6` (or `NDI_RUNTIME_DIR_V5`) to its directory. The session bus starts the service, so a variable set where the window is launched never reaches it: put the line in `~/.config/environment.d/ndi.conf` and log in again.

`gst-inspect-1.0 ndisink` does not test this: other programs cannot see the plugin built into BigNetScreen.

## Share and watch

1. Choose what to share, the sound and the quality in the sidebar, then press **Share** in the NDI row. The name receivers see is **This computer's name**, in Settings.
2. On a receiver in the same network, select `BigNetScreen — <computer name>`. It may add this computer's host name before it.
3. **Stop sharing** ends the publication and the capture.

Anyone on the network can watch, so use a trusted one. The video is sent in high-bandwidth NDI, not HX: prefer a wired gigabit network. A receiver may join before or after the publication starts.

For OBS on Linux, install it with the DistroAV plugin from Flathub:

```sh
flatpak install flathub com.obsproject.Studio com.obsproject.Studio.Plugin.DistroAV
```

Current OBS Flatpak releases also need the Avahi permission described in the [DistroAV guide](https://github.com/DistroAV/DistroAV/wiki/1.-Installation), which covers Windows and macOS too. In OBS, add an **NDI Source** and select the publication. The runtime inside that Flatpak does not serve BigNetScreen.

## Test

`cargo test --locked -p nd-ndi` needs no runtime. With the runtime and Avahi installed, this one publishes a test picture and receives it back:

```sh
cargo test --locked -p nd-ndi ndi_loopback_receives_video_and_audio -- --ignored --nocapture
```

Receiving on the same computer does not test the network; [testing](https://github.com/biglinux/BigNetScreen/blob/main/docs/testing.md#hardware-matrix) lists what a release checks.

## Licenses

The plugin is MPL-2.0. The runtime keeps its own license, and whoever distributes it must keep its notices. NDI® is a registered trademark of Vizrt NDI AB.

- [GStreamer plugin](https://github.com/GStreamer/gst-plugins-rs/blob/main/net/ndi/README.md)
- [NDI SDK licensing](https://docs.ndi.video/all/developing-with-ndi/sdk/licensing)
- [Linux requirements](https://docs.ndi.video/all/developing-with-ndi/sdk/platform-considerations)
