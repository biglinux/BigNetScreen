# Miracast receivers

How BigNetScreen shares to a Miracast (Wi-Fi Display) receiver, and the rules a change has to keep.

`nd-net` finds receivers and forms the Wi-Fi Direct group through NetworkManager. `nd-wfd` negotiates over RTSP. `nd-core` captures, encodes and sends the picture, and `nd-chromecast` queues the files. Validate a change with `cargo test --locked -p nd-core -p nd-net -p nd-wfd -p nd-chromecast`, then with a receiver.

A Miracast receiver is only a display: it decodes one H.264 mode it agreed to. A film or a song is decoded and encoded here, like a screen.

## Two ways to reach a receiver

| | Wi-Fi Direct | Local network ([MS-MICE](https://learn.microsoft.com/openspecs/windows_protocols/ms-mice/)) |
| --- | --- | --- |
| Found by | A Wi-Fi peer with Wi-Fi Display information elements | mDNS, `_display._tcp` |
| Called by | NetworkManager forms a group between both | A `SOURCE_READY` message to the announced port |
| Then | The receiver opens RTSP to TCP 7236 here | The same |
| Ends by | Closing RTSP and removing the group | `STOP_PROJECTION`, from either side |
| Encrypted | By the Wi-Fi link | No |

This computer is the RTSP server in both, so a firewall that blocks TCP 7236 ends the share with no message from the receiver. `nd_net::firewall` opens the port in firewalld for the share alone. The connection accepted becomes the target of the picture, so only the address called may open it, or, over Wi-Fi Direct, one on the link.

## Find and join over Wi-Fi Direct

- A receiver offers itself only in its screen mirroring mode. A Fire TV drops the information elements when it leaves that screen, and the log names each peer seen without them.
- Some receivers, the Fire TV among them, answer only a computer that announces itself as a source. NetworkManager announces it for a connection and not for a search, so `P2pDevice::open` sets `WFDIEs` on wpa_supplicant. Where D-Bus policy refuses that, those receivers may not appear.
- Searching hops channels and slows the computer's own Wi-Fi. It lasts two minutes after discovery starts and stops while anything is shared (`nd_core::radio`).
- Realtek drivers often drop the first group, so forming one is tried four times.
- A receiver may join and never open RTSP. A new group usually cures it, so the session waits 20 seconds and tries again, up to three groups in all, with the same capture: a new one would ask the person again.

## Negotiate over RTSP

| Message | Who asks | What it settles |
| --- | --- | --- |
| M1, M2 `OPTIONS` | Each side once | Both speak Wi-Fi Display |
| M3 `GET_PARAMETER` | Computer | The receiver's modes, sound formats and RTP port |
| M4 `SET_PARAMETER` | Computer | One mode, AAC or no sound, the presentation URL |
| M5 trigger | Computer | Tells the receiver to send `SETUP` |
| M6 `SETUP`, M7 `PLAY` | Receiver | The ports, then the start |
| M13 `wfd_idr_request` | Receiver | A key frame |
| M16 `GET_PARAMETER` | Computer, every 25 s | The receiver is still there |

The mode closest to the shape of the receiver's native one wins, then the largest within the person's limit, then the highest frame rate. Without the shape first, a receiver that lists the whole VESA table gives a 16:9 screen 1920x1200 at 30 FPS, with bars, instead of 1920x1080 at 60.

In M4 the first field of `wfd_video_formats` names the chosen mode again, where the specification asks a source for `00`. The Samsung television and projector this was developed on accept it; suspect it first when a receiver refuses M4.

Sound is AAC stereo at 48 kHz. A receiver with sound that takes only LPCM or AC-3 is refused with that reason; one with no sound gets the picture alone.

## Send what the receiver decodes

Receivers show black or refuse the stream when one of these is missing:

- H.264 constrained baseline, with SPS and PPS at every key frame;
- video on PID `0x1011` and sound on `0x1100`, in one MPEG-TS program that lists both from its first table;
- RTP timestamps that follow the send clock (`perfect-rtptime=false`), and RTCP sender reports.

The stream is UDP, so what the radio loses stays lost until the next key frame, and key frames are the largest bursts:

- scheduled key frames are ten seconds apart, and M13 brings one sooner, at most about three a second;
- a frame may take the budget of three, and `vah264enc`, which cannot be told that, has a quantizer floor of 32;
- packets leave paced, not a whole frame at once.

One radio often serves the home network and the receiver on two channels, and leaves the receiver's for up to 200 ms at a time. At 15 Mbit/s the stream never catches up and the picture freezes, so a shared radio is held to 10 Mbit/s.

## Try a receiver by hand

With the receiver in its screen mirroring mode:

```sh
cargo run -p nd-wfd --example wfd_negotiate   # what it accepts
cargo run -p nd-wfd --example wfd_cast        # a whole session
cargo run -p nd-wfd --example wfd_loopback    # the stream, to this computer
```

Start with the first when a new receiver misbehaves, and the last when it connects and shows nothing. Encrypted content (HDCP) and touch or keyboard input from the receiver (UIBC) are not implemented.
