# Configuration

BigNetScreen keeps the choices made in its window in one text file, and reads a few
environment variables meant for diagnosing a receiver or a driver. Neither is needed
for normal use.

## Settings file

The file is `$XDG_CONFIG_HOME/bignetscreen/settings.conf`, or
`~/.config/bignetscreen/settings.conf` when that variable is unset or relative. The
window writes it whenever a control changes; it can also be edited by hand. The
window reads it again each time it comes to the front, and the service at the start of
each sharing session, so a hand edit applies to the next one.

Each line is `key = value`. A line starting with `#` is a comment; a `#` after a value
belongs to the value. A number outside the range of `fps`, `mic_volume`,
`custom_width` or `custom_height` becomes the nearest one allowed. An unknown key or a
value that does not parse, a negative number included, keeps the default, so a typo
never stops the application; `system_audio` becomes `false` and `virtual_audio` `true`
instead, which send less sound. The window keeps such a line until you change that
setting or restore the defaults, and always keeps your comments. A file that exists
but cannot be read is left untouched: the settings read before stay in force, or the
defaults when there were none, and the window saves nothing until it comes to the
front with the file readable again. With no settings read before, sharing is refused
until the file can be read: the defaults may send sound you turned off.

| Key | Values | Default | Meaning |
| --- | --- | --- | --- |
| `protocol` | `auto`, `miracast`, `cast` | `auto` | Which receivers to look for: all, only Miracast (Wi-Fi Direct and the local network), or only the local network (Chromecast, DLNA, AirPlay and Miracast without Wi-Fi Direct). |
| `quality` | `max` (2160p), `ultra` (1440p), `high` (1080p), `medium` (720p), `low` (480p), `900p`, `800p`, `1200p`, `1600p`, `ultrawide` (3440x1440), `custom` | `high` | The largest picture sent. The receiver and encoder may lower it. |
| `custom_width`, `custom_height` | 160 to 7680, rounded down to even | 1920, 1080 | The size used by `quality = custom`. |
| `fps` | 1 to 60 | 30 | Frames per second asked of the encoder. |
| `system_audio` | `true`, `false` | `true` | Send what the computer is playing. |
| `virtual_audio` | `true`, `false` | `false` | Offer a virtual sound card and send only what is routed to it. |
| `microphone` | `true`, `false` | `false` | Mix the microphone into the sound that is sent. |
| `mic_volume` | 0 to 100 | 80 | Microphone gain. |
| `auto_discovery` | `true`, `false` | `true` | Search for receivers as soon as the application starts. |
| `latency` | `low`, `responsive`, `film` | `responsive` | Favor low delay or smooth playback. |
| `device_name` | text | empty (the host name) | How this computer names itself to a receiver. |
| `port` | 0 to 65535 | 0 (the system picks) | A fixed port for a receiver to connect back to, for a firewall managed by hand. |
| `hardware_encoding` | `true`, `false` | `true` | Encode on the graphics card when one works. Turn it off when a driver produces a wrong or missing picture without an error. |

`film_mode = true`, written by older versions, is read as `latency = film` and never
written again.

## Diagnostic environment variables

These change one decision for one run, to compare or bisect a problem. Set them on
the service, which does the streaming: stop sharing, wait for the service to exit
(or end it), then start it in a terminal with
`BIGNETSCREEN_ENCODER=x264enc bignetscreend --foreground`. They are not settings:
values and names can change between versions.

| Variable | Effect |
| --- | --- |
| `BIGNETSCREEN_FPS_LOG=1` | Log each second the frame rate arriving from the compositor and leaving the encoder. |
| `BIGNETSCREEN_LATENCY` | Set to anything: log every five seconds how old frames are at each pipeline stage, on this computer only. |
| `BIGNETSCREEN_ENCODER` | Use this H.264 encoder element (for example `vah264enc`, `x264enc`) when installed, overriding the driver rules and the hardware setting. |
| `BIGNETSCREEN_GPU_PATH=1` | Cast mirroring: keep frames on the graphics card between capture and encoder (DMA-BUF and GL). Acts only with the `nvh264enc` encoder and a screen no larger than the picture sent. Fails to start where that interop is missing. |
| `BIGNETSCREEN_CAPTURE` | `portal` or `mutter`: force the capture backend of the window's casts. Casts from other programs always use the portal. |
| `BIGNETSCREEN_CAPTURE_KEEPALIVE_MS` | Milliseconds between repeated frames when the compositor sends no damage (1 to 5000, default 33). |
| `BIGNETSCREEN_AUDIO_BUFFER_MS` | The audio capture buffer in milliseconds (5 to 500, default 40). |
| `BIGNETSCREEN_PIPELINE_LATENCY_MS` | The pipeline latency in milliseconds, replacing the profile's. |
| `BIGNETSCREEN_GOP` | Frames between key frames, at least 1. Without it: one second of frames, ten for Miracast, and no fixed distance in Cast mirroring. |
| `BIGNETSCREEN_RTP_SYNC=1` | Miracast: pace RTP output to the clock, as the film profile does. |
| `BIGNETSCREEN_CAST_BITRATE_KBPS` | Cast mirroring: the video bitrate in kbit/s, from 500 to what the pacer sends (22015). |
| `BIGNETSCREEN_CAST_TARGET_DELAY_MS` | Cast mirroring: the receiver's playout delay (0 to 1000), fixed for the whole session, which stops the low-latency profile from moving it. Current receivers end a session offered 0. |
| `BIGNETSCREEN_CAST_RTCP=0` | Cast mirroring: stop sending RTCP sender reports. |
| `BIGNETSCREEN_CC_SYNC_METHOD` | Cast HTTP: the stream's sync method (default `next-keyframe`). |
| `BIGNETSCREEN_CC_LAG_TARGET` | Cast HTTP: the starting lag target in seconds (default 0.9). |
| `BIGNETSCREEN_CC_DRAIN_RATE` | Cast HTTP: the playback rate used to drain lag (default 1.2). |
| `BIGNETSCREEN_CC_NO_DRAIN` | Set to anything: Cast HTTP never speeds playback up to drain lag. |
| `NETWORK_DISPLAYS_DUMMY` | Set to anything: list two fake receivers, for testing the interface without a real one. |

`BIGNETSCREEN_LOCALEDIR` points the window at compiled translations that are not
installed (`make run` builds them in the checkout and sets it). `BIGNETSCREEN_LAYOUT_DIR`, `BIGNETSCREEN_LEAK_CYCLES`
and `BIGNETSCREEN_MEDIA_TEST_SNAPSHOT` are read only by tests; the first two are
described in [testing](testing.md).
