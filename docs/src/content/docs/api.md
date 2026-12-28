---
title: HTTP API
description: Authenticate Sandport requests and look up sandbox, command, file, process, preview and volume endpoints.
---

`GET /healthz` reports the backend without authentication. Include `Authorization: Bearer $SANDPORT_KEY` on management requests. All paths below start at the server origin.

## Sandboxes

**`POST /v1/sandboxes`** creates a sandbox and waits for startup. Set `template`, `name`, `env` or `metadata` in JSON. Docker environment values must be single-line.

If the connection drops during creation, the server may already have started the sandbox. Generate an `Idempotency-Key` of 8–255 characters before the first request. Retry with the same body and key to get the existing sandbox back. A changed body for an existing key returns 409. Use a new key for each new sandbox.

**`GET /v1/sandboxes`** lists sandboxes. Filter by `state`, `runtime` or `name`. Add `?paginated=true&limit=20&offset=0` for rows, total and `has_more`.

Read or update a single sandbox with `GET` or `PATCH` at `/v1/sandboxes/{id}`. See [Sandbox lifecycle](/sandport/lifecycle/) for actions such as stop, start and delete.

## Commands and environment

**`POST /v1/sandboxes/{id}/exec`** accepts `cmd` as a shell string or argument array. Set `timeout_ms` between 100 and 300,000. The default is 30 seconds. Each output stream is limited to 1 MiB.

Use an array such as `{"cmd":["echo","$HOME"]}` to pass arguments literally. This prints the text `$HOME`. A string such as `{"cmd":"echo $HOME"}` runs through `/bin/sh -c`, so the shell expands the variable. Use the array form when a value comes from a user. See the [curl example and sample response](/sandport/examples/#run-a-command-with-curl).

:::note[Check the command result]
A timed-out command can return HTTP 200 with `result.timed_out` and exit code 124.
:::

**`PATCH /v1/sandboxes/{id}/env`** updates future commands, processes and terminals. Send `{"env":{"COLOR":"blue","OLD":null}}` to set `COLOR` and remove `OLD`. Existing processes and image entrypoints keep their original values. Treat the database and backups as sensitive.

## Guest files

Use `GET`, `PUT` or `DELETE` at `/v1/sandboxes/{id}/files` with a guest path such as `?path=/workspace/note.txt`. Read or write up to 16 MiB per request. Use `offset` and `limit` for ranges.

Append these paths to `/v1/sandboxes/{id}/files` for additional operations.

| Method | Suffix | Operation |
| --- | --- | --- |
| `PUT` | `/atomic` | Write a file atomically. |
| `POST` | `/mkdir` | Create a directory. |
| `GET` | `/list` | List directory contents. |
| `GET` | `/stat` | Inspect file metadata. |
| `GET` | `/find` | Find matching paths. |
| `GET` | `/grep` | Search file contents. |
| `POST` | `/replace` | Edit text. |
| `GET` | `/watch` | Receive polled changes over server-sent events (SSE). |

## Processes and terminals

Use `GET /v1/sandboxes/{id}/processes` to list processes or `POST` to launch a command. Use the returned handle for logs, stdin, streaming, signals and resizing.

For an [interactive terminal](/sandport/developer-tools/#open-an-interactive-terminal), open an authenticated WebSocket at `/v1/sandboxes/{id}/terminal`.

## Metrics and logs

**`GET /v1/sandboxes/{id}/metrics`** returns capacity and runtime counters. On Docker Engine, the first request for a running sandbox waits for a sample. Sandport refreshes the sample about every three seconds for 15 seconds after the last request. Check `ts` for the sample time. Samples expire after ten seconds or a state change. Local live counters are null.

On containers, `GET /v1/sandboxes/{id}/logs?tail=50` returns recent application output.

## Templates

**`GET /v1/templates`** lists templates. The default Docker template runs an idle process in the preloaded `--image`. Set `--template` to a different name to use the image’s entrypoint.

## Private previews

On Docker, send `{"port":8000,"ttl_seconds":300}` to `POST /v1/sandboxes/{id}/expose` to get a private HTTP URL and token. Pass the token in `x-pt-preview-token` through a trusted proxy.

- Use `POST /v1/sandboxes/{id}/expose/revoke` to revoke a token.
- Use `DELETE /v1/sandboxes/{id}/expose/{port}` to close the port.
- Each sandbox can have 256 preview requests and WebSockets open at once. Another request waits up to 30 seconds, then gets `429 preview_busy`. With gVisor or Kata, open preview connections close about three minutes after a pause.

Public exposure and raw TCP are disabled.

## Named volumes

**`GET /v1/volumes`** lists named volumes in name order, including detached volumes. The default `limit` is 50 and the maximum is 200. Pass `next_cursor` as `before` on the next request until the cursor is null. Fetch an individual volume for current usage.

Use `PUT`, `GET` or `DELETE` at `/v1/volumes/{name}` to open, inspect or delete a named Docker volume. Attach it at sandbox creation. A private mount allows one sandbox. Shared read-only mounts and subfolders are supported.

Upload up to 64 MiB directly or 1 GiB in a block batch. Use conditional writes and [revision history](/sandport/storage/#keep-a-workspace-across-replacements) to protect shared files.

## Platinum compatibility

The [compatibility checklist](/sandport/compatibility.csv) covers 154 operations from the sandbox, template, volume, region and runtime groups of the [Platinum API](https://api.platinum.dev/openapi.json). Sandport v1.4.0 implements part or all of 77 operations on Docker and 39 on local Linux. VM snapshots, forks, guest SSH, Firecracker and multiple regions remain outside this release.

During v1.x, clients can rely on [documented Docker and local fields and flags](https://github.com/hasdfa/sandport/blob/v1.4.0/README.md#compatibility-and-limits). Accept new JSON fields and match failures by status and `code`. We test the published Platinum SDK 0.13.7 against both backends.
