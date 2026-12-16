#!/bin/sh
# priel installer (Linux and macOS).
#
# Quick install / update:
#   curl -fsSL https://raw.githubusercontent.com/codifryed/priel/main/install.sh | sh
#
# Downloads the latest release binary and installs it under ~/.local, so no root
# is needed. Where there is no binary for the platform - an Intel Mac, an
# architecture priel does not publish, or before the first release is cut - it
# builds from source instead, which needs Rust and the mpv client library. Re-run it any time to update; `priel --update`
# runs exactly this.
#
# Environment overrides:
#   PRIEL_PREFIX       install prefix (default: $HOME/.local). System-wide:
#                      run as root with PRIEL_PREFIX=/usr/local.
#   PRIEL_FROM_SOURCE  set to 1 to build from source even where a binary exists.
#   PRIEL_REF          git branch or tag to build from source (default: main).
#
# Unofficial software; not affiliated with TIDAL/Aspiro. Reading the script
# before piping it to a shell is always fair - it is short on purpose.

set -eu

REPO='https://github.com/codifryed/priel'
API='https://api.github.com/repos/codifryed/priel'
NAME='priel'
REF="${PRIEL_REF:-main}"
PREFIX="${PRIEL_PREFIX:-$HOME/.local}"

say()  { printf '%s\n' "$*"; }
warn() { printf '%s\n' "$*" >&2; }
die()  { printf 'error: %s\n' "$*" >&2; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }

# The release assets are named for the OS with these words.
case "$(uname -s)" in
    Linux) os=linux ;;
    Darwin) os=macos ;;
    *) die "priel runs on Linux and macOS (this is $(uname -s))." ;;
esac
have curl || die 'this installer needs curl.'

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT INT TERM

# ---- libmpv, the one library priel needs at runtime ----

# Where the macOS release binary looks for libmpv: Homebrew's opt path, which
# stays put across mpv upgrades. The release job fails if the binary it built
# names any other, so this cannot drift from what was shipped.
MPV_DYLIB='/opt/homebrew/opt/mpv/lib/libmpv.2.dylib'

# Is libmpv where a prebuilt binary will look? 0 yes, 1 no, 2 cannot tell. Only
# "no" stops an install: a check that cannot run must not block one that works.
libmpv_status() {
    if [ "$os" = macos ]; then
        [ -e "$MPV_DYLIB" ] && return 0
        return 1
    fi
    # Debian and Ubuntu keep ldconfig in /sbin, off an ordinary user's PATH.
    for ldconfig in ldconfig /sbin/ldconfig /usr/sbin/ldconfig; do
        if have "$ldconfig"; then
            "$ldconfig" -p 2>/dev/null | grep -q 'libmpv\.so\.2' && return 0
            return 1
        fi
    done
    return 2
}

# The command that puts libmpv where priel will find it.
libmpv_help() {
    if [ "$os" = macos ]; then
        warn '    brew install mpv'
    else
        warn '    Debian/Ubuntu  sudo apt install libmpv2'
        warn '    Fedora         sudo dnf install mpv-libs'
        warn '    Arch           sudo pacman -S mpv'
        warn '    openSUSE       sudo zypper install libmpv2'
    fi
}

# A yes/no question, asked on the terminal: stdin is this script when it is
# piped from curl. No terminal is a "no", so nothing is installed unasked.
ask() {
    ( : </dev/tty ) 2>/dev/null || return 1
    printf '%s [Y/n] ' "$1" >/dev/tty
    read -r reply </dev/tty || return 1
    case "$reply" in
        '' | y | Y | yes | Yes) return 0 ;;
        *) return 1 ;;
    esac
}

# On macOS, offer to `brew install` the formulae given. Returns non-zero when it
# did not install them: no Homebrew, no terminal to ask on, or the answer was no.
offer_brew() {
    [ "$os" = macos ] || return 1
    if ! have brew; then
        warn "Homebrew is not installed; it is how priel gets $* on macOS."
        warn '  https://brew.sh'
        return 1
    fi
    ask "priel needs $* from Homebrew. Run 'brew install $*' now?" || return 1
    brew install "$@" </dev/tty
}

# Stop before downloading anything if priel could not start once installed.
need_libmpv() {
    status=0
    libmpv_status || status=$?
    [ "$status" -eq 1 ] || return 0
    warn 'priel needs the mpv client library (libmpv), which is not installed.'
    if offer_brew mpv && libmpv_status; then
        return 0
    fi
    warn 'Install it with:'
    libmpv_help
    die 'install libmpv, then run this again.'
}

# ---- the two ways in ----

# Download the release binary for this platform and unpack it into PREFIX.
#
# The release tarball is a prefix tree - bin/, share/man, share/…/completions -
# so installing is unpacking it and copying that tree into PREFIX, which is what
# `make install` and a distro package do too. Returns non-zero (rather than
# exiting) on anything it cannot do, so the caller can fall back to source.
install_prebuilt() {
    # Map what the kernel reports to the architecture string the release assets
    # are named with. Only what priel publishes a binary for: x86_64 and aarch64
    # on Linux, Apple silicon on macOS, which reports itself as `arm64`. Anything
    # else returns non-zero so the caller falls back to a source build.
    case "$os/$(uname -m)" in
        linux/x86_64) arch=x86_64 ;;
        linux/aarch64 | linux/arm64 | macos/arm64) arch=aarch64 ;;
        *) warn "no release binary for $(uname -m) $os."; return 1 ;;
    esac
    have tar || { warn 'no tar; cannot unpack a release.'; return 1; }

    # The newest release's tag, from the one field of the public API. The pattern
    # tolerates whitespace after the colon because GitHub pretty-prints its JSON
    # ("tag_name": "v1.2.3"), unlike the compact body the previous forge returned.
    tag="$(curl -fsSL "$API/releases/latest" 2>/dev/null \
        | grep -o '"tag_name"[[:space:]]*:[[:space:]]*"[^"]*"' | head -1 \
        | sed 's/.*"\([^"]*\)"$/\1/')"
    [ -n "${tag:-}" ] || { warn 'no release published yet.'; return 1; }

    # Before the download, not after: a binary that cannot start is no install.
    need_libmpv

    asset="${NAME}-${tag}-${arch}-${os}.tar.gz"
    url="$REPO/releases/download/${tag}/${asset}"
    say "Downloading priel ${tag}…"
    curl -fsSL "$url" -o "$tmp/$asset" 2>/dev/null \
        || { warn "could not download $asset."; return 1; }

    # Verify the checksum when the release carries one; a mismatch is fatal, but
    # an absent sum only skips the check rather than blocking the install. macOS
    # has `shasum` where Linux has `sha256sum`; both read the same file.
    if have sha256sum; then sum='sha256sum'
    elif have shasum; then sum='shasum -a 256'
    else sum=''
    fi
    if [ -n "$sum" ] && curl -fsSL "${url}.sha256" -o "$tmp/$asset.sha256" 2>/dev/null; then
        # $sum is deliberately unquoted: `shasum -a 256` is a command and its flags.
        # shellcheck disable=SC2086
        ( cd "$tmp" && $sum -c "$asset.sha256" >/dev/null 2>&1 ) \
            || die "the download did not match its checksum; not installing it."
    fi

    tar -xzf "$tmp/$asset" -C "$tmp" || { warn 'the release would not unpack.'; return 1; }
    tree="$tmp/${NAME}-${tag}-${arch}-${os}"
    [ -x "$tree/bin/$NAME" ] || { warn 'the release did not contain a binary.'; return 1; }

    # Copy the prefix tree into PREFIX. `cp -a` under bin/ and share/ lands each
    # file exactly where make install would put it.
    mkdir -p "$PREFIX"
    cp -a "$tree/." "$PREFIX/" || { warn "could not write to $PREFIX."; return 1; }

    return 0
}

# Clone and `make install`, the from-source path. Exits (does not return) on a
# missing prerequisite, because this is the last resort - there is nowhere left
# to fall back to.
install_from_source() {
    missing=''
    have git       || missing="$missing git"
    have cargo     || missing="$missing cargo(Rust)"
    have make      || missing="$missing make"
    have cc || have gcc || have clang || missing="$missing cc"
    # On macOS the two Homebrew can supply are offered first, and the check below
    # then sees whether they arrived.
    if [ "$os" = macos ]; then
        formulae=''
        have pkg-config || formulae="$formulae pkgconf"
        if ! have pkg-config || ! pkg-config --exists mpv 2>/dev/null; then
            formulae="$formulae mpv"
        fi
        # shellcheck disable=SC2086
        [ -z "$formulae" ] || offer_brew $formulae || true
    fi
    have pkg-config || missing="$missing pkg-config"
    if have pkg-config && ! pkg-config --exists mpv 2>/dev/null; then
        missing="$missing libmpv-dev"
    fi
    if [ -n "$missing" ]; then
        warn "building from source needs these first:$missing"
        warn ''
        warn '  Rust (cargo):  https://rustup.rs'
        warn '  build tools:   a C compiler, make, git and pkg-config'
        warn '  the mpv client library development package:'
        warn '    Debian/Ubuntu   sudo apt install libmpv-dev'
        warn '    Fedora          sudo dnf install mpv-devel'
        warn '    Arch            sudo pacman -S mpv'
        warn '    openSUSE        sudo zypper install mpv-devel'
        warn '    macOS           brew install mpv pkgconf   (and xcode-select --install)'
        die  'install what is listed above, then run this again.'
    fi

    say "Fetching priel ($REF)…"
    git clone --depth 1 --branch "$REF" "$REPO" "$tmp/src" >/dev/null 2>&1 \
        || die "could not clone $REPO at ref '$REF'."
    # Output left on screen: a fat-LTO release takes a few minutes, and a silent
    # pipe reads as a hang.
    say 'Building priel (a few minutes; optimised release)…'
    make -C "$tmp/src" install PREFIX="$PREFIX" || die 'the build failed.'
}

# ---- do it ----

if [ "${PRIEL_FROM_SOURCE:-0}" = 1 ] || ! install_prebuilt; then
    [ "${PRIEL_FROM_SOURCE:-0}" = 1 ] || say 'Falling back to a source build.'
    install_from_source
fi

bin="$PREFIX/bin/$NAME"
[ -x "$bin" ] || die "install finished but $bin is not there."

# Starting it is the one check that cannot be fooled: the loader refuses a
# binary whose libmpv is missing, and says which file it looked for.
if ! version="$("$bin" --version 2>&1)"; then
    warn "$version"
    warn ''
    case "$version" in
        *libmpv*)
            warn "priel is installed at $bin but cannot find libmpv. Install it with:"
            libmpv_help
            die 'install libmpv; priel will then start, with no need to reinstall.'
            ;;
        *) die "priel is installed at $bin but would not start." ;;
    esac
fi

say ''
say "Installed: $bin"
say "$version"

# PATH check, the way herdr's installer does it: install where you like, but say
# so if what was just installed will not be found.
case ":${PATH}:" in
    *":$PREFIX/bin:"*) ;;
    *)
        say ''
        say "$PREFIX/bin is not on your PATH. Add this to your shell config:"
        say "    export PATH=\"$PREFIX/bin:\$PATH\""
        ;;
esac

say ''
say "Run it:     $NAME"
say 'Update:     priel --update, or re-run this installer.'
say "Uninstall:  git clone $REPO && make -C $NAME uninstall PREFIX=\"$PREFIX\""
