# BigNetScreen

Put your Linux screen on a TV, a projector or a web browser on the same network.

![BigNetScreen's main window listing two receivers found nearby, with web browser and NDI sharing below](docs/screenshots/main-window.png)

[Português brasileiro](README.pt-BR.md)

- Mirror the whole screen, one window or a virtual screen to a Chromecast, a Miracast or DLNA television, or any browser.
- Send videos, music and photos to a Chromecast, or a Miracast or DLNA television, and control playback from the window.
- Keep sharing after the window closes: a background service holds the stream until you stop it, and the computer does not suspend on its own meanwhile, where the desktop allows it.
- Publish the screen over NDI for OBS and other production tools.

## Install

On BigLinux and other distributions that package it:

```sh
sudo pacman -S bignetscreen
```

Elsewhere, build it from source with the [developer guide](docs/development.md). The repository holds a Flatpak manifest, but no Flathub package is published. NDI needs the proprietary NDI runtime, installed separately; [NDI setup](docs/ndi.md) explains how.

## Use

1. Open **BigNetScreen** and put the receiver in its Cast or Screen Mirroring mode.
2. Choose the screen, a window or a virtual screen, then press **Share** on the receiver. Approve the desktop's capture dialog.
3. For a browser, open the address or QR code the window shows on the viewing device and enter the PIN.
4. Press **Stop sharing** before changing receiver. Closing the window does not stop sharing.

For a first test, use a private home or office network and a receiver close to the access point. Guest-network isolation, VPN routes and firewall rules can hide receivers or block their connection back; [troubleshooting](SUPPORT.md) tells these apart. [bignetscreenctl](docs/command-line.md) does the same from a terminal or a keyboard shortcut.

## Features

| Receiver | What it needs | What to expect |
| --- | --- | --- |
| Chromecast / Google Cast | Computer and receiver on the same trusted network | Low-delay mirroring where the receiver supports it, a buffered HTTP stream otherwise. Files and music too. |
| Miracast / Wi-Fi Display | Native installation, a Wi-Fi card and receiver with Wi-Fi Direct | A direct wireless link through NetworkManager. Files and music too. |
| Miracast over the local network | Computer and receiver on the same trusted network, wired or not | The same picture with no Wi-Fi Direct link, for the receivers that offer it (Microsoft's MS-MICE). Files and music too. |
| DLNA television | Computer and television on the same trusted network | The television's player shows a live stream with a few seconds of buffer. Files and music too. |
| Web browser | The GStreamer WebRTC and libnice plugins on this computer | A local page and a PIN; nothing to install on the viewer. |
| NDI receiver | The NDI runtime | Publishing for production tools; nothing else needs NDI. |

Hardware H.264 encoding is used when the driver can produce frames; software encoding remains available. Picture size, frame rate and delay depend on the source, the receiver, the encoder and the network. The [settings file](docs/configuration.md) lists every preference.

### Limits

- Under Flatpak, capture goes through the desktop portal and Miracast over Wi-Fi Direct is unavailable, because it needs NetworkManager on the system bus. Miracast over the local network has not been tested there.
- A Chromecast is remembered by the device key it proves the first time; that first connection is not checked against Google's certificate authority.
- The browser page, its PIN, the HTTP streams and Miracast over the local network are not encrypted. Share on trusted networks only and never expose these ports to the Internet; the [security model](SECURITY.md) has the details.

## Help

Report a problem or a receiver that works or fails on the [issue tracker](https://github.com/big-comm/BigNetScreen/issues), following [SUPPORT.md](SUPPORT.md) for what to include. Protocol notes are in [docs](docs/).

## Contributing

The [architecture](ARCHITECTURE.md) maps the crates, and the [contributor guide](CONTRIBUTING.md) explains how to build, test and send a focused change. What makes a build stable is in the [release section](CONTRIBUTING.md#releasing).

## License

[GPL-3.0-or-later](COPYING). The vendored NDI GStreamer plugin keeps its MPL-2.0 license and documented patches; the proprietary NDI runtime is not included. Cast, Miracast, DLNA and NDI name interoperability targets, not affiliation or certification.
