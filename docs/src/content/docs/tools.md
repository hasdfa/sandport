---
title: Developer tools
description: Inspect sandboxes with the Sandport CLI and stream the output of a background command.
---

## Inspect a sandbox

The Sandport executable also serves as the admin CLI. These read-only commands use `SANDPORT_KEY` and `SANDPORT_URL` from the [quick start](/sandport/quick-start/). Remote connections require trusted HTTPS.

```bash
./sandport doctor
./sandport list --limit 20 --offset 0
```

An empty list is normal after the quick start cleans up. For an existing sandbox, copy an ID from `rows` into the `SID` shell variable.

| Task | Command |
| --- | --- |
| Check state | `./sandport inspect "$SID"` |
| Check resource usage | `./sandport metrics "$SID"` |
| Read recent container output | `./sandport logs "$SID" --tail 50` |
| Stop the sandbox | `./sandport stop "$SID"` |
| Start the sandbox | `./sandport start "$SID"` |

## Stream a background command

This example creates a disposable sandbox, starts a command in its workspace and follows the output until it exits. Look for `hello` and an `exit` event with code zero.

```bash
(
  set -euo pipefail
  sandport_request() {
    curl -q -fsS --header @- "$@" <<< "Authorization: Bearer $SANDPORT_KEY"
  }
  base="$SANDPORT_URL/v1/sandboxes"
  id=$(sandport_request --json '{"ttl_seconds":300}' "$base" | jq -er .id)
  box="$base/$id"
  trap 'sandport_request -X DELETE "$box" >/dev/null' EXIT
  job=$(sandport_request --json '{"cmd":"echo hello","cwd":"/workspace"}' \
    "$box/processes" | jq -er .handle)
  sandport_request -N "$box/processes/$job/stream?max_seconds=5"
)
```

:::note[Process history]
Each sandbox keeps 16 process records in memory and 256 KiB per output stream. Process handles expire on restart. Each sandbox runs up to 32 commands, file operations and file watches at once. Further requests wait up to 30 seconds and then return `429 rate_limited`. The same error appears after five seconds if the requests and replies of one sandbox would need more than 192 MiB of server memory, or those of all sandboxes more than [`--guest-memory-mb`](https://github.com/hasdfa/sandport/blob/main/docs/operations.md#start-and-monitor). A 16 MiB file takes up to 24 MiB until the client has received it. `502 reply_refused` means that the command ran but its output did not fit.
:::

See the [developer API examples](/sandport/developer-tools/) to send stdin, resize a terminal, watch a directory, edit multiple files or build an incremental template.
