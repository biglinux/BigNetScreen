#!/usr/bin/env bash
# Build the external AUR recipe as the user; elevate only pacman and Avahi.
set -euo pipefail

# The build runs what it unpacks: honor a TMPDIR set because /tmp is noexec.
bns_install_dir=$(mktemp -d -t bignetscreen-ndi.XXXXXXXX)
trap 'rm -rf -- "$bns_install_dir"' EXIT

if ! /usr/bin/pacman -T base-devel git avahi >/dev/null; then
	/usr/bin/pkexec /usr/bin/pacman -S --needed --noconfirm base-devel git avahi
fi
# NDI receivers find this computer through Avahi. Before the runtime, because the
# window offers this script only while that is missing. A masked service stops
# here: whoever masked it decides.
if ! /usr/bin/systemctl --quiet is-enabled avahi-daemon.service ||
	! /usr/bin/systemctl --quiet is-active avahi-daemon.service; then
	/usr/bin/pkexec /usr/bin/systemctl enable --now avahi-daemon.service
fi
/usr/bin/git -c core.hooksPath=/dev/null clone --depth 1 -- \
	https://aur.archlinux.org/ndi-sdk.git "$bns_install_dir/source"

# Keep downloads and build output outside the application checkout.
# Override user makepkg destinations and authentication only for this process.
mkdir -p "$bns_install_dir/config/pacman"
cat >"$bns_install_dir/config/pacman/makepkg.conf" <<'CONFIG'
PACMAN_AUTH=(/usr/bin/pkexec)
PKGDEST="$PWD"
SRCDEST="$PWD"
SRCPKGDEST="$PWD"
LOGDEST="$PWD"
BUILDDIR="$PWD"
CONFIG
cd "$bns_install_dir/source"
unset PKGDEST SRCDEST SRCPKGDEST LOGDEST BUILDDIR MAKEPKG_CONF
XDG_CONFIG_HOME="$bns_install_dir/config" /usr/bin/makepkg \
	--config /etc/makepkg.conf --syncdeps --install --noconfirm --nocolor
