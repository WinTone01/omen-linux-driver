# shellcheck shell=bash
#
# Shared by install.sh and the kernel build scripts: finding the package
# manager, installing what is missing instead of only naming it, and fetching
# one file from the kernel tree without falling over on a rate limit.
#
# Sourced, not run. Every function returns a status and prints nothing worse
# than a warning; what a failure means is the caller's to say.

# ── packages ─────────────────────────────────────────────────────────

deps_have() { command -v "$1" >/dev/null 2>&1; }

deps_pm() {
    deps_have pacman  && { printf 'pacman';  return; }
    deps_have apt-get && { printf 'apt';     return; }
    deps_have dnf     && { printf 'dnf';     return; }
    deps_have zypper  && { printf 'zypper';  return; }
    printf 'unknown'
}

deps_sudo() {
    if [ "$(id -u)" = 0 ]; then "$@"; else sudo "$@"; fi
}

# The package that holds the headers for the running kernel. On Arch and its
# children the kernel is not always 'linux' - CachyOS ships linux-cachyos,
# linux-cachyos-lts, ... - and the headers are that name plus -headers, so ask
# pacman who owns the running kernel image.
deps_headers_pkg() {
    local kver owner
    kver=$(uname -r)
    case $(deps_pm) in
        pacman)
            owner=$(pacman -Qqo "/usr/lib/modules/$kver/vmlinuz" 2>/dev/null) ||
                owner=linux
            printf '%s-headers' "$owner" ;;
        apt)    printf 'linux-headers-%s' "$kver" ;;
        dnf)    printf 'kernel-devel-%s' "$kver" ;;
        zypper) printf 'kernel-%s-devel' "${kver##*-}" ;;
        *)      return 1 ;;
    esac
}

# Was the running kernel built with clang? Out-of-tree modules have to be
# built with the same compiler, and CachyOS kernels are clang + LLD. The
# headers' .config answers it; before the headers are installed,
# /proc/config.gz does.
deps_kernel_is_clang() {
    local cfg
    cfg="/lib/modules/$(uname -r)/build/.config"
    if [ -r "$cfg" ]; then
        grep -q '^CONFIG_CC_IS_CLANG=y' "$cfg"
    elif [ -r /proc/config.gz ]; then
        zcat /proc/config.gz 2>/dev/null | grep -q '^CONFIG_CC_IS_CLANG=y'
    else
        return 1
    fi
}

# Logical name -> this distribution's package names, one per line.
deps_pkgs_for() {
    local pm=$1 what=$2
    case "$pm:$what" in
        pacman:toolchain) echo base-devel ;;
        apt:toolchain)    echo build-essential ;;
        dnf:toolchain|zypper:toolchain) printf '%s\n' make gcc ;;

        pacman:rust)      echo rust ;;
        apt:rust)         printf '%s\n' rustc cargo ;;
        dnf:rust|zypper:rust) printf '%s\n' rust cargo ;;

        pacman:pkg-config) echo pkgconf ;;
        apt:pkg-config|zypper:pkg-config) echo pkg-config ;;
        dnf:pkg-config)   echo pkgconf-pkg-config ;;

        *:clang)          printf '%s\n' clang lld llvm ;;

        pacman:webkit)    echo webkit2gtk-4.1 ;;
        apt:webkit)       printf '%s\n' libwebkit2gtk-4.1-dev libgtk-3-dev libsoup-3.0-dev libssl-dev ;;
        dnf:webkit|zypper:webkit) printf '%s\n' 'pkgconfig(webkit2gtk-4.1)' 'pkgconfig(gtk+-3.0)' 'pkgconfig(openssl)' ;;

        *:headers)        deps_headers_pkg ;;
        *:*)              echo "$what" ;;   # dkms, curl, zstd, ...
    esac
}

# deps_install LOGICAL...  - install every package the logical names map to,
# in one transaction, without asking. The sudo prompt is the consent.
deps_install() {
    local pm pkgs=() what p
    pm=$(deps_pm)
    [ "$pm" = unknown ] && return 1
    for what in "$@"; do
        while IFS= read -r p; do
            [ -n "$p" ] && pkgs+=("$p")
        done < <(deps_pkgs_for "$pm" "$what")
    done
    [ ${#pkgs[@]} -gt 0 ] || return 0

    printf '    installing: %s\n' "${pkgs[*]}"
    case $pm in
        pacman) deps_sudo pacman -S --needed --noconfirm "${pkgs[@]}" ;;
        apt)    deps_sudo apt-get update -qq &&
                deps_sudo env DEBIAN_FRONTEND=noninteractive \
                    apt-get install -y "${pkgs[@]}" ;;
        dnf)    deps_sudo dnf install -y "${pkgs[@]}" ;;
        zypper) deps_sudo zypper --non-interactive install "${pkgs[@]}" ;;
    esac
}

# ── downloads ────────────────────────────────────────────────────────

# deps_kernel_tag KVER - the upstream tag a kernel release was built from.
#
#   7.3.9-1-cachyos -> v7.3.9 ; 7.4.0-arch1-1 -> v7.4 ; 7.5.0-rc2-1 -> v7.5-rc2
deps_kernel_tag() {
    local re='^([0-9]+\.[0-9]+)(\.([0-9]+))?(-(rc[0-9]+))?'
    [[ $1 =~ $re ]] || return 1
    if [ -n "${BASH_REMATCH[5]}" ]; then
        printf 'v%s-%s' "${BASH_REMATCH[1]}" "${BASH_REMATCH[5]}"
    elif [ "${BASH_REMATCH[3]:-0}" != 0 ]; then
        printf 'v%s.%s' "${BASH_REMATCH[1]}" "${BASH_REMATCH[3]}"
    else
        printf 'v%s' "${BASH_REMATCH[1]}"
    fi
}

# deps_fetch_kernel_file REF PATH OUT
#
# One file from the kernel tree at a tag or branch: the stable tree for a
# stable tag (v7.3.9), which Linus' does not have, and Linus' for the rest. raw.githubusercontent.com
# rate-limits unauthenticated clients (HTTP 429, seen on install 2026-11-08),
# so it is tried after git.kernel.org rather than alone, each with retries,
# and the result has to look like C before it replaces OUT - an error page
# saved as hp-wmi.c fails much later and much less clearly.
deps_fetch_kernel_file() {
    local ref=$1 path=$2 out=$3 tmp url
    local korg=torvalds github=torvalds
    if [[ $ref =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
        korg=stable github=gregkh
    fi
    local urls=(
        "https://git.kernel.org/pub/scm/linux/kernel/git/$korg/linux.git/plain/$path?h=$ref"
        "https://raw.githubusercontent.com/$github/linux/$ref/$path"
        "https://github.com/$github/linux/raw/$ref/$path"
    )
    deps_have curl || deps_install curl >/dev/null || return 1
    tmp=$(mktemp "${out}.XXXXXX") || return 1
    # The retries are this loop's rather than curl's: curl -s retries in
    # silence, and twenty quiet seconds after "Connection reset" look like a
    # hang - which is what got the first attempt interrupted with ^C.
    local try err
    for url in "${urls[@]}"; do
        printf '  %s\n' "$url"
        for try in 1 2 3; do
            if err=$(curl -fsS --connect-timeout 15 --max-time 90 \
                         -o "$tmp" "$url" 2>&1) &&
               grep -q 'SPDX-License-Identifier' "$tmp" &&
               grep -q '#include' "$tmp"; then
                mv -f "$tmp" "$out"
                return 0
            fi
            printf '    attempt %d/3 failed: %s\n' "$try" \
                "${err:-the download was not a source file}"
            # Not there is an answer, not a hiccup: asking again is no use.
            [[ $err == *"error: 404"* ]] && break
            [ "$try" -lt 3 ] && { printf '    retrying in 5 s\n'; sleep 5; }
        done
        printf '    trying the next mirror\n'
    done
    rm -f "$tmp"
    return 1
}
