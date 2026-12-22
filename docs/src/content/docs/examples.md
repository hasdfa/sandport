---
title: Examples
description: Run a command with curl and verify that workspace files survive a sandbox restart.
---

Use the server and Bash session from the [quick start](/sandport/quick-start/). Each example requests a five-minute sandbox lifetime and deletes the sandbox on exit.

## Run a command with curl

Pass the authorization header to curl through standard input. Read the sandbox ID from the create response and use it in the command URL.

```bash
(
  set -euo pipefail
  base="$SANDPORT_URL/v1/sandboxes"
  sandport_request() {
    curl -q -fsS --header @- "$@" <<< "Authorization: Bearer $SANDPORT_KEY"
  }
  id=$(sandport_request --json '{"ttl_seconds":300}' "$base" | jq -er .id)
  trap 'sandport_request -X DELETE "$base/$id" >/dev/null' EXIT
  sandport_request --json '{"cmd":["echo","hello"]}' "$base/$id/exec" | jq .result
)
```

Check `result.exit_code` as well as the HTTP status. Here the command should exit with code `0` and print `hello` to `stdout`.

## Keep a file across a restart

Write a file atomically, stop the sandbox and start it again. Files in `/workspace` survive this sequence on both backends.

```bash
(
  set -euo pipefail
  base="$SANDPORT_URL/v1/sandboxes"
  sandport_request() {
    curl -q -fsS --header @- "$@" <<< "Authorization: Bearer $SANDPORT_KEY"
  }
  id=$(sandport_request --json '{"ttl_seconds":300}' "$base" | jq -er .id)
  box="$base/$id"
  trap 'sandport_request -X DELETE "$box" >/dev/null' EXIT
  file=/workspace/note.txt
  sandport_request -X PUT --data-binary 'still here' \
    "$box/files/atomic?path=$file" | jq .bytes
  sandport_request -X POST "$box/stop" | jq -r .state
  sandport_request -X POST "$box/start" | jq -r .state
  sandport_request "$box/files?path=$file" | jq -Rr .
)
```

Expect `10` bytes written, then `stopped`, `running` and `still here`. The exit trap requests deletion even if a later step fails.
