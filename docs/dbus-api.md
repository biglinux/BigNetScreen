# D-Bus interface

How a program finds receivers, shares to one and controls what it plays, through the BigNetScreen session service.

The window, `bignetscreenctl` and external players all use this interface. `crates/nd-service/src/dbus.rs` defines it, `crates/nd-service/src/wire.rs` defines what its tuples hold, and its Rust proxy is `nd_service::dbus::ServiceProxy`.

| | |
| --- | --- |
| Bus | session |
| Name | `br.com.biglinux.BigNetScreen.Service` |
| Path | `/br/com/biglinux/BigNetScreen` |
| Interface | `br.com.biglinux.BigNetScreen1` |

## Start and stop

A call or a property read starts the service. To see whether it is installed without starting it, ask the bus for `ListActivatableNames`, and `ListNames` to see whether it runs.

The service leaves after three minutes with nothing shared and no method called. A client that stays open calls `KeepAlive` once a minute. A session keeps the service running by itself.

Read the properties once, then follow `PropertiesChanged`. Nothing needs polling.

## What stays the same

- The tuples below do not gain, lose or reorder fields. New data gets a new property or method.
- A new value may appear in a field that holds a name, such as `Status.kind`. Show one you do not know as it is.
- `PlayerApi` goes up when the player methods change. A player accepts only the numbers it knows.
- Nothing the service sends is translated. It may run without the person's locale, so a client writes its own sentences from the names.

## Errors

A refused call fails with one of these names, after `br.com.biglinux.BigNetScreen1.Error.`. Compare the name; the message ends with a fixed text that older clients search for.

| Name | Why |
| --- | --- |
| `StreamRunning` | Something is shared already. |
| `UnknownReceiver` | No receiver with that id is on the network. |
| `NotCastable` | The receiver can be listed but not shared to. |
| `NoPlayerControls` | A player asked for a receiver that is neither Cast nor DLNA. |
| `NotThePlayer` | The session id is over, or another connection started it. |
| `NothingPlaying` | A control came with no file playing. |
| `ScreenNeedsWindow` | A program other than the window named a screen. |
| `StoppedReading` | `Stop` came while the files were being read. |
| `SettingsUnreadable` | The settings file cannot be read, so whether to send sound is unknown. The message says why. |
| `NdiUnavailable`, `NdiCpuUnsupported` | The NDI plugin did not load, or its runtime does not support this processor. |
| `WebRtcUnavailable` | GStreamer's WebRTC plugins are not installed. |
| `IdentityChanged` | The receiver did not prove it is the device used before. |
| `IdentityUnanswered` | A receiver used before did not answer in time. |

A bad argument fails with `org.freedesktop.DBus.Error.InvalidArgs`, and a call kept for the window with `org.freedesktop.DBus.Error.AccessDenied`. Any other failure is `org.freedesktop.DBus.Error.Failed` with its cause as the message.

A share that starts and then fails answers the call first. Its cause, ending with the same texts, arrives in `Status.detail` and in the receiver's `detail`.

## Methods for any client

| Method | Effect |
| --- | --- |
| `KeepAlive()` | Restarts the three minutes. |
| `RestartWhenIdle()` | Leaves once nothing is shared, so the next call loads a runtime installed meanwhile (NDI). A service started with `--foreground` ignores it. |
| `Rescan()` | Looks for receivers again. |
| `SetAutoDiscovery(b on)` | Changes the person's setting. Do not change it to fill a list of receivers: call `Rescan`. |
| `ReloadSettings()` | Reads the settings file again. |
| `Screens() → a(ss)` | The connector and description of each screen the window can name in `Cast`. Empty where the compositor does not stream screens directly. |
| `Cast(s id, s source, a(ss) page_text)` | Shares `monitor`, `window` or `virtual`. |
| `SendMedia(s target, as paths)` | Sends 1 to 1000 files, by absolute path. |
| `ControlMedia(s command, d argument, s path)` | Controls the files playing. |
| `Stop()` | Ends whatever is shared, whoever started it. |

Only the window casts without a dialog. For every other program the desktop asks the person what to share, every time, and the window alone may add a screen to the source (`monitor:DP-1`).

The window also keeps `ForgetIdentity(s id)` to itself: it forgets the device remembered for a Chromecast refused with `IdentityChanged`, so the next one that answers is trusted, and that may be [an impostor](../SECURITY.md#chromecast-identity).

`Cast` takes a receiver's id, `local:webrtc-publisher` for web browsers or `local:ndi-publisher` for NDI. `page_text` translates the page a web browser shows, by the keys of `nd_service::web_page_text`; it may be empty.

`ControlMedia` takes `play`, `pause`, `toggle-pause`, `next`, `mute` and `unmute`; `seek` with signed seconds, `seek-to` with seconds from the start and `volume` from 0 to 1 in `argument`; and `remove` with the queued file in `path`. An answer means the command was queued. A command the receiver then refuses shows in `Media.control_detail`.

## Methods for a player

A player owns the session it starts. Only the connection that started it can control it, and the session ends when that connection leaves the bus.

1. Read `PlayerApi` and accept 4.
2. Start with one of the methods below. Each starts only with nothing shared and returns the session's id.
3. Control it with `ControlPlayer(s id, s command, d argument, s path)`, which takes the commands of `ControlMedia` and `stop`. Never call `Stop`, which ends other programs' sessions.
4. Follow `Media` and `PlayerSession`.

| Method | Plays |
| --- | --- |
| `StartPlayer(s target, as paths, (dbdbu) start) → s` | Files, each with its first audio track and no subtitle. |
| `StartPlayerWithTracks(s target, as paths, (dbdbu) start, (iis) tracks, a{sv} subtitle_style) → s` | Files, the first with the tracks and subtitle style given. |
| `StartPlayerUrl(s target, s uri, s content_type, s title, b audio, (dbdbu) start) → s` | One HTTP or HTTPS address. |

**`start`** is where playback begins:

| Field | Meaning |
| --- | --- |
| `d` seconds | The position. |
| `b` paused | Start paused. |
| `d` volume | From 0 to 1. |
| `b` muted | Start muted. |
| `u` height | The 16:9 frame a file decoded here is sent in, from 240 to 2160. 0 picks the smallest that holds the picture. A receiver that plays the file itself ignores it. |

**`tracks`** is for the first file, the one the player shows:

| Field | Meaning |
| --- | --- |
| `i` audio | The place among the file's audio tracks, from 0 to 63 in the container's order. -1 for no sound. |
| `i` subtitle | The place among its subtitle tracks, or -1 for none. |
| `s` subtitle file | The absolute path of a file up to 16 MiB, which wins over a subtitle track. Empty for none. |

**`subtitle_style`** holds the player's subtitle settings, named as mpv's without `sub-`. A missing key keeps the default, an unknown one is ignored, whatever its type, and a bad value refuses the call.

| Keys | Type |
| --- | --- |
| `font` | `s` |
| `size`, `margin` | `i`, in mpv's scaled pixels of a 720-line picture |
| `bold` | `b` |
| `color`, `outline-color`, `shadow-color` | `s`, `#AARRGGBB` |
| `backdrop` | `s`, `outline` or `box` |
| `outline-size`, `shadow-offset` | `d` |

How a file reaches each receiver, played there or decoded here, is in [media files](../ARCHITECTURE.md#media-files). An address can carry an access token, so `Media` and the log leave it out.

## Properties

All are read-only and announce their changes.

**`Receivers`**, `a(ssssbssuuu)`: the receivers found.

| Field | Meaning |
| --- | --- |
| `s` id | What `Cast`, `SendMedia` and the player methods take. |
| `s` display name | From the network: escape it before a terminal shows it. |
| `s` kind | `chromecast`, `dlna`, `airplay`, `wfd-p2p`, `wfd-mice`, `ndi`, `webrtc` or `dummy`. |
| `s` address | IP or MAC address, or empty. |
| `b` castable | False for one that can only be listed. |
| `s` state | `disconnected`, `connecting`, `ensuring-firewall`, `wait-socket`, `wait-streaming`, `streaming` or `error`. |
| `s` detail | The cause of an `error`. |
| `u` `u` `u` width, height, frames per second | What the two ends agreed on, or 0. |

**`Session`**, `(ssssssuuuibtss)`: the stream this computer sends, a screen or a file decoded here. The id is empty when there is none, also while a receiver plays a file itself.

| Field | Meaning |
| --- | --- |
| `s` id, `s` display name, `s` kind, `s` address, `s` state | As in `Receivers`. |
| `s` source | `monitor`, `window` or `virtual`; empty for a file. |
| `u` `u` `u` width, height, frames per second | What the two ends agreed on, or 0. |
| `i` receivers | How many receive the stream; negative when the protocol cannot tell. |
| `b` measurable | Whether the round trip can be measured. |
| `t` round trip | Milliseconds, or 0. |
| `s` url, `s` pin | How a web browser joins. |

**`Status`**, `(suss)`: what the service is doing.

| Field | Meaning |
| --- | --- |
| `s` kind | `idle`, `searching`, `found`, `empty`, `discovery-off`, `connecting`, `streaming`, `sending`, `stopping`, `error` or `ndi-runtime-missing`. |
| `u` count | How many receivers were found, for `found`. |
| `s` display name | The receiver, for `connecting` and `streaming`. |
| `s` detail | The cause of an `error`, or `without-sound` for a `streaming` whose receiver takes the picture alone. |

**`Media`**, `(bsasuuttbbbbss)`: the files being sent.

| Field | Meaning |
| --- | --- |
| `b` active | Whether anything is being sent. |
| `s` title | The one playing. |
| `as` queue | Absolute paths, in order. |
| `u` index, `u` total | The place in the queue, from 1, and its length. |
| `t` position, `t` duration | Milliseconds; a duration of 0 is unknown. |
| `b` paused | |
| `b` can pause, `b` can seek | Whether this receiver obeys them. |
| `b` finished | The queue reached its end. |
| `s` detail | What ended the sending, if something did. |
| `s` control detail | The last control that failed, which does not end the sending. |

**`PlayerSession`**, `(sssdbbb)`: the id, the owner's connection and the receiver of a player's session, then its volume, whether it is muted, and whether this receiver can change each. The texts are empty when no player owns one.

| Property | Meaning |
| --- | --- |
| `PlayerApi`, `u` | The version of the player methods: 4. |
| `Issues`, `a(ss)` | Each protocol whose discovery could not start, and why. |
| `LinkProbe`, `s` | `pending`, `unreachable`, or `available` when `Session` holds the round trip. |
| `VirtualAvailable`, `b` | Whether this desktop can make a screen only for the share. |

## Try it

```sh
gdbus introspect --session --dest br.com.biglinux.BigNetScreen.Service \
  --object-path /br/com/biglinux/BigNetScreen
gdbus monitor --session --dest br.com.biglinux.BigNetScreen.Service
busctl --user get-property br.com.biglinux.BigNetScreen.Service \
  /br/com/biglinux/BigNetScreen br.com.biglinux.BigNetScreen1 Status
```

[Command line](command-line.md) describes `bignetscreenctl`, which does most of this from a terminal.
