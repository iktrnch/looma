#!/usr/bin/env bash
set -euo pipefail
image=${1:?Specify the built image}
name="looma-onboarding-test-$$"
tmp=$(mktemp -d)
cleanup() {
    docker container rm -f "$name" >/dev/null 2>&1 || true
    docker volume rm "$name" >/dev/null 2>&1 || true
    rm -rf "$tmp"
}
trap cleanup EXIT
docker volume create "$name" >/dev/null
docker run -d --name "$name" --read-only --cap-drop ALL --security-opt no-new-privileges \
    --tmpfs /tmp:mode=1777,nosuid,nodev \
    -p 127.0.0.1::5662 -v "$name:/var/lib/looma" "$image" >/dev/null
address="http://$(docker port "$name" 5662/tcp)"
for attempt in {1..60}; do
    if [[ $(curl -s -o /dev/null -w '%{http_code}' "$address/api/setup") == 401 ]]; then break; fi
    sleep 1
done
[[ $(curl -s -o /dev/null -w '%{http_code}' "$address/api/setup") == 401 ]]
curl -fsS "$address/" -o "$tmp/index.html"
grep -q 'Looma' "$tmp/index.html"
# Verify the compiled WASM asset is actually available.
wasm=$(sed -n "s/.*module_or_path: '\([^']*\.wasm\)'.*/\1/p" "$tmp/index.html")
[[ -n $wasm ]]
curl -fsS "$address$wasm" -o "$tmp/frontend.wasm"
[[ $(od -An -tx1 -N4 "$tmp/frontend.wasm" | tr -d ' \n') == 0061736d ]]
for path in webhooks/linear webhooks/github; do
    [[ $(curl -s -o /dev/null -w '%{http_code}' "$address/$path") == 404 ]]
done
docker exec "$name" test -s /var/lib/looma/setup/setup-token
docker restart "$name" >/dev/null
address="http://$(docker port "$name" 5662/tcp)"
for attempt in {1..30}; do
    if [[ $(curl -s -o /dev/null -w '%{http_code}' "$address/api/setup") == 401 ]]; then break; fi
    sleep 1
done
[[ $(curl -s -o /dev/null -w '%{http_code}' "$address/api/setup") == 401 ]]
echo 'Onboarding image smoke passed without provider credentials or sandbox daemon.'
