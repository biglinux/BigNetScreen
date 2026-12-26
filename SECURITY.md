# Security

## Intended deployment

BigNetScreen is for trusted local networks, not an Internet-facing screen-sharing service. Desktop content can include confidential material; review the selected source and receiver before authorizing capture. No component should be run as root to share a screen.

Cast receivers are identified by trust on first use, as VLC does. After TLS, the sender sends a DeviceAuth challenge and verifies that the receiver's device certificate key signed a fresh nonce together with this session's TLS certificate. The first key a receiver proves is remembered under the identity chosen from discovery (`$XDG_DATA_HOME/bignetscreen/cast-receivers`); a later connection proving another key, or none, is refused. The device certificate is not chained to Google's Cast root CA and revocation is not checked, so the first connection is not authenticated: an impostor present then would be remembered instead of the genuine receiver. A receiver that never answered the challenge is accepted without an identity check. Cast RTP payload encryption is not a substitute for authenticated receiver identity. These remain explicit security limitations.

The HTTP stream and file servers used by Cast and DLNA bind to the interface toward the receiver and require a random path token plus the expected source IP. These restrictions do not provide TLS or protect against a hostile LAN/on-path adversary. Miracast over the local network sends the picture and sound as plain RTP and does not prove who the receiver is: whoever answers under a television's name gets the screen. Only the called receiver's address may open the session. The browser page, PIN exchange and WHEP control front door use HTTP; WebRTC media uses its own DTLS-SRTP transport. A PIN controls access, not confidentiality of the HTTP exchange. Five wrong PINs from one address lock that address out for 30 s, and twenty from all addresses together lock the page for everyone; each later lockout in the same publication lasts twice as long, up to 15 minutes. The WHEP element behind the front door listens on 127.0.0.1 without the token, so on a computer shared by several accounts another local user can watch a browser share. The PIN is published to the session's own D-Bus clients. Do not port-forward these services.

## Programs on the same desktop

Programs the same user runs outside a sandbox are inside the trust boundary. They can read the settings and restore tokens, load code into the window or the service (`LD_PRELOAD`, ptrace), drive the desktop's dialogs through accessibility, or call the compositor's capture APIs themselves; BigNetScreen does not contain them.

What it adds is consent against scripts and session-bus clients. The service casts without a dialog only for the window: the caller whose executable, as the bus identifies its process, is `bignetscreen` in the directory of `bignetscreend`. A cast from any other program, `bignetscreenctl` included, or from a caller it cannot identify, goes through the desktop's ScreenCast portal with no restore token, so the desktop asks every time; such a cast cannot name a screen. No setting turns this off, because the settings file and `ReloadSettings` are open to the same programs.

A Flatpak application cannot reach the service unless it was granted `--talk-name=br.com.biglinux.BigNetScreen.Service` or the whole session bus.

## Defensive boundaries

Network messages and HTTP headers/bodies have size limits. Sessions and queues need deadlines/capacity limits; cancellation must not leave a partial Cast control frame followed by another message. Files are served from the explicit selected list, not arbitrary URL paths. Persistent restore tokens use private file permissions and must not be copied into bug reports. Firewall rules are runtime-scoped and pre-existing user rules are not ours to remove.

Flatpak uses portal authorization and the minimum declared permissions for its supported paths. NDI's proprietary runtime is optional and not shipped with BigNetScreen. The optional AUR installation flow executes a third-party recipe only after a user action; users must trust that recipe and its upstream before authorizing installation.

## Reporting a vulnerability

Use the repository's private vulnerability-reporting feature when enabled. Otherwise contact the maintainer identified in `pkgbuild/PKGBUILD` privately before opening a public issue. Include commit, affected transport, prerequisites and a minimal non-sensitive reproduction. Do not post private screens, HTTP stream tokens, portal restore tokens, passwords, certificates containing private keys or full packet captures publicly.

Fixes should include a regression test and a statement of which threat is addressed. Unknown receiver identity, missing hardware validation and dependency advisories must remain visible in release notes until resolved. No audit here is a security certification.
