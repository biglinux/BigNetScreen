# Help and compatibility reports

## A receiver is not listed

Check its Cast/Screen Mirroring mode, the selected protocol and whether automatic discovery is enabled. Cast and Miracast over the local network (mDNS) and DLNA (SSDP) need local multicast discovery and a route back from the receiver; guest Wi-Fi isolation or VPN routing can prevent both. Miracast over Wi-Fi Direct needs compatible NetworkManager/hardware on a native installation. Over the local network the receiver connects back to TCP port 7236. A native installation opens it in firewalld; under Flatpak, or with any other firewall, allow it yourself. The browser page is served on the first free TCP port from 8080 to 8085; a firewall must let the viewer reach it. Do not disable your firewall globally as a troubleshooting step.

## Video is slow, freezes, or is black

Record which path is active: Cast mirroring, Cast HTTP, Miracast, DLNA, browser or NDI. For Cast HTTP and DLNA, seconds of receiver buffering are possible. Try a modest resolution and compare a still desktop with motion. Record the negotiated resolution/FPS and encoder; available CPU/GPU capacity alone does not prove network/decoder capacity. Test the same receiver after Stop and a new connection.

A missing GStreamer factory is a dependency problem. WebRTC needs `whepserversink` from the gst-plugins-rs WebRTC plugin (`gst-plugin-rswebrtc` on Arch) and `nicesink`/`nicesrc` from the GStreamer libnice plugin, not just the shared libnice library. NDI needs its separate runtime; [NDI setup](docs/ndi.md) describes that optional path. Portal/virtual-screen failures need the desktop, compositor and portal backend versions.

## A Cast receiver "did not prove it is the same device"

BigNetScreen remembers the device key each Cast receiver proves the first time it is used, and refuses to send the screen when a later connection proves another key or none. Treat it first as someone on the network impersonating the receiver. If the receiver was really replaced and nobody else is on the network, choose **Trust again** on that receiver's row; the device that answers next is remembered in its place. Deleting `$XDG_DATA_HOME/bignetscreen/cast-receivers` (usually `~/.local/share/bignetscreen/cast-receivers`) forgets every receiver at once.

## Safe diagnostic commands

```sh
bignetscreen --version
rustc --version   # only for source-build reports
# GStreamer tools, when installed:
gst-inspect-1.0 --version
gst-inspect-1.0 pipewiresrc
gst-inspect-1.0 nicesink
```

For a short, private reproduction, enable `BIGNETSCREEN_FPS_LOG=1` and/or `BIGNETSCREEN_LATENCY=1` ([configuration](docs/configuration.md) lists these and the other diagnostic variables, and the settings file). These report sender-side diagnostics, not display latency. Review logs before attaching them; addresses, filenames, device names and selected content can be sensitive. Avoid trace-level packet dumps in public reports.

Include the exact commit/package version, distribution, desktop/portal, encoder/driver, receiver model and firmware, source/negotiated mode, transport, network arrangement and steps to reproduce. State whether Stop, window close, reconnection, network loss and a sustained session were tested. A result against one receiver is not a result against all firmware generations.
