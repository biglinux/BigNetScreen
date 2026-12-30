# Security

## Reporting a vulnerability

[Open a private report](https://github.com/biglinux/BigNetScreen/security/advisories/new). Do not open a public issue.

Say which version (`bignetscreen --version`), which receiver type, what an attacker needs and how to reproduce it. Leave out captured screens, stream addresses, PINs, passwords, private keys and full packet captures.

Only the latest release gets security fixes. BigLinux publishes rolling builds, so an update brings them.

## Where it is safe to use

BigNetScreen is for trusted local networks. Never forward its ports to the Internet, and never run it as root.

| Path | Is the receiver proved? | Is the content encrypted? |
| --- | --- | --- |
| Chromecast mirroring | From the second connection on | Yes |
| Chromecast over HTTP, files included | From the second connection on | No |
| DLNA | No | No |
| Miracast over Wi-Fi Direct | No | By the Wi-Fi link only |
| Miracast over the local network | No | No |
| Web browser | The viewer types a PIN | Picture and sound yes; the page and the PIN no |
| NDI | No: anyone on the network can watch | No |

### Chromecast identity

The first time a Chromecast is used, BigNetScreen remembers the device key it proves, under the identity discovery gave it (`$XDG_DATA_HOME/bignetscreen/cast-receivers`). A later connection that proves another key, or none, is refused until you choose **Trust again** in the window, the only program the service takes that from. The proof is a signature over a fresh number and the session's TLS certificate.

The first connection is not checked against Google's certificate authority, and revocation is never checked: an impostor present that first time is remembered in place of the real device. A receiver that never answered the challenge is accepted without an identity check.

### Streams and files over HTTP

The servers for Cast and DLNA listen only on the interface facing the receiver, and answer only its IP address and an address containing a random token. They serve the files you chose, never a path from the request. Someone able to read the network's traffic can still read the stream.

### Miracast over the local network

The receiver connects back to this computer, and only the address that was called may open the session. Whoever answers under a television's name gets the picture.

### Browser

Picture and sound go straight from this computer to the viewer: no outside server takes part, and the router is not asked to open a port.

Five wrong PINs from one address lock that address out for 30 seconds, and twenty from all addresses lock the page for everyone. Each later lockout of the same share lasts twice as long, up to 15 minutes. The media server behind the page listens on 127.0.0.1 without the PIN, so on a computer with several accounts another local user can watch.

## Programs on the same desktop

Programs you run outside a sandbox are trusted. They can already read your settings, load code into BigNetScreen, press the desktop's dialogs through accessibility or capture the screen themselves; BigNetScreen does not contain them.

It does ask for consent. Only the window shares without a dialog: the service recognizes it by its executable, `bignetscreen` in the directory of `bignetscreend`. A share asked by any other program, `bignetscreenctl` included, goes through the desktop's screen-sharing dialog every time and cannot name a screen. No setting turns this off, because those programs can change the settings.

A Flatpak application cannot reach the service unless it was granted `--talk-name=br.com.biglinux.BigNetScreen.Service` or the whole session bus. The PIN of a browser share is visible to every program on the session bus.

## Limits kept in the code

- Every message, header and body read from the network has a maximum size, and every wait on a receiver has a deadline. The one exception is sending a file to a player that paused: it lasts until the player reads on, the session ends or another request needs its place.
- A firewall rule BigNetScreen adds is temporary and removed after the share; a rule that existed before is never removed.
- The permission tokens the desktop gives for screen capture are stored in files only you can read.
- The NDI runtime is proprietary and not included. **Install** in the window builds a third-party recipe from the AUR; review it first if you do not trust its author.
