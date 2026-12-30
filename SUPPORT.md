# Help

## A receiver is not listed

1. Put it in its Cast or screen mirroring mode, check that **Receivers to look for** in Settings is **Automatic**, and press **Search**.
2. Connect both to the same network. A guest network, a VPN or a firewall can hide the receiver or stop it from connecting back.
3. Run `bignetscreenctl rescan`, then `bignetscreenctl list`, to see what this computer finds.

What each kind needs:

- **Chromecast** answers mDNS and **DLNA** televisions answer SSDP: the network has to carry multicast.
- **Miracast over Wi-Fi Direct** needs NetworkManager and a Wi-Fi card that supports it.
- **Miracast over the local network**: the receiver connects back to TCP port 7236. BigNetScreen opens it for the share when the firewall is firewalld; with another firewall, allow it yourself.
- **DLNA, files and a Chromecast without mirroring**: the receiver fetches the stream from a TCP port the system picks. With a firewall, set **Fixed port** in Settings and allow that port.
- **Browser**: the page is served on the first free TCP port from 8080 to 8085, which the firewall must let the viewer reach.

Do not turn the whole firewall off to test.

## The picture is slow, freezes or is black

A few seconds of delay are normal on DLNA and on the HTTP fallback of a Chromecast, because the receiver buffers. Otherwise:

1. Lower the quality to 720p and compare a still screen with a moving one. If that helps, the network or the receiver is the limit.
2. Turn **Hardware acceleration** off in Settings. If that helps, the graphics driver is the cause; include its version in the report.
3. Stop, wait a few seconds and share again.

An error naming a GStreamer element means a missing package. Browser sharing needs `gst-plugin-rswebrtc` and `libnice`; NDI needs [its own runtime](docs/ndi.md).

## A Chromecast "did not prove it is the same device"

BigNetScreen remembers the key each Chromecast proves the first time, and refuses to send the screen when another key, or none, answers later. Someone on the network may be impersonating it. A speaker group can also cause this, when another of its speakers answers.

If you replaced the device and trust everyone on the network, choose **Trust again** on its row. Deleting `~/.local/share/bignetscreen/cast-receivers` forgets every Chromecast at once.

## Reporting a problem

Open an [issue](https://github.com/biglinux/BigNetScreen/issues) with:

- `bignetscreen --version`, the distribution and the desktop;
- the receiver's model and firmware, and how it is connected (Wi-Fi, cable, Wi-Fi Direct);
- the graphics card and driver, and the size and frame rate the window shows during the share;
- the steps, what you expected and what happened.

The service does the sharing, so the log is its own. Run it in a terminal, where it takes over from the one already running and ends its share. Then share again from the window and copy what the terminal shows:

```sh
BIGNETSCREEN_FPS_LOG=1 bignetscreend --foreground
```

`bignetscreenctl status` tells in one line what the service is doing.

[Configuration](docs/configuration.md#diagnostic-environment-variables) lists the other diagnostic variables. Read the log before attaching it: addresses, file names and device names can be private.

A receiver that works is worth reporting too; choose **Receiver compatibility** when opening the issue.
