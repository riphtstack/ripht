#!/bin/sh
set -eu

fail() {
    printf 'Ripht: %s\n' "$*" >&2
    exit 1
}

tag='@RIPHT_RELEASE_TAG@'
case "$tag" in
    *[!A-Za-z0-9.-]*) fail "Use the installer attached to a Ripht release." ;;
    v[0-9]*) ;;
    *) fail "Use the installer attached to a Ripht release." ;;
esac

case "$(uname -s):$(uname -m)" in
    Darwin:arm64) platform=macos-arm64 ;;
    Darwin:x86_64) platform=macos-x86_64 ;;
    Linux:x86_64) platform=linux-glibc-x86_64 ;;
    Linux:aarch64) platform=linux-glibc-arm64 ;;
    *) fail "The Ripht installer supports macOS, and Linux with glibc, on arm64 and x86_64." ;;
esac
case "$platform" in
    linux-*)
        case "$(getconf GNU_LIBC_VERSION 2>/dev/null || true)" in
            glibc\ *) ;;
            *) fail "On Linux, Ripht requires glibc." ;;
        esac
        ;;
esac
command -v curl >/dev/null 2>&1 || fail "Install curl and run this installer again."

ripht_home=${RIPHT_HOME:-}
if [ -z "$ripht_home" ]; then
    [ -n "${HOME:-}" ] || fail "Set HOME or RIPHT_HOME before installing Ripht."
    ripht_home=$HOME/.ripht
fi
case "$ripht_home" in
    /*) ;;
    *) ripht_home="$(pwd -P)/$ripht_home" ;;
esac

base="https://github.com/riphtstack/ripht/releases/download/$tag"
scratch=$(mktemp -d "${TMPDIR:-/tmp}/ripht-install.XXXXXXXX") ||
    fail "Couldn't create a temporary directory."
trap 'rm -rf "$scratch"' 0
trap 'exit 1' HUP INT TERM

download() {
    curl -q --fail --silent --show-error --location \
        --proto '=https' --proto-redir '=https' \
        --connect-timeout 10 --max-time 600 --retry 2 \
        --output "$scratch/$1" "$base/$1"
}

download SHA256SUMS || fail "Couldn't download the checksums for $tag."
entry=$(awk -v prefix="ripht-${tag#v}-php8.5." -v suffix="-$platform.tar.gz" '
    index($2, prefix) == 1 && substr($2, length($2) - length(suffix) + 1) == suffix {
        patch = substr($2, length(prefix) + 1, length($2) - length(prefix) - length(suffix))
        if (patch ~ /^[0-9]+$/ && length($1) == 64 && $1 ~ /^[0-9a-fA-F]+$/) {
            found++
            entry = $2 " " tolower($1)
        }
    }
    END {
        if (found != 1) exit 1
        print entry
    }
' "$scratch/SHA256SUMS") || fail "Couldn't find one PHP 8.5 download for $platform in $tag."

archive=${entry%% *}
expected=${entry#* }
printf 'Downloading PHP 8.5 for %s…\n' "$platform" >&2
download "$archive" || fail "Couldn't download PHP 8.5 for $platform."
if command -v sha256sum >/dev/null 2>&1; then
    checksum=$(sha256sum < "$scratch/$archive") || fail "Couldn't read the PHP download."
elif command -v shasum >/dev/null 2>&1; then
    checksum=$(shasum -a 256 < "$scratch/$archive") || fail "Couldn't read the PHP download."
else
    fail "Install sha256sum or shasum to verify the PHP download."
fi
[ "${checksum%% *}" = "$expected" ] || fail "The PHP download failed its checksum check."

tar -xzf "$scratch/$archive" -C "$scratch" || fail "Couldn't unpack the PHP download."
release=$scratch/${archive%.tar.gz}
[ -x "$release/bin/ripht" ] || fail "The download is missing the Ripht executable."
printf 'Installing Ripht and PHP…\n' >&2
RIPHT_HOME=$ripht_home "$release/bin/ripht" setup --from "$release"

shell_quote() {
    printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"
}

printf '\nAdd Ripht to this shell:\n'
if [ -n "${RIPHT_HOME:-}" ]; then
    printf '  export RIPHT_HOME=%s\n' "$(shell_quote "$ripht_home")"
fi
printf "  export PATH=%s:\"\$PATH\"\n" "$(shell_quote "$ripht_home/bin")"
