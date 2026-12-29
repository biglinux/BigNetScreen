# DLNA renderers

How BigNetScreen shares to a DLNA television, and the rules a change has to keep.

`nd-dlna` discovers renderers and controls playback. `nd-core` captures, encodes and serves the live MPEG-TS stream. `nd-chromecast` sends files to it. Validate a change with `cargo test --locked -p nd-core -p nd-dlna -p nd-chromecast`, then with a television.

Every number measured here comes from one renderer, a Panasonic TX-75GX880 on Ethernet. Record the model and firmware when another one behaves differently.

## Find a renderer

DLNA is announced over SSDP, so `avahi-browse` never shows such a television. The search names `MediaRenderer:1` rather than `ssdp:all`, which every router and printer answers too.

A renderer is known by its `USN`, not its address: one that comes back with another DHCP lease is the same television.

It is listed when its description announces the standard `AVTransport` service, in any version. `RenderingControl` and `ConnectionManager` are used when present. Each action goes out under the service type the renderer announced, in `SOAPACTION` and in the action's namespace, as the [UPnP Device Architecture 2.0](https://openconnectivity.org/upnp-specs/UPnP-arch-DeviceArchitecture-v2.0-20200417.pdf) requires (§3.1.1). A Philips 50PUG6513/78 announces version 3 and is addressed as version 3. Only `urn:schemas-upnp-org:service:<name>:<integer>` passes, because the type is copied into a request header and an XML attribute.

## Start in this order

1. Start the stream server.
2. Run the capture pipeline until its first picture flows.
3. Send `SetAVTransportURI`, then `Play`.

The renderer fetches the URL from inside `SetAVTransportURI`. With no server accepting, it answers 500 with UPnP error 716 (Resource not found), and the message blames the control URL.

While it starts, the television opens several connections. It probes with `HEAD` and `getcontentFeatures.dlna.org: 1`, and the first `GET` lasts a few tens of milliseconds. It gives up when it finds no video there, or part of a picture whose tables and SPS it has not seen. So each reader starts at the latest key frame:

- The muxer writes each table and frame by itself, and the stream server joins each write into one buffer.
- The server puts the last PAT and PMT before every key frame and flags only those buffers as places to start. Null and PCR-only packets ahead of a key frame do not change that.
- `multisocketsink` keeps one key frame interval (`time-min`) and uses `sync-method=latest-keyframe`.
- The muxer's `HEADER` flags come off, because `multisocketsink` drops the buffers that carry them.

The Panasonic then started ten times out of ten, against three to five without it.

The first program table has to list every track, on DLNA, the Cast fallback and Miracast. The muxer's input waits until each track has caps, since a 60 Hz screen's picture arrives before its sound. Shown a table with the picture alone and then one with the sound, the Panasonic stayed black while it reported `PLAYING`, one start in four.

## Say that the stream is live

The answer has no length, because the stream has no end. `transferMode.dlna.org: Streaming` and `DLNA.ORG_FLAGS=8d100000…` tell the renderer that it is live and not a file to download. The flags mean sender-paced, s0 and sn increasing, streaming transfer and DLNA 1.5. The same flags go in the DIDL-Lite `res` element: a renderer that sees the two disagree believes the metadata.

| What is sent | Flags | Effect |
| --- | --- | --- |
| A shared screen | `8d100000…` | No pause from the remote: it would stall a stream still being produced. |
| A file decoded here | `8d300000…`, connection stalling (bit 21) | The Panasonic accepts `Pause`. Without the bit it lists only `Stop,Play` and answers 500. |
| A file the renderer plays | `01700000…`, `DLNA.ORG_OP=01` | Served as the file, driven with `Seek` and `RenderingControl`. |

[Media files](../ARCHITECTURE.md#media-files) says which files a renderer plays itself. Never announce a DLNA profile name unless codec, sound, size, level and transport all conform to it.

Asked for `Connection: close`, the Panasonic answers with a `Content-Length` and holds the socket open. Read its answers by that length, with the end of the connection only as the fallback, or every call waits for its whole timeout.

## Measure the picture in pixels

A portal can announce compositor coordinates. A 2560×1440 desktop with fractional scaling announced 2327×1309, and encoding at that size sent 2326×1308.

The pipeline negotiates `VideoTarget::UpTo` against the real video caps. The person's preference is a ceiling: a smaller source keeps its size and a larger one is scaled down. The default ceiling is 1080p. The television negotiates neither the size nor the frame rate.

The caps can still change after the renderer has the URL. The session then publishes the new size and updates the encoder and multiplex rate, where the encoder allows it. `res@resolution` is left out of the DIDL-Lite rather than filled with a guess.

## Where the delay comes from

The path is capture, encoding, MPEG-TS, HTTP over TCP, and the television's own player. Most of the delay is in that player's buffer, which a shorter queue here cannot empty.

- The stream has no B-frames, repeats its codec headers and is written without waiting for the clock.
- The multiplex rate is constant, padded with null packets. A player that waits for a number of bytes would otherwise wait long on a still screen: about 6 s at 0.32 Mbit/s without padding, 2 s at 8 Mbit/s and 1.5 s at 20 Mbit/s.
- `AVTransport` has no control for the playback buffer. `SyncOffset` in version 3 belongs to the optional CLOCKSYNC feature, which the Panasonic does not announce ([specification, §5.2.31](https://openconnectivity.org/wp-content/uploads/2015/11/UPnP-av-AVTransport-Service.pdf)).

Compare a change to the format or the padding with the same content on the same receiver.

## Hold a slow reader, then let it go

The socket queue holds eight seconds at the first multiplex rate, between 1 and 32 MiB. It has to outlast a reader that stalls: after a `Pause` the Panasonic goes on reading for about 3 s. A healthy reader queues nothing, so the limit adds no delay.

Each stream socket keeps a kernel send buffer of 256 KiB, which the kernel doubles. Left to autotuning it grows toward `net.ipv4.tcp_wmem`, 32 MiB on BigLinux. A stopped reader then left 18.5 MB there, where the queue limit could not see it.

A reader past the limit is disconnected and the session ends with a queue-limit error. It is not moved to a later key frame: `mpegtsmux` does not mark its output with `DELTA_UNIT`, so `multisocketsink` could resume in the middle of a packet sequence ([its queue semantics](https://gstreamer.freedesktop.org/documentation/tcp/multisocketsink.html)).

When the remote pauses a file decoded here, the session sees `PAUSED_PLAYBACK` at its next poll, within 3 s, and pauses the pipeline. It resumes at `PLAYING`.

## Try a renderer by hand

```sh
cargo run -p nd-dlna --example dlna_probe
```

It searches, reads the description of the first renderer that answers, sends it `Stop`, `SetAVTransportURI` and `GetTransportInfo`, and prints every answer. What that renderer was playing stops. Nothing serves the address it sends, so error 716 there is normal; a timeout or another error is not. Start with it when a new television misbehaves.

The DLNA guidelines are open to members only. The flag bits here are the ones `libdlna`, `GUPnP` and `dleyna` agree on. Serving a media library (`ContentDirectory`) is not implemented.
