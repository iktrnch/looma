#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
source ./install.sh

reject() {
    local output
    if output=$("$@" 2>&1); then exit 1; fi
    [[ $output == *"Use Ubuntu 24.04"* ]]
}
reject platform arch "" x86_64
reject platform ubuntu 24.04 aarch64

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cp install.sh compose.setup.yml "$tmp/"
cd "$tmp"
source ./install.sh
platform() { :; }
docker() {
    case "$*" in
        "compose version"|info) return 0 ;;
        "compose -f compose.setup.yml ps --all --quiet looma") echo existing ;;
        *) touch "$tmp/mutated"; return 1 ;;
    esac
}
(
dependencies() { touch "$tmp/mutated"; }
main
[[ ! -e mutated ]]
touch settings.toml
if (main); then exit 1; fi
[[ -f settings.toml && ! -e mutated ]]

# Exercise the package integrity check without invoking apt or accessing the network.
)
mkdir bin
for tool in grep mktemp sha256sum; do ln -s "$(command -v "$tool")" "bin/$tool"; done
export TMPDIR="$tmp"
dpkg-query() { echo installed; }
confirm() { return 0; }
curl() { echo corrupt > "${@: -2:1}"; }
sudo() { : > "$tmp/mutated"; return 1; }
if output=$(PATH="$tmp/bin" dependencies 2>&1); then exit 1; fi
[[ $output == *'checksum mismatch'* && ! -e mutated ]]
