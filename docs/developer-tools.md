# Sandport v1.4.0 developer API

Use the [quick start](../README.md#quick-start) to start a private server. Run the Bash examples in order with curl 7.82+, jq and the same exported `SANDPORT_URL` and `SANDPORT_KEY`. The examples create a disposable sandbox with a 15-minute lifetime. The terminal example also uses Bun.

```bash
origin=${SANDPORT_URL%/}
developer_request() {
  curl -q --fail-with-body --silent --show-error --header @- "$@" \
    <<<"Authorization: Bearer $SANDPORT_KEY"
}
sid=$(developer_request --json '{"ttl_seconds":900}' "$origin/v1/sandboxes" | jq -er .id)
box="$origin/v1/sandboxes/$sid"
```

All sandbox routes below start at `$box`. Keep the service key on a trusted client. It grants control of every sandbox.

## Update the environment

```bash
developer_request -X PATCH --json '{"env":{"COLOR":"blue","OLD_COLOR":null}}' "$box/env" |
  jq .env_var_keys
developer_request --json '{"cmd":["printenv","COLOR"]}' "$box/exec" | jq -r .result.stdout
```

`PATCH /env` sets strings and removes keys with JSON `null`. The response lists managed keys. Values persist across restarts and apply to future exec commands, processes and terminals. Running processes and the container entrypoint keep their original environment. A process can override individual values at launch.

Use names matching `[A-Za-z_][A-Za-z_0-9]*`. Container values must be single-line. The accumulated changes, including removals, must fit in 96 KiB of JSON. Docker records upgraded from v0.6.0 recover key names from the container, so their list can include image defaults.

## Search, edit and watch files

```bash
developer_request -X PUT --data-binary 'item 42' "$box/files/atomic?path=/workspace/a.txt" | jq .bytes
developer_request -G "$box/files/find" --data-urlencode path=/workspace \
  --data-urlencode 'pattern=*.txt' | jq .matches
developer_request -G "$box/files/grep" --data-urlencode path=/workspace \
  --data-urlencode 'pattern=item [0-9]+' --data-urlencode max=10 | jq .lines
developer_request --json '{
  "path":"/workspace","glob":"*.txt","find":"item ([0-9]+)","replace":"order \\1"
}' "$box/files/replace" | jq .ok
developer_request "$box/files?path=/workspace/a.txt" | jq -Rr .
```

Expect `/workspace/a.txt:1:item 42` from grep and `order 42` from the last read. Find matches filename globs. Grep and replace apply Rust regular expressions line by line and skip non-UTF-8 files and files containing NUL. Replacement supports `&` for the whole match and `\1` through `\9` for captures. Each changed file is replaced atomically. Earlier edits survive if a later file fails.

- Use a guest file or directory. Searches skip symlinks and special files. Sandport rejects parent components (`..`), the guest root and the `/dev`, `/proc` and `/sys` trees.
- Find and grep default to 1,000 results. Set `max` from 1 to 10,000. Result text is capped at 1 MiB.
- A walk covers up to 10,000 entries and 4 MiB of paths. Text operations allow 16 MiB per file, 64 MiB read and 64 MiB written per request.

```bash
developer_request -N "$box/files/watch?path=/workspace&interval_ms=500&max_seconds=5"
```

`GET /files/watch` streams server-sent events (SSE) for a directory tree. To observe a change, write a file from another client after the `ready` event. Each poll sends a `heartbeat`. A `change` event carries JSON such as `{"path":"/workspace/a.txt","type":"file","ts":1735689600}`. Types include `dir`, `link` and `other`. Creation, modification and deletion use the same event. Recheck the path if you need its current state.

Polling can miss short-lived changes. Set `interval_ms` from 100 to 60,000 (default 1,000) and `max_seconds` from 1 to 300 (default 300). The stream ends at the deadline, at 24 MiB, on disconnect or when the sandbox stops.

## Start a background process and read its output

```bash
handle=$(developer_request --json '{
  "cmd":["sh","-c","cat && printenv COLOR"],"cwd":"/workspace","timeout_ms":30000
}' "$box/processes" | jq -er .handle)
job="$box/processes/$handle"
developer_request --json '{"data":"hello\n","close":true}' "$job/stdin" | jq .written
developer_request "$job?wait_ms=5000" | jq '{running,exit_code,wait_timed_out,timed_out}'
developer_request "$job/logs" | jq -r .stdout
developer_request -N "$job/stream?max_seconds=5"
```

Expect `hello` and `blue`, followed by an `exit` event on the replayed stream. Address the process by its handle. `GET /processes` lists records in `procs`.

| Request | Behavior |
| --- | --- |
| `POST /processes` | Accepts a shell string or argv in `cmd`, optional `env`, absolute `cwd` (default `/`) and `timeout_ms` up to 86,400,000. Zero or omission disables the process deadline. |
| `GET /processes/{handle}` | Set `wait_ms` up to 55,000. A wait timeout leaves the process running. Check `timed_out` for the process deadline. |
| `POST …/stdin` | Send up to 64 KiB decoded per request. Use `"encoding":"base64"` for binary input. |
| `POST …/signal` | Send `{"signal":"SIGTERM"}` to the process group. Add `"group":false` to target the process alone. |
| `DELETE /processes/{handle}` | Sends SIGKILL to a running group. Its exit record remains available until eviction or reset. |

Each sandbox keeps 16 process records in memory, including terminals. New launches evict the oldest completed record or return 409 if all slots are active. Restarting the sandbox or server loses the handles. Successful nonempty input counts as activity. Output alone does not prevent idle shutdown.

Sandport retains the last **256 KiB per output stream**. `GET …/logs` returns up to `limit` bytes per stream (default 64 KiB). Pass the returned `stdout_offset` and `stderr_offset` as query parameters for the next read. After exit, continue until both streams return empty. Check `stdout_dropped` and `stderr_dropped` for missing bytes. Use `encoding=base64` to preserve exact bytes.

`GET …/stream` accepts the same offsets and encoding over SSE. Each `stdout` or `stderr` event carries `data`, the next byte `offset` and a `dropped` count. An `exit` event reports the result. An `end` event gives offsets for reconnecting after `max_seconds` (5–1,800, default 1,800). Closing this stream leaves the process running.

## Open an interactive terminal

Upgrade `GET /terminal` to WebSocket with the bearer header. The default shell is `/bin/sh -i` in `/workspace`. Set `shell` to an executable path and `cwd` to an absolute directory. This Bun client resizes the terminal, prints `40 100` and exits.

```bash
BOX_URL="$box" bun - <<'JS'
const url = new URL(process.env.BOX_URL + "/terminal")
url.protocol = url.protocol === "https:" ? "wss:" : "ws:"
const ws = new WebSocket(url, {
  headers: { Authorization: "Bearer " + process.env.SANDPORT_KEY }
})
ws.binaryType = "arraybuffer"
ws.onopen = () => {
  ws.send(JSON.stringify({ type: "resize", cols: 100, rows: 40 }))
  ws.send(new TextEncoder().encode("stty size\nexit\n"))
}
ws.onmessage = ({ data }) => process.stdout.write(new Uint8Array(data))
JS
```

The socket accepts text or binary input up to 64 KiB per message. Send resize commands as JSON text. Output arrives as binary frames. A program that prints faster than the client reads waits for it. Sandport pings the client about every 30 seconds while no output is waiting, and cancels the terminal if nothing arrives from the client within 60 seconds of a ping. Standard WebSocket clients answer pings automatically. Disconnecting cancels the terminal, and so does a client that accepts no data for 30 seconds.

For a pseudo-terminal controlled over HTTP, launch a process with `"pty":true`. Output merges into stdout. Set `cols` and `rows` at launch or send `{"cols":100,"rows":40}` to `POST …/resize`. Both terminal APIs default to 80×24 and accept 1–1,000 per dimension. On a canonical PTY, `"close":true` sends the configured EOF character twice to flush a partial line and deliver EOF. Raw mode or disabled EOF returns 409 `pty_eof_unsupported` before writing.

## Check usage and clean up

```bash
developer_request "$box/metrics" | jq '{ts,state,cpu_pct,mem_used_mb,mem_limit_mb,disk_used_mb}'
if [[ $(developer_request "$origin/healthz" | jq -r .backend) != local ]]; then
  developer_request "$box/logs?source=app&tail=20" | jq '{lines,truncated}'
fi
developer_request -X DELETE "$box" | jq .state
```

Metrics report configured capacity, timestamps and available runtime measurements. On the local Docker Engine API, `ts` identifies the sample. The first request waits for a reading. While in use, [samples refresh](operations.md#tune-local-docker) about every three seconds and expire after ten seconds or a state change. Unavailable measurements are `null`, including live usage in local mode. Disk usage measures the writable container layer. Memory and disk usage fields ending in `_mb` use MiB.

Container logs combine the entrypoint's stdout and stderr. An idle container can return no lines. Only `source=app` is available. The default tail is 200 lines, with a range of 1–2,000 and a 1 MiB window. For background commands, read the handle's logs.

## Patch a built template

Use gzip, a trusted Docker BuildKit server with `--builds` and a ready template previously built through Sandport. Set `SANDPORT_BASE_TEMPLATE` to its ID or name. The configured startup template is ineligible. This example adds a file in a new image layer and preserves the source template's entrypoint and resource defaults.

```bash
templates="$origin/v1/templates"
grant=$(developer_request --json '{}' "$templates/from-build/presign")
printf 'version two\n' | gzip -c |
  curl -q -fsS --upload-file - --config <(jq -r '"url = " + (.upload_url | @json)' <<<"$grant")
patch=$(jq -n --arg base "$SANDPORT_BASE_TEMPLATE" --arg key "$(jq -er .context_s3_key <<<"$grant")" \
  '{name:"example-v2",source_template_name:$base,
    files:[{s3_key:$key,guest_path:"/opt/version.txt",mode:420}]}')
next=$(developer_request --json "$patch" "$templates/from-patch" | jq -er .id)
developer_request "$templates/$next" | jq '{state,source_template_id,build_logs}'
```

Repeat the final GET until `state` is `ready` or `failed`. Use the new ID when creating a sandbox. To remove an unused test template after the build finishes, run `developer_request -X DELETE "$templates/$next"`.

- Request a separate single-use URL for each of 1–4 files. Upload each file as raw gzip, without a tar wrapper or bearer header. Keep signed URLs private. Uploads expire 15 minutes after signing.
- Use distinct absolute destinations with path components made of ASCII letters, digits, dots, underscores, plus signs and hyphens. Empty components, `.`, `..` and the `/.sandport` prefix are reserved. JSON modes are decimal. Use 420 for 0644 (default) or 493 for 0755.
- Allow up to 1 GiB compressed per upload and 4 GiB expanded across the patch. Builds have a 10-minute deadline. The server admits 256 pending upload URLs, four uploads that have started and not yet been used by a build, and two concurrent builds. A `PUT` refused with 429 leaves its URL valid, so retry it later. Local namespaces and remote Docker do not support builds.
