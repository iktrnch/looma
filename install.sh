#!/usr/bin/env bash
# Run as the dedicated controller user from a private installation directory.
set -euo pipefail
set +x
umask 077

fail() { echo "Looma: $*" >&2; exit 1; }

platform() {
    [[ $1 == ubuntu && $3 == x86_64 ]] ||
        fail "Use Ubuntu on x86-64 with hardware virtualization."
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
        echo "Installing missing Ubuntu packages: ${packages[*]}"
        sudo apt-get update
        sudo apt-get install -y --no-remove --no-upgrade "${packages[@]}"
    fi
    if ! command -v sbx >/dev/null; then
        echo "Installing Docker Sandboxes v0.57.0."
        tmp=$(mktemp -d)
        deb="$tmp/DockerSandboxes-linux-amd64-ubuntu2404.deb"
        digest=7179415fa8229c616911689676be06fc02939f40e89c3b0d3dfdf8e85ff3b6c1
        curl --proto '=https' --proto-redir '=https' -fsSL -o "$deb" \
            "https://github.com/docker/sbx-releases/releases/download/v0.57.0/${deb##*/}"
        echo "$digest  $deb" | sha256sum --check --status || fail "SBX checksum mismatch. Package rejected."
        sudo apt-get install -y --no-remove --no-upgrade "$deb"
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
        echo "Granting $USER access to ${groups[*]}. Docker group access is root-equivalent."
        for group in "${groups[@]}"; do sudo usermod -aG "$group" "$USER"; done
        fail "Log out completely, sign in again and rerun bash install.sh."
    fi
    [[ $(docker context inspect --format '{{.Endpoints.docker.Host}}') == unix://* && -z ${DOCKER_HOST:-} ]] ||
        fail "Select a local Docker Engine and unset DOCKER_HOST."
}

diagnostic_status() {
    local report
    report=$(sbx --no-input diagnose --json) || :
    jq -er --arg id "$1" '[.checks[] | select(.id == $id) | .status] | if length == 1 then .[0] else error("Missing SBX diagnostic check") end' <<< "$report"
}

configure_sbx() {
    local key value current changed=false
    while read -r key value; do
        current=$(sbx settings get "$key")
        if [[ $key == feature.runtime-backend && $current == '{'* ]]; then
            current=$(jq -r '.enabled' <<<"$current")
        fi
        [[ $current == "$value" ]] && continue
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
    local status
    status=$(diagnostic_status authentication)
    if [[ $status == fail ]]; then
        echo "Docker sign-in is required."
        sbx login
        status=$(diagnostic_status authentication)
    fi
    [[ $status == pass ]] || fail "Docker authentication could not be verified. Run sbx diagnose."
    status=$(diagnostic_status global-network-policy)
    if [[ $status == fail ]]; then
        echo "Configuring sandbox network access for development services."
        sbx policy init balanced
        status=$(diagnostic_status global-network-policy)
    fi
    [[ $status == pass ]] || fail "Sandbox network configuration could not be verified. Run sbx diagnose."
    local credentials
    credentials=$(sbx secret ls --global --service openai --quiet)
    if [[ -z $credentials ]]; then
        echo "OpenAI sign-in is required for Codex."
        sbx secret set openai --oauth
    fi
}

persist_deployment() {
    [[ ! -e .env && ! -L .env ]] || fail "Existing .env preserved. Use upgrade instructions."
    local temporary
    temporary=$(mktemp .looma-env.XXXXXXXX)
    chmod 600 "$temporary"
    {
        echo '# Looma managed deployment v1'
        echo 'COMPOSE_FILE=compose.setup.yml'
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

deployment_file() {
    local backup=false
    if [[ -e compose.setup.yml ]]; then
        # A previous installer downloaded the manual deployment under this filename.
        if ! grep -q 'looma-github-app.pem' compose.setup.yml; then return; fi
        [[ ! -e compose.setup.yml.manual-backup ]] ||
            fail "Manual Compose backup already exists. Existing files preserved."
        backup=true
    fi
    local asset
    asset=$(mktemp .compose.setup.XXXXXXXX)
    if ! curl --proto '=https' --proto-redir '=https' -fsSL \
        https://raw.githubusercontent.com/iktrnch/looma/main/compose.setup.yml -o "$asset"; then
        rm -f "$asset"
        fail "Cannot download compose.setup.yml from GitHub main. Check network access and retry."
    fi
    if ! docker compose -f "$asset" config --format json |
        jq -e '.services.looma.secrets == null and any(.services.looma.ports[]; .target == 5662)' >/dev/null; then
        rm -f "$asset"
        fail "Downloaded Compose file must expose private setup without requiring a GitHub key."
    fi
    if $backup; then cp -p compose.setup.yml compose.setup.yml.manual-backup; fi
    mv "$asset" compose.setup.yml
}

select_compose() {
    if ! grep -q '^COMPOSE_FILE=' .env; then
        local temporary
        temporary=$(mktemp .looma-env.XXXXXXXX)
        cat .env > "$temporary"
        printf '\nCOMPOSE_FILE=compose.setup.yml\n' >> "$temporary"
        chmod 600 "$temporary"
        sync -f "$temporary"
        mv "$temporary" .env
        sync -f .
    fi
}

main() {
    cd -- "$(dirname -- "${BASH_SOURCE[0]}")"
    . /etc/os-release
    platform "${ID:-}" "${VERSION_ID:-}" "$(uname -m)"

    if [[ -e .env || -L .env ]]; then
        [[ -f .env && ! -L .env && $(head -n 1 .env) == '# Looma managed deployment v1' ]] ||
            fail "Unmanaged .env detected. Existing installation preserved."
        [[ -f compose.setup.yml ]] || fail "Restore the original compose.setup.yml from your installation backup."
        deployment_file
        select_compose
        echo "Managed installation preserved. Use docker compose -f compose.setup.yml with its saved .env."
        return
    fi
    [[ ! -e settings.toml ]] ||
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
    deployment_file
    configure_sbx
    deploy
}

if [[ ${BASH_SOURCE[0]} == "$0" ]]; then main; fi
