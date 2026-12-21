#!/usr/bin/env bash
# Run with Bash, curl 7.82+ and jq. Use the same SANDPORT_KEY as the server.
set -euo pipefail
: "${SANDPORT_KEY:?Set SANDPORT_KEY to the service key used by Sandport}"
origin=${SANDPORT_URL:-http://127.0.0.1:8787}
base="${origin%/}/v1/sandboxes"

sandport() {
  curl -q -fsS --header @- "$@" <<< "Authorization: Bearer $SANDPORT_KEY"
}

id=$(sandport --json '{"template":"default","ttl_seconds":300}' "$base" | jq -er '.id')
trap 'sandport -X DELETE "$base/$id" >/dev/null' EXIT

sandport --json '{"cmd":"echo Hello from Sandport > /workspace/hello.txt"}' "$base/$id/exec" |
  jq -e '.result.exit_code == 0' >/dev/null
sandport "$base/$id/files?path=/workspace/hello.txt" |
  jq -Rse '. == "Hello from Sandport\n"' >/dev/null
echo "Verified /workspace/hello.txt"
