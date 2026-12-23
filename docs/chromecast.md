# Chromecast / Google Cast

## Two transports

Mirroring uses the receiver's Cast Streaming application, OFFER/ANSWER over the control channel, encrypted H.264/Opus access units in Cast RTP and RTCP feedback. There is no container on this path. The HTTP fallback launches the Default Media Receiver and serves H.264/AAC MPEG-TS (`video/mp2t`). MP2T is listed by Google's media documentation; receiver buffering still makes HTTP a different latency/compatibility choice.

## Clock, flow and decoder contracts

Convert encoded timestamps through the sample's SEGMENT before building RTP timestamps. Encoder PTS offsets are not elapsed session time. Audio/video Sender Reports must describe coherent reference-time/RTP pairs. Do not infer that a simple sender report is invalid just because another implementation also supports compound RTCP.

Frame IDs are expanded locally; the wire truncates them to eight bits. Bound the unacknowledged span and pending media duration, including startup before the first ACK. Reordered/stale feedback must not advance state incorrectly. Never advance an ID for a discarded encoded frame, and resume dependent video only at a keyframe after a drop. Repair history and queues are bounded. Pacing is cancellation-aware, and each track has its own pacer so an audio packet never waits behind a video frame; these bounds are not a complete adaptive bandwidth estimator.

Honor receiver-advertised dimensions/FPS/pixels-per-second/bitrate and reject malformed negotiation data. H.264 High interoperability and fallback policy need receiver validation; a generic h264 offer is not a negotiated guarantee of every profile/level. The low-latency profile moves the playout delay with the adaptive-latency packet extension; the OFFER does not advertise it, and a receiver that shows it ignores the extension keeps its delay. Session SSRCs follow Open Screen's audio/video priority ranges instead of being reused constants.

## Receiver players

Before the OFFER the sender reads `cast_build_revision` from the receiver's setup API (`http://<receiver>:8008/setup/eureka_info`). Google Cast 3.74 moved mirroring on Google TV from the device's own player into Chromium's media pipeline, and the two time frames differently:

- **Own player** (before 3.74, older Chromecasts): a frame shows at the sender's reference time plus the playout delay, so the delay asked for is delay on screen. The session keeps a fixed low delay, a silent audio track when there is no sound and a sender report every 500 ms, the setup that measured lowest there.
- **Chromium** (3.74 and later, and any receiver whose build cannot be read): frames show by their timestamps against a clock that starts with the first frame and only ever stops, so every late frame adds its lateness for good. Zero playout delay ends the session. With sound the clock is the sound's and the picture follows it, so a silent session sends no audio track; in the low-latency profile a video-only session stamps video 400 ms behind capture after two seconds and then 0.5 % further, so frames show as soon as they are decoded. Cutting the sound to shorten its queue moves the sound and not the picture on 3.74, which breaks lip sync.

## Ending a session

Keep the channel and heartbeat alive while targeted STOP is confirmed. Verify that the launched session ID is absent, then close its application connection and finally the platform connection. Do not reboot the receiver, stop another sender's session or start fallback over an unconfirmed old session. Preserve a teardown error even when the user requested cancellation. Window closure must retain the async runtime long enough for the same cleanup.

## Evidence and limits

Primary references are Google's [Cast media docs](https://developers.google.com/cast/docs/media) and the [Open Screen](https://chromium.googlesource.com/openscreen/) source. The Android SDK describes session management for its own API; do not equate sender disconnection with stopping every receiver application. Community repositories/issues can supply traces and hardware hypotheses, but test those hypotheses against the protocol and target firmware.

Receiver identity is trust on first use: DeviceAuth proves the same device key on every later connection, but the certificate is not chained to Google's root (see [security](../SECURITY.md)). Adaptive congestion control is incomplete. Sender-side limits do not promise increased receiver FPS. No unit test substitutes for the [physical reconnection/soak matrix](testing.md). Record the exact tree and mode with every measurement.
