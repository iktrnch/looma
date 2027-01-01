#!/usr/bin/env bash
# Run as the dedicated controller user from a private installation directory.
set -euo pipefail
set +x
umask 077

fail() { echo "Looma: $*" >&2; exit 1; }
confirm() {
    local answer
    read -r -p "$1 [y/N] " answer || return 1
    [[ $answer == y || $answer == Y ]]
}

platform() {
    [[ $1 == ubuntu && $2 == 24.04 && $3 == x86_64 ]] ||
        fail "Use Ubuntu 24.04 LTS on x86-64 with hardware virtualization."
    grep -Eqw 'vmx|svm' /proc/cpuinfo || fail "Enable hardware or nested virtualization."
    [[ -c /dev/kvm ]] || fail "Load the KVM modules and verify /dev/kvm."
    (( EUID != 0 )) || fail "Run as the dedicated Looma user, without sudo."
    for dir in "$HOME" /var/lib; do
        (( $(df -Pk "$dir" | awk 'END {print $4}') >= 10485760 )) ||
            fail "Free at least 10 GiB on the filesystem containing $dir."
    done
}

dependencies() {
    local packages=() tmp deb digest tool
    for tool in curl jq ca-certificates; do
        dpkg-query -W -f='${db:Status-Status}' "$tool" 2>/dev/null | grep -qx installed || packages+=("$tool")
    done
    if ! command -v docker >/dev/null; then
        packages+=(docker.io docker-compose-v2)
    elif ! docker compose version >/dev/null 2>&1; then
        dpkg-query -W docker.io >/dev/null 2>&1 ||
            fail "Install the Compose plugin for your existing Docker distribution and retry."
        packages+=(docker-compose-v2)
    fi
    if (( ${#packages[@]} )); then
        confirm "Install ${packages[*]} from signed Ubuntu repositories?" || fail "Dependencies required."
        sudo apt-get update
        sudo apt-get install --no-remove --no-upgrade "${packages[@]}"
    fi
    if ! command -v sbx >/dev/null; then
        confirm "Install Docker Sandboxes v0.57.0 from Docker's GitHub release?" || fail "SBX required."
        tmp=$(mktemp -d)
        deb="$tmp/DockerSandboxes-linux-amd64-ubuntu2404.deb"
        digest=7179415fa8229c616911689676be06fc02939f40e89c3b0d3dfdf8e85ff3b6c1
        curl --proto '=https' --proto-redir '=https' -fsSL -o "$deb" \
            "https://github.com/docker/sbx-releases/releases/download/v0.57.0/${deb##*/}"
        echo "$digest  $deb" | sha256sum --check --status || fail "SBX checksum mismatch. Package rejected."
        sudo apt-get install --no-remove --no-upgrade "$deb"
        rm -f "$deb"
        rmdir "$tmp"
    fi
    sbx version --json | jq -e '.client.version == "v0.57.0"' >/dev/null ||
        fail "Use SBX v0.57.0. Existing versions are never replaced automatically."
}

permissions() {
    local groups=() group
    [[ -r /dev/kvm && -w /dev/kvm ]] || groups+=(kvm)
    if ! docker info >/dev/null 2>&1; then
        [[ -S /var/run/docker.sock ]] || fail "Start Docker Engine with sudo systemctl start docker and retry."
        groups+=(docker)
    fi
    if (( ${#groups[@]} )); then
        confirm "Grant $USER access to ${groups[*]}? Docker group access is root-equivalent." ||
            fail "Configure Docker and KVM access before continuing."
        for group in "${groups[@]}"; do sudo usermod -aG "$group" "$USER"; done
        fail "Log out completely, sign in again and rerun bash install.sh."
    fi
    [[ $(docker context inspect --format '{{.Endpoints.docker.Host}}') == unix://* && -z ${DOCKER_HOST:-} ]] ||
        fail "Select a local Docker Engine and unset DOCKER_HOST."
}

configure_sbx() {
    local key value current changed=false
    echo "For headless Docker sign-in, pipe a Docker access token to sbx login --username USER --password-stdin."
    if confirm "Sign in to Docker Sandboxes now? Skip if already signed in."; then sbx login; fi
    while read -r key value; do
        current=$(sbx settings get "$key")
        if [[ $key == feature.runtime-backend && $current == '{'* ]]; then
            current=$(jq -r '.enabled' <<<"$current")
        fi
        [[ $current == "$value" ]] && continue
        confirm "Set SBX $key to $value and restart the daemon after configuration?" </dev/tty ||
            fail "Review SBX settings before retrying."
        sbx settings set "$key" "$value"
        changed=true
    done <<'SETTINGS'
platform.allowExperimentalFeatures true
feature.runtime-backend true
ssh.agentForwardingEnabled false
skills.defaultMode off
SETTINGS
    if $changed; then sbx daemon restart; fi
    sbx version --json | jq -e '.server.version == "v0.57.0"' >/dev/null ||
        fail "Check sbx daemon status and restart the v0.57.0 daemon."
    if confirm "Initialize a new balanced network policy? Skip if already configured."; then
        sbx policy init balanced
    fi
    local credentials
    credentials=$(sbx secret ls --global --service openai --quiet)
    if [[ -z $credentials ]]; then
        if confirm "Sign in to OpenAI with a browser? Choose no to enter an API key on a headless host."; then
            sbx secret set openai --oauth
        else
            sbx secret set openai
        fi
    fi
    echo "Review the network policy and approve the OpenAI domains requested by the Codex kit."
}

persist_deployment() {
    [[ ! -e .env && ! -L .env ]] || fail "Existing .env preserved. Use upgrade instructions."
    local temporary
    temporary=$(mktemp .looma-env.XXXXXXXX)
    chmod 600 "$temporary"
    {
        echo '# Looma managed deployment v1'
        local key value
        for key in LOOMA_IMAGE LOOMA_UID LOOMA_SANDBOX_SOCKET_DIR LOOMA_SBX_BINARY; do
            value=${!key}
            [[ $value != *"'"* && $value != *$'\n'* && $value != *$'\r'* ]] ||
                fail "Unsupported character in $key. Use a path without quotes or newlines."
            printf "%s='%s'\n" "$key" "$value"
        done
    } > "$temporary"
    sync -f "$temporary" || { rm -f "$temporary"; return 1; }
    mv -n "$temporary" .env || return 1
    [[ ! -e $temporary ]] || fail "Another installation created .env. Existing file preserved."
    sync -f .
}

deploy() {
    local socket attempt
    socket=$(sbx daemon status --json | jq -er '.socket')
    [[ -S $socket && -w $socket && ${socket##*/} == sandboxd.sock ]] ||
        fail "Check the local sandboxd.sock path and permissions."
    docker pull ghcr.io/iktrnch/looma:latest ||
        fail "Cannot pull ghcr.io/iktrnch/looma:latest. Check network and registry access, then retry."
    export LOOMA_IMAGE=ghcr.io/iktrnch/looma:latest LOOMA_UID="$UID" LOOMA_SANDBOX_SOCKET_DIR="${socket%/*}"
    LOOMA_SBX_BINARY=$(realpath "$(command -v sbx)")
    export LOOMA_SBX_BINARY
    if [[ ! -f .env ]]; then persist_deployment; fi
    docker compose -f compose.setup.yml up -d --no-recreate
    for attempt in {1..30}; do
        if docker compose -f compose.setup.yml exec -T looma test -s /var/lib/looma/setup/setup-token &&
            [[ $(curl -s --max-time 2 -o /dev/null -w '%{http_code}' http://127.0.0.1:5662/api/setup) == 401 ]]; then
            echo "Open http://127.0.0.1:5662 privately. For remote access run ssh -L 5662:127.0.0.1:5662 USER@HOST."
            echo "Read the generated token privately with docker compose -f compose.setup.yml exec looma cat /var/lib/looma/setup/setup-token"
            return
        fi
        sleep 1
    done
    fail "Setup did not start. Check docker compose -f compose.setup.yml logs looma."
}

main() {
    cd -- "$(dirname -- "${BASH_SOURCE[0]}")"
    . /etc/os-release
    platform "${ID:-}" "${VERSION_ID:-}" "$(uname -m)"

    if [[ -e .env || -L .env ]]; then
        [[ -f .env && ! -L .env && $(head -n 1 .env) == '# Looma managed deployment v1' ]] ||
            fail "Unmanaged .env detected. Existing installation preserved."
        [[ -f compose.setup.yml ]] || fail "Restore compose.setup.yml from the matching release."
        echo "Managed installation preserved. Use docker compose -f compose.setup.yml with its saved .env."
        return
    fi
    [[ ! -e settings.toml && ! -e github-app.pem ]] ||
        fail "Existing installation files detected. Use the upgrade instructions and keep your state volume."
    local existing
    if [[ -f compose.setup.yml ]] && docker compose version >/dev/null 2>&1 && docker info >/dev/null 2>&1; then
        existing=$(docker compose -f compose.setup.yml ps --all --quiet looma)
        if [[ -n $existing ]]; then
            echo "Existing Looma container preserved. Check docker compose -f compose.setup.yml ps."
            return
        fi
    fi
    dependencies
    permissions
    if [[ ! -e compose.setup.yml ]]; then
        local asset
        asset=$(mktemp .compose.setup.XXXXXXXX)
        if ! curl --proto '=https' --proto-redir '=https' -fsSL \
            https://github.com/iktrnch/looma/releases/latest/download/compose.setup.yml -o "$asset"; then
            rm -f "$asset"
            fail "Cannot download the published deployment file. Check release availability and retry."
        fi
        docker compose -f "$asset" config --quiet || fail "Invalid release deployment file."
        mv "$asset" compose.setup.yml
    fi
    configure_sbx
    deploy
}

if [[ ${BASH_SOURCE[0]} == "$0" ]]; then main; fi
