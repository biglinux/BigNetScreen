# Architecture

How BigNetScreen is divided, who owns a session and what each protocol needs, for whoever changes the code.

Build the window and service with `cargo build --locked -p nd-gui -p nd-service`. Validate changes across these boundaries with `cargo test --locked --workspace`; see [testing](docs/testing.md) for graphical and hardware checks.

Closing the window does not end a presentation. The session service owns discovery and transmission, and the GTK window is a client that can leave and reconnect.

The crates start with `nd-`, for network display. Five words have one meaning in the code:

| Word | Meaning |
| --- | --- |
| Receiver | The television, projector, player or browser, as a person sees it. |
| Sink | The receiver in the code (`nd_core::sink::Sink`): what starts and stops a stream to it. |
| Provider | A way to find receivers, one per discovery protocol. |
| Session | One share, from the request to the end of its cleanup. |
| Session slot | The one session a sink runs at a time (`SessionSlot`): it refuses a second one, stops the first and reports how it ended. |

## Ownership and flow

```text
GTK/Relm4 window ── D-Bus calls ─────────► nd-service (bignetscreend)
       ▲                                    │
       └── state and errors ────────────────┤
                                            │ owns the session
                                            ▼
portal / Mutter / KWin ─► CaptureSource ─► GStreamer pipeline
  (PipeWire FD + stream ID)                 │
                                            ├─ Cast RTP/RTCP + Cast TLS control
                                            ├─ Cast HTTP MPEG-TS + Cast control
                                            ├─ WFD MPEG-TS/RTP + RTSP
                                            ├─ DLNA HTTP MPEG-TS + UPnP
                                            ├─ NDI publishing
                                            └─ WebRTC/WHEP browser publishing
```

| Crate | Owns |
| --- | --- |
| `nd-core` | The capture, provider and sink types, the settings and the GStreamer pipelines. No interface. |
| `nd-capture` | The ScreenCast portal and, for the window's own casts, Mutter's API (virtual screens on GNOME) and KWin's (existing and virtual screens). |
| `nd-net` | The network addresses, Wi-Fi Direct and the temporary firewalld openings. |
| `nd-wfd` | Miracast: the RTSP negotiation, over Wi-Fi Direct and over the local network. |
| `nd-chromecast` | mDNS discovery for every protocol, both Cast transports, and the file server and file queues of every receiver, DLNA and Miracast included. |
| `nd-dlna` | SSDP discovery and UPnP playback. |
| `nd-ndi`, `nd-webrtc` | Publishing through their GStreamer plugins. |
| `nd-service` | The sessions, the D-Bus interface, and the request that the desktop neither suspends nor, for a screen, turns idle during one. |
| `nd-gui` | The window. It knows `nd-core` and `nd-service` only: what a protocol needs, the service does. |

The local `vendor/gst-plugin-ndi` is tracked, licensed source with local changes. An offline Cargo vendor directory used to build without network is a different thing and is not part of a source release.

`vendor/relm4` is also tracked source. Its local patch prunes closed component
shutdown channels before registering another component, so window recreation
does not retain a channel for every component ever created. Keep this override
until the locked upstream version fixes that ownership; see its `PATCHES.md`.

## Capture identity

The portal's restricted PipeWire FD and stream identity must survive until the encoding pipeline stops. Portal v6 supplies a u64 serial; the source targets that serial with `target-object`. Portals before v6 supply only a node ID; Mutter's node is looked up in PipeWire for its serial, and KWin's screencast protocol supplies a serial from version 6. A serial does not authorize access by itself: the portal FD still matters. The small `portal_start` adapter parses the raw Start response because the locked ashpd version does not expose the new property; remove that adapter only when the replacement API preserves it and the compatibility tests pass.

Monitor authorization can be restored through portal tokens; windows request a fresh choice. A cast that the service cannot trace to the `bignetscreen` executable beside its own goes through the portal with no token, so the desktop asks every time (`nd-service/src/caller.rs`). Backend cancellation calls stop to release the compositor session. Virtual-monitor capabilities and actual negotiated dimensions are compositor-dependent. Do not force producer caps or fall back to an arbitrary camera when negotiation fails.

## Execution and lifecycle

GTK/Relm4 runs on the GLib main context. Tokio handles D-Bus/network work; GStreamer owns its streaming threads. Cast mirroring has bounded packet history and per-stream workers sharing a pacing budget. Do not block the UI with socket or process waits.

The service retains the active sink even if discovery refreshes its record. Stop signals the session, and the original session task returns only after cleanup. File playback follows the same rule: cancellation keeps its handle until cleanup finishes. Errors remain published until an explicit action replaces them. Closing the window flushes preferences and leaves the transmission running. An open window renews a lease every minute; once no session or client needs it, the service can exit after its idle grace period.

Preferences are applied in memory immediately and saved off the GTK thread. Writers serialize before reading the latest values, so an older delayed save cannot restore stale preferences. Starting a transmission waits for publication and service reload. Changing the virtual sound output is deferred until the current session ends; selective audio never falls back to capturing all computer sound.

Programs reach the service through the [D-Bus interface](docs/dbus-api.md). A session a player starts ends when that player leaves the bus; one started from the window outlives it. Losing the session bus stops the service after a bounded cleanup.

Discovery providers initialize independently with a deadline. Receiver registries and event queues have bounds. DLNA description requests run as announcements arrive, with four concurrent requests; dropping its stream cancels the scan. SSDP binds one source per active LAN connection reported by NetworkManager and refreshes that list each sweep; when NetworkManager is unavailable it uses the kernel-selected route. VPN/tunnel profiles are excluded from enumeration. Wi-Fi Direct scanning hops radio channels, so its scan is renewed for two minutes after discovery starts; a rescan opens a new window. The window reads all D-Bus properties once, then applies changed properties and reconnects after service loss.

Cast STOP addresses only the session this sender launched. Heartbeat continues while confirmation is pending, then application and platform connections close. HTTP fallback must not begin on top of an unconfirmed previous session. On WFD, radio discovery pauses only after P2P group formation; firewall changes are runtime leases, not permanent service configuration.

## Media paths are not interchangeable

| Path | Payload and important constraints |
| --- | --- |
| Cast mirroring | Raw H.264 and Opus access units in Cast RTP, AES-CTR payloads, RTCP feedback; no muxer/player buffer. |
| Cast HTTP | H.264/AAC MPEG-TS, token/IP-scoped HTTP server, Default Media Receiver prebuffering. |
| Miracast | Negotiated mode/profile, WFD-specific MPEG-TS PIDs and RTSP keepalives. |
| DLNA | UPnP AVTransport and MPEG-TS over HTTP; receiver profile and playback buffering differ from Cast. |
| WebRTC | System `whepserversink` (gst-plugins-rs) over webrtcbin, ICE and DTLS-SRTP; local PIN/WHEP proxy. |
| NDI | Tracked plugin loads an optional external proprietary runtime. |

Encoded PTS is not necessarily running time. Segment conversion and coherent RTCP clock mapping are required; encoder offsets can be extremely large. Queue limits, frame-ID windows and pacing bound local backlog. Cast adjusts encoder bitrate from retransmissions and dropped frames, within negotiated limits; this is not a bandwidth estimate or proof of sustained FPS. The GUI's TCP response measurement is network response, not Wi-Fi signal strength or end-to-end picture delay.

## Media files

A receiver plays a file itself when it can, and the rest is decoded here and streamed as H.264. The extension names the container, which a Chromecast has to open; what is inside is read from the file's streams. The queues are in `nd-chromecast/src/media`, one file for each way to play, and `nd-chromecast/src/file_server` hands the files over.

- **Chromecast.** A receiver cannot be asked what it decodes, so only what Google lists for the oldest one is handed over: 8-bit H.264 up to High at level 4.1 or VP8, both up to 1080p, with AAC, MP3, Opus, Vorbis, FLAC or PCM sound.
- **Matroska on a Chromecast.** A film whose picture is on that list goes as HLS. MPEG-TS segments are cut on request between the key frames in the file's Cues. The picture is copied, AAC and MP3 sound too, and other sound is encoded to AAC. Segments keep the film's timestamps. Encoded sound is stamped 1024 samples earlier, for the encoder's start, which MPEG-TS cannot signal. Each segment is read from the start of the one before, so decode times run on across the cut.
- **DLNA.** The renderer has to list the file's content type and, for a film, a DLNA profile that names its streams (or any profile): 8-bit H.264 with AAC or MP3.

A Chromecast that plays the file itself gets a text subtitle as WebVTT beside it. The film starts at once, and is loaded again at the same point when the lines took over a second to read. The decoder draws every other subtitle into the picture: those made of pictures, and all of them for DLNA. A choice of another audio track goes through the decoder too, except in a film sent as HLS.

Cast loads a file paused, confirms the volume, then plays. DLNA has no paused start: a file the renderer fetches is played and then paused, and a decoded one is handed over at Play. Volume, mute and pause carry over to the next file of the queue.

## Where to look next

[Testing](docs/testing.md) has the automated and hardware checks, [Cast](docs/chromecast.md), [Miracast](docs/miracast.md) and [DLNA](docs/dlna.md) the rules of each protocol, and [security](SECURITY.md) the trust boundaries.

Before changing behavior, find who owns the session after the window closes (Execution and lifecycle), which authorized PipeWire object is captured (Capture identity) and which protocol sets the media limits (Media paths are not interchangeable).
