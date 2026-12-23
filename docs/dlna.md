# DLNA / UPnP renderers

`nd-dlna` discovers renderers and controls playback; `nd-core` captures, encodes and serves the live MPEG-TS stream. Capture permissions, bounded queues and valid H.264 decoding must survive changes to the transport. Build with `cargo build --locked -p nd-service`; validate with `cargo test --locked -p nd-core -p nd-dlna`.

---

## Service versions

A renderer is listed when its description announces the standard `AVTransport` service in any version; `RenderingControl` and `ConnectionManager` are used when present, in any version. Each action is sent under the service type the renderer announced, in both `SOAPACTION` and the action element's namespace, as the [UPnP Device Architecture 2.0](https://openconnectivity.org/upnp-specs/UPnP-arch-DeviceArchitecture-v2.0-20200417.pdf) requires (§3.1.1): the version must be one the device supports and at least the one that defined the action. A device announces its highest supported version, and every action sent here dates from version 1. A Philips 50PUG6513/78, for instance, announces version 3 of all three services and is addressed as version 3. Only `urn:schemas-upnp-org:service:<name>:<integer>` passes, because the type is copied into a request header and an XML attribute.

## Resolution is measured in pixels

A portal can announce compositor coordinates instead of physical pixels. A 2560×1440 desktop at fractional scaling announced 2327×1309: using that announcement as the encoding size reduced the transmitted image to 2326×1308.

The DLNA path negotiates `VideoTarget::UpTo` against the actual video caps. The preference is a ceiling: a smaller source stays smaller, and a larger one is scaled within that ceiling. The conservative default is 1080p; an explicit higher preference is allowed. This is sender policy, not a mode negotiated with the television. The frame-rate setting is likewise an encoding target, not confirmation of the TV's displayed frame rate.

Capture runs before the renderer is handed the URL, and the renderer starts at the latest key frame. The size it settles on follows the source's actual caps, which a portal can still change. The optional DIDL-Lite `res@resolution` attribute is omitted rather than populated with logical coordinates or a guessed ceiling. The bitstream carries the encoded dimensions. Once caps arrive, the session publishes them and updates the encoder/multiplex rate where the encoder supports live changes. A slow handshake must not miss this update or put a streaming session back into “preparing”.

## What determines delay

The path is capture → encoding → MPEG-TS → HTTP/TCP → the receiver's media player. Shortening a sender queue cannot directly empty a buffer already inside the TV. Network round-trip time is not picture delay.

The sender already uses H.264 without B-frames, periodic keyframes and repeated codec headers, small upstream queues, and an unsynchronized socket sink. It declares a live, non-seekable stream in both HTTP and DIDL-Lite. Keep those declarations consistent; a file-download transfer mode or invented duration/length does not request lower latency.

AVTransport:1 has no portable playback-buffer control. AVTransport:3's optional `SyncOffset` belongs to the ConnectionManager CLOCKSYNC feature; it is not a universal prebuffer setting for HTTP playback. Vendor extensions must be read from the particular receiver and verified before use. The Panasonic VIErA examined on 2026-09-22 advertises neither a buffer control nor CLOCKSYNC controls. This observation does not establish a minimum delay for other receivers. See the [AVTransport specification, §5.2.31](https://openconnectivity.org/wp-content/uploads/2015/11/UPnP-av-AVTransport-Service.pdf).

## Formats and receiver compatibility

| Option | Current decision and evidence limit |
| --- | --- |
| H.264/AAC in 188-byte MPEG-TS over continuous HTTP | Retained. It starts without a completed file or media segment; packet and codec headers are repeated. Current field reception and local tests cover this path. |
| Constant multiplex rate using null TS packets | Retained. It prevents nearly static screens from producing too few bytes to fill a byte-counted receiver buffer. The [muxer documents this padding](https://gstreamer.freedesktop.org/documentation/mpegtsmux/GstBaseTsMux.html). Padding spends bandwidth and is not a congestion controller. |
| 192-byte timestamped MPEG-TS / AC-3 | Earlier project notes report playback with no latency improvement on one Panasonic. Not rerun since; not evidence for every receiver or a reason to change the default. |
| Fragmented MP4 or HLS | Possible only where the receiver supports the complete live format, not merely ordinary MP4 files. Fragment/segment accumulation can add delay; no measured improvement justifies changing the default. |
| Advertised DLNA profile names | Do not claim a specific profile unless codec, audio, dimensions, level and transport all conform. Reading one model's profile list cannot establish limits for thousands of other receivers. |

Earlier field notes reported roughly 6 seconds with a 0.32 Mbit/s unpadded stream, 2 seconds at 8 Mbit/s and 1.5 seconds at 20 Mbit/s on a Panasonic 75GX880. Those are historical observations, not repeated measurements or a protocol-wide latency floor. New format or padding changes require same-content, same-receiver before/after measurements.

## Sender queue limits

The DLNA socket queue has a byte limit calculated from eight seconds at the initial target multiplex rate, clamped to 1–32 MiB. A reader that stalls for more than two seconds must survive: after a `Pause`, a Panasonic TX-75GX880 went on reading for about 3 s before it stopped. This limits retained media; it is neither reserved memory nor extra playback delay, since a healthy reader queues nothing. The small mux output queue remains non-leaky.

Each stream socket's kernel send buffer is fixed at 256 KiB (doubled by the kernel) rather than autotuned. Autotuning grows it toward `net.ipv4.tcp_wmem`'s maximum, which BigLinux sets to 32 MiB; 18.5 MB of a stopped reader's backlog accumulated there, invisible to the sink, so the limit above fired tens of seconds late and that backlog became delay on the television.

A file the renderer pauses from its remote is held, not ended: the session sees `PAUSED_PLAYBACK` on its next poll (every 3 s), pauses the file pipeline, and resumes it when the renderer reports `PLAYING`. Measured on the same Panasonic, a 15 s pause held and resumed with the kernel backlog drained within 3 s. A shared screen cannot be paused by the renderer (see the flags below).

A renderer starts at the last key frame, with its tables in front. While it starts it opens several connections, the first lasting a few tens of milliseconds, and a television that finds no video there, or reads part of a picture whose PAT, PMT and SPS it has not seen, gives up. So a screen's pipeline runs before the renderer is handed the URL, until its first picture flows; the muxer writes each table and frame on its own, and the stream server joins each write into one buffer, puts the last PAT and PMT in front of every key frame and flags only those buffers as places to start; the null and PCR-only packets a padded multiplex writes ahead of a key frame do not keep it from being one. `multisocketsink` keeps a key frame interval (`time-min`) and starts each reader at the latest one (`sync-method=latest-keyframe`); the muxer's `HEADER` flags come off, because `multisocketsink` would drop those buffers. Measured on the Panasonic: ten of ten starts, against three to five of ten before.

The first program table lists every track: the muxer's input is held until each track has caps, on every multiplexed path (DLNA, the Cast fallback, Miracast). A 60 Hz screen's picture reaches the muxer before its sound. Measured on the same Panasonic with a 60 Hz screen and its sound under GStreamer 1.28.10: shown a first table with the picture alone, then one that adds the sound, the set gave up about two seconds into its third connection and stayed black while reporting `PLAYING`, one start in four; with every track in the first table, six of six played.

`mpegtsmux` output does not otherwise carry the H.264 `DELTA_UNIT` markings `multisocketsink` keyframe recovery expects. A soft-limit jump could therefore cut into a transport/PES packet sequence rather than resume at a complete decodable keyframe. DLNA uses no such recovery: a reader exceeding the hard limit is disconnected, the server returns a queue-limit error, and the session tears down normally. Restarting the transmission starts a fresh stream. Healthy readers keep the same continuous stream and incur no intentional waiting for this limit. See [GStreamer's socket queue semantics](https://gstreamer.freedesktop.org/documentation/tcp/multisocketsink.html).

## Discovery is SSDP, not mDNS

The two share nothing but multicast. `avahi-browse` cannot see a DLNA television at all, so a network that looks empty to it may be full of renderers, and both providers have to run. The search names `MediaRenderer:1` rather than `ssdp:all`; both work against real hardware, and the narrow one spares us discarding every router and printer. A device is keyed by its `USN`, not its address, so a television that returns on a new DHCP lease is the same television.

## The ordering that matters

A renderer fetches the URL from inside `SetAVTransportURI`, before `Play`: pointed at an unreachable address, it answers `500` with UPnP `errorCode 716, Resource not found`. The stream server must already be accepting when the handshake runs. Handing the URL over first and serving afterwards deadlocks the SOAP call against our own accept loop, and the session fails with a network error that blames the control URL.

Expect the television to open and close a few connections before it settles: it probes with `HEAD` and `getcontentFeatures.dlna.org: 1` before committing to a single `GET`.

## Framing, and the trap in it

Ask for `Connection: close` and a Panasonic will answer with a `Content-Length` and hold the socket open anyway. A client that reads to EOF hangs for its whole timeout on every call. Frame by `Content-Length`, with EOF only as the fallback.

The same asymmetry runs the other way: our *response* carries no length, because the stream has no end. `transferMode.dlna.org: Streaming` and `DLNA.ORG_FLAGS=8d100000…` (sender-paced, s0- and sn-increasing, streaming transfer mode, DLNA 1.5) are what tell the renderer this is live content rather than a file to download. The same flags go in the DIDL-Lite `res` element, because a renderer that sees the two disagree believes the metadata. A file sent this way adds connection stalling (bit 21, `8d300000…`): with it a Panasonic TX-75GX880 lists and accepts `Pause` and keeps the connection through it, where without it it lists only `Stop,Play` and answers `Pause` with 500. A shared screen keeps the plain flags, since a pause from the remote would stall a stream that is still being produced. Music the renderer lists, and a film in a container and DLNA profile it lists (8-bit H.264 with AAC or MP3), is not streamed at all: it is served as the file, byte-seekable (`DLNA.ORG_OP=01`, flags `01700000…`), and driven with `Seek` and `RenderingControl`.

## Evidence and limits

Every measurement here comes from one renderer, a Panasonic 75GX880 over Ethernet. It is the interoperability oracle for this protocol in the same way a physical Chromecast is for Cast, and one model cannot speak for the installed base. `cargo run -p nd-dlna --example dlna_probe` runs discovery, the description and each SOAP action in order and prints what came back; it is the first thing to reach for when a new device misbehaves.

The DLNA guidelines themselves are member-only documents. The open implementations that encode them (`libdlna`, `GUPnP`, `dleyna`) agree on the flag bits.

Untested: any renderer that is not this television, and the `ContentDirectory` half of the protocol (serving our own media library), which is a different feature and not implemented.
