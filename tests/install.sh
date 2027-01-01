#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
source ./install.sh

reject() {
    local output
    if output=$("$@" 2>&1); then exit 1; fi
    [[ $output == *"Use Ubuntu on x86-64"* ]]
}
reject platform arch "" x86_64
reject platform ubuntu 24.04 aarch64

# Every Ubuntu version reaches the hardware checks.
for version in 22.04 24.04 26.04 28.04; do
    output=$( {
        grep() { return 1; }
        platform ubuntu "$version" x86_64
    } 2>&1) && exit 1
    [[ $output == *"Enable hardware or nested virtualization."* ]]
done

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cp install.sh compose.yml "$tmp/"
cd "$tmp"
source ./install.sh
# Exercise fresh deployment with fixture tools and a disposable socket.
(
    python3 -c 'import socket; socket.socket(socket.AF_UNIX).bind("sandboxd.sock")'
    cat > sbx <<'SBX'
#!/usr/bin/env bash
printf '%s\n' "$*" >> sbx-calls
case "$*" in
    "--no-input diagnose --json")
        login=pass; policy=pass
        [[ ! -e need-login ]] || login=fail
        [[ ! -e need-policy ]] || policy=fail
        printf '{"checks":[{"id":"authentication","status":"%s"},{"id":"global-network-policy","status":"%s"}]}' "$login" "$policy"
        [[ $login == pass && $policy == pass ]] ;;
    "login") rm need-login ;;
    "policy init balanced") rm need-policy ;;
    "secret set openai --oauth") rm need-openai ;;
    "daemon status --json") printf '{"socket":"%s/sandboxd.sock"}' "$PWD" ;;
    "version --json") echo '{"client":{"version":"v0.57.0"},"server":{"version":"v0.57.0"}}' ;;
    "settings get platform.allowExperimentalFeatures") if [[ -e need-settings ]]; then echo false; else echo true; fi ;;
    "settings get feature.runtime-backend") echo true ;;
    "settings set platform.allowExperimentalFeatures true") rm need-settings ;;
    "daemon restart") touch restarted ;;
    "settings get ssh.agentForwardingEnabled") echo false ;;
    "settings get skills.defaultMode") echo off ;;
    "secret ls --global --service openai --quiet") if [[ ! -e need-openai ]]; then echo configured; fi ;;
    *) exit 1 ;;
esac
SBX
    chmod +x sbx
    export PATH="$tmp:$PATH" LOOMA_IMAGE=fixture
    platform() { :; }
    permissions() { :; }
    confirm() { return 1; }
    dpkg-query() { echo installed; }
    mv compose.yml main-compose
    docker() {
        case "$*" in
            "compose -f .compose."*" config --format json")
                command docker "$@" ;;
            "compose version"|info|"compose -f compose.yml ps --all --quiet looma") return 0 ;;
            "pull ghcr.io/iktrnch/looma:latest") touch pulled ;;
            "compose -f compose.yml up -d --no-recreate")
                [[ -f pulled ]]
                [[ $LOOMA_SANDBOX_SOCKET_DIR == "$tmp" && $LOOMA_SBX_BINARY == "$tmp/sbx" && $LOOMA_UID == "$UID" ]]
                touch deployed ;;
            "compose -f compose.yml exec -T looma test -s /var/lib/looma/setup/setup-token") test -f deployed ;;
            *) exit 1 ;;
        esac
    }
    curl() {
        if [[ ${!#} == http://127.0.0.1:5662/api/setup ]]; then echo 401
        else
            [[ $* == *https://raw.githubusercontent.com/iktrnch/looma/main/compose.yml* ]]
            cp main-compose "${!#}"
        fi
    }
    if (
        curl() { return 1; }
        main > download-failure 2>&1
    ); then exit 1; fi
    [[ ! -e compose.yml && ! -e deployed && ! -e .env ]]
    grep -q "Cannot download compose.yml from GitHub main" download-failure
    cat > invalid-compose.yml <<'COMPOSE'
services:
  looma:
    image: example.invalid/fixture
    ports:
      - "127.0.0.1:5662:5662"
    secrets:
      - legacy-key
secrets:
  legacy-key:
    file: ./github-app.pem
COMPOSE
    if (
        curl() { cp invalid-compose.yml "${!#}"; }
        main > invalid-compose 2>&1
    ); then exit 1; fi
    [[ ! -e compose.yml && ! -e deployed && ! -e .env ]]
    grep -q "without requiring a GitHub key" invalid-compose
    echo fixture-key > github-app.pem
    main > instructions
    [[ $(cat github-app.pem) == fixture-key ]]
    rm github-app.pem
    command docker compose config --format json | jq -e '.services.looma.secrets == null and any(.services.looma.ports[]; .target == 5662)' >/dev/null
    [[ $(grep -c '^login$' sbx-calls || :) == 0 ]]
    [[ $(grep -c '^policy init balanced$' sbx-calls || :) == 0 ]]
    [[ ! -e restarted ]]
    touch need-login need-policy need-openai need-settings
    configure_sbx
    [[ ! -e need-login && ! -e need-policy && ! -e need-openai && ! -e need-settings && -e restarted ]]
    [[ $(grep -c '^login$' sbx-calls) == 1 ]]
    [[ $(grep -c '^policy init balanced$' sbx-calls) == 1 ]]
    configure_sbx
    [[ $(grep -c '^login$' sbx-calls) == 1 ]]
    [[ $(grep -c '^policy init balanced$' sbx-calls) == 1 ]]
    [[ $(stat -c %a .env) == 600 ]]
    grep -q "LOOMA_IMAGE='ghcr.io/iktrnch/looma:latest'" .env
    grep -q "LOOMA_SANDBOX_SOCKET_DIR='$tmp'" .env
    cp .env before
    main
    cmp .env before
    sed -i 's/^COMPOSE_FILE=.*/COMPOSE_FILE=compose.setup.yml/' .env
    echo '# looma-github-app.pem' > compose.yml
    cp compose.yml old-manual
    main
    cmp old-manual compose.yml.manual-backup
    grep -qx COMPOSE_FILE=compose.yml .env
    command docker compose config --format json | jq -e '.services.looma.secrets == null' >/dev/null
    rm .env
    rm deployed
    docker() {
        case "$*" in
            "pull ghcr.io/iktrnch/looma:latest") return 1 ;;
            *) touch unexpected; return 1 ;;
        esac
    }
    if (deploy > pull-failure 2>&1); then exit 1; fi
    [[ ! -e deployed && ! -e unexpected ]]
    grep -q "Cannot pull" pull-failure
    grep -q 'Open http://127.0.0.1:5662 privately' instructions
    grep -q 'exec looma cat /var/lib/looma/setup/setup-token' instructions
)

platform() { :; }
docker() {
    case "$*" in
        "compose version"|info) return 0 ;;
        "compose -f compose.yml ps --all --quiet looma") echo existing ;;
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

)
# Exercise the package integrity check without invoking apt or accessing the network.
mkdir bin
for tool in grep mktemp sha256sum; do ln -s "$(command -v "$tool")" "bin/$tool"; done
export TMPDIR="$tmp"
dpkg-query() { echo installed; }
confirm() { return 0; }
curl() { echo corrupt > "${@: -2:1}"; }
sudo() { : > "$tmp/mutated"; return 1; }
if output=$(PATH="$tmp/bin" dependencies 2>&1); then exit 1; fi
[[ $output == *'checksum mismatch'* && ! -e mutated ]]

(
    mkdir persistence
    cd persistence
    export LOOMA_IMAGE=ghcr.io/iktrnch/looma:latest LOOMA_UID=1234
    export LOOMA_SANDBOX_SOCKET_DIR="/tmp/nondefault socket" LOOMA_SBX_BINARY="/opt/nondefault sbx"
    (sync() { return 1; }; if (persist_deployment); then exit 1; fi; [[ ! -e .env ]])
    persist_deployment
    grep -qx "LOOMA_UID='1234'" .env
    grep -qx "LOOMA_SBX_BINARY='/opt/nondefault sbx'" .env
    cp .env original
    if (persist_deployment); then exit 1; fi
    cmp .env original
)
