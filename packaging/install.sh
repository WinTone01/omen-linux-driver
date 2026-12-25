#!/usr/bin/env bash
# Installs the userspace side: omend, omenctl, the desktop app and their
# configuration. Run from the repository root.
#
# The kernel side is separate and deliberately so:
#   hp-wmi with the 8D24 entry -> ../kernel/hp-wmi-8d24/build-module.sh --install
#   omen-kbd-rgb (RGB keyboard) -> kernel/omen-kbd-rgb, see its PKGBUILD
#
# On Arch and CachyOS, prefer the PKGBUILD next to this script - it does the
# same thing but the package manager can then remove it again.

set -euo pipefail
cd "$(dirname "$0")/.."
HERE=$(pwd)

say() { printf '\n\033[1m== %s ==\033[0m\n' "$1"; }
die() { printf '\033[31mERROR:\033[0m %s\n' "$1" >&2; exit 1; }

[ "$(id -u)" = 0 ] || die "run with sudo"

# install.sh has built everything as the user by now, and says so. Building
# again here would be as root: sudo's PATH has no rustup, and a machine
# without a webview could not build the window it was told to leave out.
GUI=${OMEN_GUI:-1}
say "1. Building"
if [ "${OMEN_BUILT:-0}" = 1 ]; then
  echo "  already built"
else
  command -v cargo >/dev/null || die "cargo is missing. Install rust."
  if [ "$GUI" = 1 ]; then
    cargo build --release
  else
    cargo build --release --workspace --exclude omen-ui
  fi
fi

say "2. Binaries"
install -Dm755 target/release/omend   /usr/bin/omend
install -Dm755 target/release/omenctl /usr/bin/omenctl
echo "  omend, omenctl -> /usr/bin"
if [ "$GUI" = 1 ]; then
  install -Dm755 target/release/omen-ui /usr/bin/omen-ui
  echo "  omen-ui -> /usr/bin"
fi

say "3. Configuration"
# Never over an existing one: every curve, rule and profile saved from the
# window or omenctl lives in this file. (install -b was not enough - the second
# run overwrote the backup with the defaults too.)
if [ -e /etc/omen/omend.toml ]; then
  install -Dm644 packaging/omend.toml         /etc/omen/omend.toml.new
  echo "  /etc/omen/omend.toml kept; the shipped one is next to it as omend.toml.new"
else
  install -Dm644 packaging/omend.toml         /etc/omen/omend.toml
fi
install -Dm644 packaging/omend.service        /etc/systemd/system/omend.service
install -Dm644 packaging/omen-sysusers.conf   /usr/lib/sysusers.d/omen.conf
# omen-modules.conf used to load ec_sys at boot for the GPU temperature.
# omen-kbd-rgb publishes that as hwmon now, so nothing needs it; an old copy
# would keep loading a debug interface for no reason.
rm -f /usr/lib/modules-load.d/omen.conf
install -Dm644 packaging/omen-modprobe.conf   /usr/lib/modprobe.d/omen.conf
install -Dm644 packaging/99-omen-leds.rules   /etc/udev/rules.d/99-omen-leds.rules
install -Dm755 packaging/omen-sleep.sh        /usr/lib/systemd/system-sleep/omen
install -Dm644 packaging/omen-session.service  /usr/lib/systemd/user/omen-session.service
install -Dm644 packaging/mangohud-omen.conf    /usr/share/omen-control/mangohud-omen.conf
if [ "$GUI" = 1 ]; then
  install -Dm644 packaging/dev.wintone.omen-control.desktop \
    /usr/share/applications/dev.wintone.omen-control.desktop
fi
install -Dm644 ui/src-tauri/icons/icon.png    /usr/share/icons/hicolor/512x512/apps/omen-control.png
install -Dm644 ui/src-tauri/icons/128x128.png /usr/share/icons/hicolor/128x128/apps/omen-control.png
install -Dm644 ui/src-tauri/icons/32x32.png   /usr/share/icons/hicolor/32x32/apps/omen-control.png

say "4. Activating"
# The board this disk belongs to; on another computer omend stays skipped.
/usr/bin/omend --record-machine || \
  echo "  not recorded - omend falls back to checking for an OMEN or Victus"
systemd-sysusers
systemctl daemon-reload
udevadm control --reload
udevadm trigger -s leds
gtk-update-icon-cache -q /usr/share/icons/hicolor 2>/dev/null || true
systemctl enable omend
# restart, not start: an upgrade would otherwise leave the old binary running.
systemctl restart omend

say "5. One thing left for you"
TARGET_USER=${SUDO_USER:-}
cat <<TXT
  Join the 'omen' group so the UI can reach the daemon and the LEDs without
  sudo, then log out and back in - an open session keeps the group list it
  started with:

    sudo usermod -aG omen ${TARGET_USER:-\$USER}

  Then check everything with:

    omenctl status

  The 8D24 hp-wmi patch is not installed by this script. Without it there is
  no pwm1 and omend will not start:

    bash $HERE/kernel/hp-wmi-8d24/build-module.sh --install
TXT
