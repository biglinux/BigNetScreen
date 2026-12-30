# Chromecast / Google Cast

## Two ways to send

- **Mirroring** starts the receiver's Cast Streaming application, agrees on the streams with OFFER and ANSWER over the control channel, then sends encrypted H.264 and Opus frames over Cast RTP. There is no container and no media player: the delay is the one negotiated.
- **HTTP** starts the Default Media Receiver and serves H.264 and AAC in MPEG-TS (`video/mp2t`). The receiver buffers a few seconds. It is the fallback when a receiver cannot mirror, and the way files are sent.

## Clocks and frames

- Take a frame's time through its sample's SEGMENT before building the RTP timestamp. An encoder's PTS is not the time since the session started.
- A sender report pairs one reference time with one RTP time, and the reports of sound and picture share the reference clock.
- Frame IDs are counted in full here and sent as eight bits. Only a frame that is sent gets an ID.
- After a dropped frame, resume the picture at the next keyframe.
- The span of frames not yet acknowledged is limited, before the first acknowledgment too. Late or reordered feedback never moves it back.
- Sound and picture have a pacer each, so a sound packet never waits behind a video frame.
- SSRCs follow Open Screen's ranges for the priority of sound and picture.

The receiver announces the largest size, frame rate, pixels per second and bitrate it accepts; the session stays inside them and refuses an answer it cannot parse. The low-delay profile changes the playout delay during a session with the adaptive-latency packet extension. The OFFER does not announce the extension, so a receiver that ignores it keeps its delay.

The bitrate follows what the link carries, within fixed limits. It is not a full congestion control.

## Two players

Before the OFFER, the session reads `cast_build_revision` from `http://<receiver>:8008/setup/eureka_info`. Google Cast 3.74 moved mirroring on Google TV from the device's own player to Chromium's, and the two time frames differently.

**Own player** (before 3.74, and older Chromecasts): a frame appears at the sender's reference time plus the playout delay, so the delay asked for is the delay seen. The session keeps a low fixed delay, sends a silent sound track when there is no sound, and a sender report every 500 ms. This gave the lowest delay measured.

**Chromium** (3.74 and later, and any receiver whose build cannot be read): frames appear by their timestamps, against a clock that starts at the first frame and can only stop. Every late frame therefore adds its lateness for good.

- A playout delay of zero ends the session.
- With sound, the clock is the sound's and the picture follows it, so a session without sound sends no sound track.
- Without sound, the low-delay profile stamps the picture 400 ms behind the capture after two seconds, then moves it 0.5 % further, so frames appear as soon as they are decoded.
- Shortening the sound's queue moves the sound and not the picture, which breaks lip sync.

## Ending a session

1. Send STOP for the session that was started, with the heartbeat still running.
2. Wait until the receiver's status no longer lists it.
3. Close the application's connection, then the platform's.

Never stop another sender's session, restart the receiver, or start the HTTP fallback before the mirroring session is confirmed over. An error while closing is reported even when the person cancelled. The window can close before this ends, because the service does it.

## References

- [Cast media documentation](https://developers.google.com/cast/docs/media)
- [Open Screen source](https://chromium.googlesource.com/openscreen/), the reference for Cast Streaming
- [Security](../SECURITY.md#chromecast-identity) for how a receiver's identity is checked
- [Testing](testing.md#hardware-matrix) for what to check on a real device
