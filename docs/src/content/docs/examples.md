---
title: Examples
description: Run a command with curl and verify that workspace files survive a sandbox restart.
---

Use the server and Bash session from the [quick start](/sandport/quick-start/). Run each block in full, including the parentheses. They start a Bash subshell so the cleanup runs as soon as the block finishes.

Each example creates its own sandbox. The `EXIT` trap requests deletion even if a later command fails. If the shell disappears before cleanup, `ttl_seconds: 300` lets the running server [expire the sandbox](/sandport/lifecycle/#idle-timeout-and-expiration) after five minutes.

## Run a command with curl

The first request creates a sandbox and returns its ID. The second uses that ID in the `/exec` URL to run `echo` in the new sandbox. The `sandport_request` helper passes the authorization header through standard input so the key stays out of curl’s command-line arguments.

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

`jq .result` prints the guest command’s result. For this example, expect these values.

```json
{
  "exit_code": 0,
  "ok": true,
  "stderr": "",
  "stdout": "hello\n"
}
```

Check `exit_code` to decide whether the command succeeded. A program can exit with code `1` and still return HTTP 200 and `ok: true`. Inspect `stderr` for the program’s error message and [`timed_out`](/sandport/api/#commands-and-environment) if the deadline elapsed.

## Keep a file across a restart

Write a file, stop the sandbox and start it again using the same ID. The `/files/atomic` endpoint writes to a temporary file first, then moves the completed file into place. Other readers never see a partially written note.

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

Expect `10` bytes written, then `stopped`, `running` and `still here`. The final read confirms that `/workspace` survived a stop and start on the same sandbox. Deleting this sandbox removes the note. To keep files when you replace a Docker sandbox, [mount a named volume](/sandport/storage/#keep-a-workspace-across-replacements).
