# Architecture

BigNetScreen separates capture, transport and presentation. Ten Rust crates share a GUI-free core. Capture authorization, protocol-specific media contracts and orderly session cleanup must survive changes to the interface.

Build the window and service with `cargo build --locked -p nd-gui -p nd-service`. Validate changes across these boundaries with `cargo test --locked --workspace`; see [testing](docs/testing.md) for graphical and hardware checks.

---

Closing a window should not end a presentation. The session service owns discovery and transmission; the GTK window is a client that can leave and reconnect.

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

`nd-core` owns SourceType, CaptureSource, Provider/Sink traits, configuration and pipeline construction. `nd-capture` implements the ScreenCast portal and, for the window's own casts, the Mutter API (virtual screens on GNOME) and the KWin one (existing and virtual screens). `nd-net` owns NetworkManager LAN addresses, Wi-Fi Direct and temporary firewalld leases; `nd-wfd` handles RTSP negotiation and starts Miracast sessions over the local network. `nd-chromecast` owns mDNS discovery for every protocol and both Cast transports; `nd-dlna` owns SSDP and UPnP playback. `nd-ndi` and `nd-webrtc` adapt their GStreamer plugins. `nd-service` owns session lifetime, exports state through D-Bus and asks the Inhibit portal to hold off suspend during a session, and the idle screen too unless files are being sent. `nd-gui` owns presentation, never codec policy copied into widgets.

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

External players use the `PlayerApi = 4` contract on `br.com.biglinux.BigNetScreen1`, at `/br/com/biglinux/BigNetScreen` under bus name `br.com.biglinux.BigNetScreen.Service`. `StartPlayer(target, paths, start)` starts only while idle and returns a random session ID; `StartPlayerWithTracks(target, paths, start, tracks, subtitle_style)` does the same with the tracks and subtitle style the player uses. `ControlPlayer(id, command, argument, path)` accepts `play`, `pause`, `seek-to` (seconds), `volume` (0–1), `mute`, `unmute`, `stop`, and the existing queue commands. The engine checks both the ID and the caller's unique D-Bus name. Players must use this scoped stop, not the GUI's global `Stop`. A successful control reply means the command was queued; receiver state and control errors arrive through properties.

`PlayerSession` reports the ID, owner, receiver and optional volume/mute capabilities alongside the unchanged `Media` tuple. Clients inspect `PlayerApi` before using the extension and consume property changes instead of repeatedly rediscovering devices. Checking `ListActivatableNames`/`ListNames` does not start discovery; opening a proxy can activate the service. Do not change the global discovery preference just to open a player picker. A player-owned session ends when its D-Bus connection disappears, whereas a session started by the BigNetScreen GUI retains the window-independent lifetime described above. Loss of the session bus shuts down the daemon after bounded protocol cleanup.

`StartPlayerUrl(target, uri, content_type, title, audio, start)` accepts HTTP(S) media. `tracks` is `(audio, subtitle, subtitle_file)` for the first file, the one the player shows: the audio track's place among the file's audio tracks or -1 for none, the subtitle track's place among its subtitle tracks or -1 for none, and the path of a subtitle file, which wins over a subtitle track when not empty. Places count in the container's order, up to 63. `subtitle_style` is an `a{sv}` of the player's subtitle settings: `font` (s), `size` and `margin` (i, mpv's scaled pixels of a 720-line picture), `bold` (b), `color`, `outline-color` and `shadow-color` (s, `#AARRGGBB`), `backdrop` (s, `outline` or `box`), `outline-size` and `shadow-offset` (d); a missing key keeps the player's default, an unknown one is ignored, a bad value refuses the call. A Chromecast that plays the file itself gets a text subtitle (a subtitle file, or a text track the file's index leads to, read whole otherwise) as WebVTT beside it in that style; the file starts at once and is loaded again at the same point when lines that took over a second arrive. Any other choice than the first audio track, except in a film sent in segments (below), and every subtitle for a DLNA television or of pictures, goes through the decoder, which draws the subtitle into the picture in that style. Both start calls carry `(seconds, paused, volume, muted, height)` as a D-Bus structure; volume is 0–1. `height` picks the 16:9 frame a decoded file is sent in (240–2160, or 0 for the smallest frame that holds the file's own picture); a receiver that fetches the file itself ignores it. Cast loads without autoplay, confirms the requested per-media volume/mute, then plays if requested. DLNA has no paused start: a file the renderer fetches itself is played and then paused, and a decoded one is handed over only at Play, its decoder having the initial volume/mute and seek before the renderer receives buffers. Queue transitions retain the last effective volume/mute and pause state. URLs are omitted from public file lists and normal diagnostic messages because they can carry access tokens.

A Chromecast fetches a file itself only when every stream in it is one every Cast receiver plays by Google's list for the oldest: 8-bit H.264 up to High at level 4.1 or VP8, both up to 1080p, and AAC, MP3, Opus, Vorbis, FLAC or PCM sound, read from the file rather than its extension. A receiver cannot be asked what it decodes. A DLNA renderer fetches a file itself when it lists the file's content type, and for a film also a DLNA profile that names its streams (or any profile): 8-bit H.264 with AAC or MP3. A Matroska film whose picture is on the Chromecast list goes to a Chromecast as HLS: MPEG-TS segments cut on request from one key frame listed in the file's Cues to the next, the picture copied, AAC or MP3 sound copied and other sound encoded to AAC. Segments keep the film's timestamps, encoded sound is stamped 1024 samples earlier for the encoder's start, which MPEG-TS cannot signal, and each segment is read from the previous one's start so decode times run on across the cut. Anything else is decoded here and streamed as H.264. The player extension accepts local files supported by `MediaFile::inspect` and online media. It does not yet expose transcoding options or player effects. Client integrations must resolve those requirements before replacing paths that already provide them. D-Bus contract tests prove activation, wire compatibility and ownership; they do not prove compatibility with physical Chromecast or DLNA receivers.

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

## Contracts and remaining limits

See [testing](docs/testing.md) for deterministic and hardware gates, [Cast](docs/chromecast.md) for protocol-specific notes and [security](SECURITY.md) for trust boundaries. Receiver authentication, network behavior and compositor integration must not be inferred from a successful compile.

When changing behavior, ask: who owns the session after the window closes (Execution and lifecycle)? Which authorized PipeWire object is captured (Capture identity)? Which protocol owns the media constraints (Media paths are not interchangeable)?
