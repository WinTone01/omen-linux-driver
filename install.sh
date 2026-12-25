#!/usr/bin/env bash
#
# OMEN Control installer.
#
#   ./install.sh              install everything
#   ./install.sh --uninstall  take it all back out
#   ./install.sh --check      look at the machine and stop
#
# The three pieces are installed in the order they depend on each other: the
# hp-wmi board entry, which is what makes fan control exist at all; the module
# that owns the keyboard and the graphics mux; and the userspace on top.
#
# Nothing here writes to the EC, and nothing is installed before the machine
# has been identified - see check_hardware.

set -uo pipefail

# Assigned first, made readonly second: in one statement the exit status
# would be readonly's, not the subshell's, so a failure to find our own
# directory would pass silently.
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
readonly REPO
readonly VERSION="0.1.0"

# ── output ───────────────────────────────────────────────────────────
#
# Colour only when someone is watching. A log file or a pipe gets the same
# text without the escape codes.

if [[ -t 1 ]]; then
    readonly C_RED=$'\e[31m'   C_GREEN=$'\e[32m'  C_AMBER=$'\e[33m'
    readonly C_BLUE=$'\e[34m'  C_DIM=$'\e[2m'     C_BOLD=$'\e[1m'
    readonly C_OFF=$'\e[0m'
else
    readonly C_RED='' C_GREEN='' C_AMBER='' C_BLUE='' C_DIM='' C_BOLD='' C_OFF=''
fi

step_n=0
step()  { step_n=$((step_n + 1)); printf '\n%s[%d/%d]%s %s%s%s\n' \
              "$C_BLUE" "$step_n" "$STEPS" "$C_OFF" "$C_BOLD" "$1" "$C_OFF"; }
ok()    { printf '  %s✓%s %s\n' "$C_GREEN" "$C_OFF" "$1"; }
warn()  { printf '  %s!%s %s\n' "$C_AMBER" "$C_OFF" "$1"; }
fail()  { printf '  %s✗%s %s\n' "$C_RED" "$C_OFF" "$1"; }
info()  { printf '    %s%s%s\n' "$C_DIM" "$1" "$C_OFF"; }
die()   { fail "$1"; [[ $# -gt 1 ]] && info "$2"; exit 1; }

banner() {
    printf '%s\n' "$C_RED"
    cat <<'ART'
   ___  __  __ ___ _  _    ___         _           _
  / _ \|  \/  | __| \| |  / __|___ _ _| |_ _ _ ___| |
 | (_) | |\/| | _|| .` | | (__/ _ \ ' \  _| '_/ _ \ |
  \___/|_|  |_|___|_|\_|  \___\___/_||_\__|_| \___/_|
ART
    printf '%s' "$C_OFF"
    printf '  %sfans · thermals · RGB · graphics mux — v%s%s\n' "$C_DIM" "$VERSION" "$C_OFF"
}

confirm() {
    [[ ${ASSUME_YES:-0} == 1 ]] && return 0
    local answer
    printf '\n  %s%s%s [y/N] ' "$C_BOLD" "$1" "$C_OFF"
    read -r answer </dev/tty || return 1
    [[ $answer == [yY]* ]]
}

# ── the machine ──────────────────────────────────────────────────────

dmi() { cat "/sys/class/dmi/id/$1" 2>/dev/null || printf 'unknown'; }

# Is this an OMEN or a Victus?
#
# Checked because the EC register map and the WMI command values in this
# project were read out of ONE board's firmware. On an HP gaming laptop the
# protocol is shared and the worst case is a missing feature; on something
# else entirely a fan command could land somewhere that matters. The board is
# reported either way, since that is the first thing anyone will be asked for.
check_hardware() {
    local vendor product board family
    vendor=$(dmi sys_vendor)
    product=$(dmi product_name)
    board=$(dmi board_name)
    family=$(dmi product_family)

    info "vendor   $vendor"
    info "model    $product"
    info "board    $board"

    if [[ $board == 8D24 ]]; then
        ok "OMEN 16-ap0xxx (8D24) — the board this was built and verified on"
        return 0
    fi

    local hp=0 gaming=0
    [[ $vendor =~ ^(HP|Hewlett-Packard)$ ]] && hp=1
    [[ "$product $family" =~ (OMEN|Omen|VICTUS|Victus) ]] && gaming=1

    if (( hp && gaming )); then
        warn "an HP gaming laptop, but not the board this was verified on"
        info "The fan and lighting protocol is shared across OMEN and Victus"
        info "models, so this usually works - but nothing here was measured on"
        info "$board. Watch the first fan change, and read 'omenctl doctor'."
        confirm "Install anyway?" || exit 1
        return 0
    fi

    fail "this does not look like an HP OMEN or Victus"
    info "vendor=$vendor product=$product board=$board"
    info ""
    info "The EC registers and WMI commands here were read out of one HP"
    info "gaming laptop's firmware. On other hardware the same command"
    info "numbers mean different things, and a wrong fan write is not"
    info "something a diagnostic can undo."
    if [[ ${FORCE:-0} == 1 ]]; then
        warn "--force given; continuing against advice"
        return 0
    fi
    info ""
    info "If you are certain, run: ./install.sh --force"
    exit 1
}

# ── dependencies ─────────────────────────────────────────────────────

# shellcheck source=lib/deps.sh
. "$REPO/lib/deps.sh"

have() { deps_have "$1"; }
pkg_manager() { deps_pm; }

# Kernel headers for the running kernel, whatever they are called here.
has_headers() {
    [[ -d "/lib/modules/$(uname -r)/build" ]]
}

# Finds what is missing and installs it with the distribution's package
# manager, rather than printing the command and stopping. Only what cannot be
# installed that way - an unknown package manager, a refused sudo - stops the
# install.
find_missing() {
    missing=()
    # rustup puts a cargo shim on PATH even with no toolchain installed, so
    # finding cargo is not enough; it has to run. With rustup there, the fix
    # is a toolchain, not a package that would conflict with rustup.
    if ! have cargo; then
        missing+=(rust)
    elif ! cargo --version >/dev/null 2>&1 && ! have rustup; then
        missing+=(rust)
    fi
    have dkms       || missing+=(dkms)
    have make       || missing+=(toolchain)
    have curl       || missing+=(curl)
    have pkg-config || missing+=(pkg-config)
    has_headers     || missing+=(headers)
    if deps_kernel_is_clang; then
        { have clang && have ld.lld; } || missing+=(clang)
    fi
}

check_deps() {
    local pm missing=()
    pm=$(pkg_manager)
    info "distribution uses $pm"

    if have cargo && ! cargo --version >/dev/null 2>&1 && have rustup; then
        info "rustup has no default toolchain; installing stable"
        rustup default stable >/dev/null 2>&1 ||
            die "rustup could not install a stable toolchain" "run: rustup default stable"
    fi

    find_missing
    if (( ${#missing[@]} )); then
        warn "missing: ${missing[*]} - installing"
        (( CHECK_ONLY )) && { info "--check given; nothing installed"; exit 1; }
        [[ $pm == unknown ]] &&
            die "no known package manager here to install them with" \
                "install ${missing[*]} yourself, then run this again"
        deps_install "${missing[@]}" ||
            die "installing ${missing[*]} failed" "see the package manager's output above"
        hash -r
        find_missing
        if (( ${#missing[@]} )); then
            die "still missing after installing: ${missing[*]}" \
                "if it is the kernel headers: the kernel was probably updated - reboot and run this again"
        fi
    fi

    # The window needs a webview. The daemon and the CLI do not, so a webview
    # that cannot be installed narrows the install rather than stopping it.
    if (( BUILD_GUI )) && ! pkg-config --exists webkit2gtk-4.1 2>/dev/null; then
        if (( CHECK_ONLY )); then
            warn "webkit2gtk-4.1 not found - it would be installed for the window"
        else
            info "webkit2gtk-4.1 not found - installing it for the window"
            if ! deps_install webkit || ! pkg-config --exists webkit2gtk-4.1 2>/dev/null; then
                warn "webkit2gtk-4.1 could not be installed - the window will not build"
                info "The daemon and omenctl do not need it; installing without the GUI."
                BUILD_GUI=0
            fi
        fi
    fi
    ok "everything needed to build is here"
}

# ── the pieces ───────────────────────────────────────────────────────

# Does this machine already have fan control?
#
# The question that decides whether there is anything to patch at all. hp-wmi
# exposes pwm1 only for boards it has a DMI entry for; if one is already
# there, the stock in-tree driver is doing the job and an out-of-tree copy of
# it would be maintenance for nothing.
have_pwm1() {
    local hwmon name
    for hwmon in /sys/class/hwmon/hwmon*; do
        [ -r "$hwmon/name" ] || continue
        name=$(cat "$hwmon/name" 2>/dev/null)
        case $name in
            hp|hp_wmi) [ -e "$hwmon/pwm1" ] && return 0 ;;
        esac
    done
    return 1
}

# Where the loaded hp_wmi came from: DKMS puts its modules under /updates,
# ahead of the in-tree one. Worth telling apart, because "you already have
# fan control" and "the stock kernel gives you fan control" are different
# statements and only one of them is true here.
hp_wmi_is_ours() {
    modinfo -n hp_wmi 2>/dev/null | grep -q '/updates/'
}

# Whether the loaded hp_wmi has the current 8D24 changes (fix-auto.sh), which
# only matter on 8D24: without them "automatic" stops the fans for two
# minutes, a pwm of 0 cannot stop them, and a power change in performance
# writes a 0 W PL1. Revision 2 does all of that, 3 also takes Fn+P to
# Unleashed; a build with only firmware_auto is revision 1.
OMEN_FIXES=3
hp_wmi_needs_auto_fix() {
    [ "$(cat /sys/class/dmi/id/board_name 2>/dev/null)" = 8D24 ] || return 1
    local rev
    rev=$(cat /sys/module/hp_wmi/parameters/omen_fixes 2>/dev/null || echo 0)
    [ "$rev" -lt "$OMEN_FIXES" ]
}

install_hp_wmi() {
    if have_pwm1 && hp_wmi_needs_auto_fix; then
        info "the loaded hp-wmi lacks the current 8D24 changes; rebuilding it"
        local rc=0
        bash "$REPO/kernel/hp-wmi-8d24/build-module.sh" --install --board auto || rc=$?
        case $rc in
            0) ok "hp-wmi rebuilt; it takes effect after: sudo modprobe -r hp_wmi && sudo modprobe hp_wmi" ;;
            *) warn "could not rebuild hp-wmi with the 8D24 changes; fan control still works" ;;
        esac
        return 0
    fi

    if have_pwm1; then
        if hp_wmi_is_ours; then
            ok "fan control is already there, from the module this project installed"
            info "rebuild it only when the kernel changes: kernel/hp-wmi-8d24/build-module.sh --install"
        else
            ok "the kernel's own hp-wmi already drives this board's fans"
            info "nothing to patch; pwm1 is already there"
        fi
        return 0
    fi

    if dkms status 2>/dev/null | grep -q '^hp-wmi-8d24'; then
        ok "already installed via DKMS"
        return 0
    fi

    info "fetching the upstream hp-wmi source and adding this board's entry"

    # 3 means the entry was already in the source: the board is supported
    # upstream and this kernel simply predates it, or the module is not
    # loaded. Neither is a failure, and neither is worth a DKMS package.
    local rc=0
    bash "$REPO/kernel/hp-wmi-8d24/build-module.sh" --install --board auto || rc=$?
    case $rc in
        0) ok "hp-wmi patched for this board and installed" ;;
        3) warn "this board is already in the kernel source; nothing was patched"
           info "if the fans are still not controllable: sudo modprobe hp_wmi" ;;
        *) die "could not build the patched hp-wmi" \
               "Run kernel/hp-wmi-8d24/build-module.sh on its own to see why." ;;
    esac
}

install_module() {
    if have makepkg && [[ $(pkg_manager) == pacman ]]; then
        if ( cd "$REPO/kernel/omen-kbd-rgb" && makepkg -sfi --noconfirm ); then
            ok "omen-kbd-rgb installed (DKMS)"
        else
            die "the RGB module package failed to build"
        fi
    else
        if ( cd "$REPO/kernel/omen-kbd-rgb" && sudo make dkms-install ); then
            ok "omen-kbd-rgb installed (DKMS)"
        else
            die "the RGB module failed to build"
        fi
    fi

    # modules-load.d loads it from the next boot on; until then the keyboard,
    # the mux and Unleashed would be missing and omenctl doctor would say
    # "not loaded" right after an install that reported success. A module
    # that is already loaded is left alone: reloading it would blank the
    # keyboard, and the new build is picked up at the next boot.
    if [[ -d /sys/module/omen_kbd_rgb ]]; then
        info "omen-kbd-rgb is already loaded; the new build takes over at the next boot"
    elif sudo modprobe omen-kbd-rgb 2>/dev/null; then
        ok "omen-kbd-rgb loaded"
    else
        warn "omen-kbd-rgb could not be loaded now; it loads at the next boot"
        info "sudo modprobe omen-kbd-rgb    # and: sudo dmesg | grep omen"
    fi
}

install_userspace() {
    if have makepkg && [[ $(pkg_manager) == pacman ]]; then
        if ( cd "$REPO/packaging" && makepkg -sfi --noconfirm ); then
            ok "omen-control installed"
        else
            die "the omen-control package failed to build"
        fi
    else
        info "building (this takes a few minutes the first time)"
        local args=(--release)
        (( BUILD_GUI )) || args+=(--workspace --exclude omen-ui)
        # From / so that a .cargo/config.toml above the checkout (another
        # project's [patch], say) is not read - see packaging/PKGBUILD.
        ( cd / && cargo build "${args[@]}" --manifest-path "$REPO/Cargo.toml" ) ||
            die "the build failed"
        if ( cd "$REPO" && sudo env OMEN_BUILT=1 OMEN_GUI="$BUILD_GUI" bash packaging/install.sh ); then
            ok "installed"
        else
            die "installing the files failed"
        fi
    fi
}

enable_service() {
    # The board this disk was installed on. A disk that later boots on
    # another computer leaves omend and omen-session skipped there - see
    # omen-core's machine.rs. --force is passed on only when this installer
    # was itself forced onto a machine that is not an OMEN or Victus.
    local record=(/usr/bin/omend --record-machine)
    (( FORCE )) && record+=(--force)
    if sudo "${record[@]}" >/dev/null; then
        ok "this machine is recorded: $(dmi sys_vendor) $(dmi board_name)"
    else
        warn "could not record this machine - omend falls back to checking for an OMEN or Victus"
    fi

    sudo systemctl daemon-reload
    sudo systemd-sysusers >/dev/null 2>&1 || true
    sudo udevadm control --reload >/dev/null 2>&1 || true

    if sudo systemctl enable --now omend >/dev/null 2>&1; then
        ok "omend is running and enabled at boot"
    else
        warn "omend did not start"
        info "systemctl status omend    # and: journalctl -u omend -b"
    fi

    # The refresh rate the power and application rules ask for belongs to the
    # compositor, so it is applied from inside the session. Without this the
    # rules' Hz silently did nothing.
    if systemctl --user daemon-reload >/dev/null 2>&1 &&
       systemctl --user enable --now omen-session >/dev/null 2>&1; then
        ok "omen-session is running in your session (refresh rate rules)"
    else
        warn "omen-session could not be enabled - refresh rate rules will not apply"
        info "systemctl --user enable --now omen-session"
    fi

    if id -nG "$USER" | tr ' ' '\n' | grep -qx omen; then
        ok "you are in the 'omen' group"
    else
        sudo usermod -aG omen "$USER" && \
            warn "added you to the 'omen' group - log out and back in for it to apply"
    fi
}

# Drops every registered version of a DKMS module. 'dkms remove' wants the
# version named, so they are read from its own list first; the separator after
# the name is a slash or a comma, depending on the dkms.
remove_dkms() {
    local version
    while read -r version; do
        sudo dkms remove -m "$1" -v "$version" --all >/dev/null 2>&1 || true
        sudo rm -rf "/usr/src/$1-$version"
    done < <(dkms status -m "$1" 2>/dev/null | sed -n "s|^$1[/,] *\\([^,: ]*\\).*|\\1|p" | sort -u)
}

uninstall() {
    STEPS=3
    banner
    step "Stopping the service"
    if sudo systemctl disable --now omend >/dev/null 2>&1; then
        ok "omend stopped"
    else
        info "was not running"
    fi
    systemctl --user disable --now omen-session >/dev/null 2>&1 || true

    step "Removing packages"
    if have pacman; then
        # One at a time: pacman removes nothing at all when one of the names
        # is not installed. Without -n, which would delete the configuration.
        local pkg
        for pkg in omen-control omen-kbd-rgb-dkms; do
            pacman -Qq "$pkg" >/dev/null 2>&1 || continue
            if sudo pacman -Rs --noconfirm "$pkg"; then
                ok "$pkg removed"
            else
                warn "$pkg could not be removed"
            fi
        done
    else
        sudo rm -f /usr/bin/{omend,omenctl,omen-ui} \
                   /etc/systemd/system/omend.service \
                   /usr/lib/systemd/system/omend.service \
                   /usr/lib/sysusers.d/omen.conf \
                   /usr/lib/modprobe.d/omen.conf \
                   /usr/lib/modules-load.d/omen-kbd-rgb.conf \
                   /etc/udev/rules.d/99-omen-leds.rules \
                   /usr/share/icons/hicolor/{512x512,128x128,32x32}/apps/omen-control.png \
                   /usr/lib/systemd/system-sleep/omen \
                   /usr/lib/systemd/user/omen-session.service \
                   /usr/share/omen-control/mangohud-omen.conf \
                   /usr/share/applications/dev.wintone.omen-control.desktop
        ok "files removed"
    fi
    remove_dkms omen-kbd-rgb
    remove_dkms hp-wmi-8d24
    sudo systemctl daemon-reload

    step "What is left"
    info "/etc/omen and the 'omen' group are kept on purpose. pacman renames an"
    info "edited configuration to omend.toml.pacsave."
    info "Remove them by hand if you are done: sudo rm -rf /etc/omen"
    printf '\n'
    exit 0
}

# ── main ─────────────────────────────────────────────────────────────

BUILD_GUI=1
ASSUME_YES=0
FORCE=0
CHECK_ONLY=0

while [[ $# -gt 0 ]]; do
    case $1 in
        --uninstall)  UNINSTALL=1 ;;
        --check)      CHECK_ONLY=1 ;;
        --force)      FORCE=1 ;;
        --yes|-y)     ASSUME_YES=1 ;;
        --no-gui)     BUILD_GUI=0 ;;
        -h|--help)
            sed -n '2,12p' "${BASH_SOURCE[0]}" | sed 's/^# \?//'
            exit 0 ;;
        *) die "unknown option: $1" "See ./install.sh --help" ;;
    esac
    shift
done

[[ ${UNINSTALL:-0} == 1 ]] && uninstall

if (( CHECK_ONLY )); then
    STEPS=2
    banner
    step "This machine"
    check_hardware
    step "Build dependencies"
    check_deps
    printf '\n  %sNothing was installed. Run ./install.sh to go ahead.%s\n\n' "$C_DIM" "$C_OFF"
    exit 0
fi

STEPS=6
banner

step "This machine"
check_hardware

step "Build dependencies"
check_deps

step "Fan control — the hp-wmi board entry"
install_hp_wmi

step "Keyboard and graphics mux — omen-kbd-rgb"
install_module

step "The daemon, the CLI$( ((BUILD_GUI)) && printf ' and the window')"
install_userspace

step "Service and permissions"
enable_service

printf '\n%s  Done.%s\n\n' "$C_GREEN$C_BOLD" "$C_OFF"
printf '  %somenctl status%s     what the machine is doing now\n' "$C_BOLD" "$C_OFF"
printf '  %somenctl doctor%s     check the whole installation\n' "$C_BOLD" "$C_OFF"
printf '  %somenctl caps%s       what this machine can be asked to do\n' "$C_BOLD" "$C_OFF"
(( BUILD_GUI )) && printf '  %somen-ui%s            the window\n' "$C_BOLD" "$C_OFF"
printf '\n  %sThe RGB module and hp-wmi keep the build that is loaded until you\n' "$C_DIM"
printf '  reboot or reload them; omenctl version says when that matters.%s\n\n' "$C_OFF"
