# Command-line programs

## bignetscreen

The window. Without arguments it opens; the options below print and exit
without a display.

| Option | Effect |
| --- | --- |
| `-h`, `--help` | Print the usage and exit. |
| `-V`, `--version` | Print the version and exit. |

Any other argument prints the usage and exits 2; no window opens.

## bignetscreend

The session service. D-Bus starts it when a client asks for
`br.com.biglinux.BigNetScreen.Service`, and it exits a few minutes after the
last session ends. A client can ask it to restart with `RestartWhenIdle`: it
then exits as soon as nothing is being shared, and the next call starts a fresh
process. With `--foreground` it ignores that request.

| Option | Effect |
| --- | --- |
| `--foreground` | Stay running when idle instead of exiting. |
| `-h`, `--help` | Print the usage and exit. |
| `-V`, `--version` | Print the build date the package is named by, and exit. |

| Exit status | Meaning |
| --- | --- |
| 0 | Stopped normally, or printed the help or version. |
| 1 | The service could not start, for example the session bus is unreachable. |
| 2 | An unknown argument; nothing started. |

## bignetscreenctl

A client of the same D-Bus interface the window uses. Any command starts the
service when it is not running. `-h` or `--help` anywhere, `help` or no command
print the usage; `-V` or `--version` prints the version.

| Command | Effect |
| --- | --- |
| `list` | The receivers found, one per line, tab separated: id, name, kind, state, address, and `yes` or `no` for whether it can be shared to. |
| `status` | What the service is doing, in one line. |
| `watch` | The status again at every change, until interrupted. When the service leaves, one line says so, and the status returns with it. |
| `rescan` | Look for receivers again. |
| `discovery on`, `discovery off` | Look for receivers on its own, or only when asked with `rescan`. |
| `screens` | The screens the window can stream directly when the compositor allows it: connector and description. |
| `cast <id> [source]` | Share with a receiver; `source` is `screen` (default), `window` or `virtual`. The desktop's screen-sharing dialog asks what to share every time, because only the window casts without it. `virtual` gets the virtual screen that dialog offers, at the size the desktop chooses, or the desktop's refusal. `screen:<connector>` is refused: the dialog cannot be told a screen. Two ids are not in the list: `local:webrtc-publisher` shares with web browsers and `local:ndi-publisher` publishes with NDI. |
| `stop` | End whatever is running. |
| `restart` | Restart the service as soon as nothing is being shared, so it loads a runtime installed since it started, such as NDI. A share in progress is never cut. |
| `send <id> <file>...` | Send files to a receiver. |
| `media play`, `pause`, `toggle-pause`, `next`, `mute`, `unmute` | Control what is playing. With nothing playing, every `media` command exits 1. |
| `media seek <seconds>` | Move back (negative) or forward. |
| `media seek-to <seconds>` | Move to a position from the start. |
| `media volume <level>` | Set the volume, from 0 to 1. |
| `media remove <file>` | Take a file off the queue. |

Text that came from the network (receiver ids and names, error details) is
printed with its control characters escaped. A reader that closes the output early,
as `head` does, ends the command quietly with status 0.

| Exit status | Meaning |
| --- | --- |
| 0 | The service accepted the command, or the usage or version was printed. Sharing and sending go on after the command returns: `status` and `watch` tell how they end. |
| 1 | The session bus or the service is unreachable, or the service refused. |
| 2 | A usage error: an unknown command, or a missing, malformed or extra argument. Nothing was sent to the service. |
