#!/usr/bin/env bash
# Requires a disposable Linux Docker host with alpine:3.22 cached.
set -euo pipefail
image=${1:?Pass the Sandport image reference}
root=$(mktemp -d)
port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
SANDPORT_KEY=$(openssl rand -hex 32)
export SANDPORT_KEY SANDPORT_URL="http://127.0.0.1:$port"
controller=
box=
api() {
  curl -q -fsS --max-time 25 --header @- "$@" <<<"Authorization: Bearer $SANDPORT_KEY"
}
cleanup() {
  if [[ -n "$box" ]]; then api -X DELETE "$box" >/dev/null || true; fi
  if [[ -n "$controller" ]]; then docker stop "$controller" >/dev/null || true; fi
  rm -rf "$root"
}
trap cleanup EXIT
start() {
  controller=$(docker run --rm -d --network host --stop-timeout 60 \
    --user "$(id -u):$(id -g)" --group-add "$(stat -c %g /var/run/docker.sock)" \
    --cap-drop ALL --security-opt no-new-privileges \
    --mount type=bind,src=/var/run/docker.sock,dst=/var/run/docker.sock \
    --mount "type=bind,src=$root,dst=$root" --workdir "$root" \
    -e SANDPORT_KEY -e SANDPORT_URL "$image" serve --listen "127.0.0.1:$port")
  curl -q -fs --retry 5 --retry-connrefused --retry-delay 1 "$SANDPORT_URL/healthz" |
    jq -e '.backend=="docker"'
  docker exec "$controller" sandport doctor | jq -e '.database=="sqlite"'
}
start
bash docs/examples/quickstart.sh
api -X PUT --json '{"type":"block"}' "$SANDPORT_URL/v1/volumes/test" >/dev/null
base="$SANDPORT_URL/v1/sandboxes"
id=$(api --json '{"ttl_seconds":300,"volumes":{"/workspace":{"volume":"test"}}}' "$base" | jq -er .id)
box="$base/$id"
api --json '{"cmd":"echo persisted > /workspace/index.html"}' "$box/exec" | jq -e '.result.exit_code==0'
api -X POST "$box/stop" | jq -e '.state=="stopped"'
docker stop "$controller" >/dev/null
start
api -X POST "$box/start" | jq -e '.state=="running"'
test "$(api "$box/files?path=/workspace/index.html")" = persisted
api --json '{"cmd":"(printf \"HTTP/1.1 200 OK\\r\\nContent-Length: 10\\r\\n\\r\\n\"; cat /workspace/index.html; sleep 2) | nc -l -p 8080"}' \
  "$box/processes" | jq -e '.handle != null'
token=$(api --json '{"port":8080}' "$box/expose" | jq -er .token)
test "$(curl -q -fsS --retry 3 --header @- "$SANDPORT_URL/preview/$id/8080/" <<<"x-pt-preview-token: $token")" = persisted
api -X DELETE "$box" >/dev/null
box=
api -X DELETE "$SANDPORT_URL/v1/volumes/test" >/dev/null
echo "Verified controller replacement, workspace and private preview"
