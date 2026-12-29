# Volumes and Kortix Files

**Sandport v1.5.1 · Linux and Docker**

Use a private volume for a session's `/workspace`. Use a shared volume for project Files and personal folders. Both keep data on the Docker host after a sandbox is deleted. The local backend only preserves its own sandbox workspace.

| What you need | Create or open by name | Mount in the sandbox |
| --- | --- | --- |
| A session workspace | `{"type":"block"}` or legacy `{"sync_mode":"git"}` | `{"volume":"session-a","share":"private"}` |
| A project's Files | `{"type":"sharedfs"}` or legacy `{"sync_mode":"drive"}` | `{"volume":"project-a","share":"node"}` |
| One person's folder | Use the same shared volume | `{"volume":"project-a","share":"node","subdir":"/users/alex"}` |
| A read-only folder | Use the same shared volume | Add `"read_only":true` to a node mount |

A block workspace is an ordinary local directory with one sandbox attachment at a time. Stopped sandboxes keep their claims. Sandport rejects a node mount of a block workspace. It does not emulate VM disks, Git synchronization, per-mount copies or conflict merges. On a shared volume, changes are immediately visible to other mounts. Kortix decides which folders each person may mount. Anyone with the Sandport key can read the entire volume.

## Find a volume

Sandport supports authenticated `GET /v1/volumes?limit=50` on Docker, gVisor, Kata and Podman. The response has a `volumes` array ordered by name, including detached volumes. Pass the returned `next_cursor` as `before` until the cursor is null. The default limit is 50 and the maximum is 200. The list reads metadata only. Fetch an individual volume for current usage.

The [optional dashboard](../dashboard/README.md) uses `?paginated=true&limit=50&offset=0` for numbered pages with `rows`, `total` and `has_more`. The v1.0.0 server supports lookup by name. On that version the dashboard discovers names from sandbox mounts, and you can enter the name of a detached volume directly.

## Try it in isolation

[Download and verify Sandport](../README.md#1-download-and-verify) on a disposable Linux host with a local Docker Engine and a cached `alpine:3.22` image. Run the examples in order from the extracted directory in one fresh Bash shell. The examples use curl 7.82 or newer, jq, OpenSSL and GNU coreutils. Keep your existing Kortix settings unchanged.

### 1. Start a private test server

Use a free loopback port and a fresh data directory. This example caps API writes at 128 MiB of live regular-file data per volume. Leave live mounts disabled for this walkthrough.

```bash
set -euo pipefail
demo_dir=$(mktemp -d)
origin=http://127.0.0.1:18787
export SANDPORT_KEY="$(openssl rand -hex 32)"
./sandport --backend docker --listen 127.0.0.1:18787 \
  --data "$demo_dir/data" --volume-quota 134217728 &
server_pid=$!
sid=
volume_api() {
  curl -q --fail-with-body --silent --show-error --header @- "$@" \
    <<<"Authorization: Bearer $SANDPORT_KEY"
}
finish_demo() {
  if [[ -n "$sid" ]]; then
    volume_api -X DELETE "$origin/v1/sandboxes/$sid" >/dev/null || true
  fi
  kill "$server_pid" 2>/dev/null || true
  wait "$server_pid" || true
  unset SANDPORT_KEY
  printf 'Isolated data remains in %s\n' "$demo_dir"
}
trap finish_demo EXIT
curl -fsS --retry 5 --retry-connrefused "$origin/healthz" | jq -e '.backend=="docker"'
kill -0 "$server_pid"
volumes="$origin/v1/volumes"
drive="$volumes/demo-files"
volume_api --json '{"name":"demo-work","type":"block","if_exists":"open"}' "$volumes" | jq .type
volume_api -X PUT --json '{"sync_mode":"drive"}' "$drive" | jq .id
```

`POST /v1/volumes` creates a named volume and returns 201. Reusing the name returns 409 unless you specify `"if_exists":"open"`. The legacy `PUT /v1/volumes/{name}` opens or creates. Reopening preserves the original type. Use names up to 63 ASCII characters, starting with a letter or digit and containing only letters, digits, dots, underscores or hyphens. The name `limits` is reserved.

### 2. Save a file and reject a stale edit

A direct upload accepts 64 MiB. Use `overwrite=true` to replace an existing file. Read the file's ETag or use its returned `version` as `If-Match`. A stale version returns 412 and leaves the newer contents intact. The wildcard `*` requires an existing regular file.

```bash
file="$drive/files/content?path=/users/alex/note.txt"
initial=$(volume_api -X PUT --data-binary 'first' "$file")
rev=$(jq -er .commit_id <<<"$initial")
version=$(jq -er .version <<<"$initial")
volume_api -X PUT -H "If-Match: \"$version\"" --data-binary 'second' \
  "$file&overwrite=true" | jq .version
stale=$(curl -q -sS -o /dev/null -w '%{http_code}' -X PUT --header @- \
  -H "If-Match: \"$version\"" --data-binary 'stale' "$file&overwrite=true" \
  <<<"Authorization: Bearer $SANDPORT_KEY")
test "$stale" = 412
test "$(volume_api "$file")" = second
test "$(volume_api "$file&at=$rev")" = first
volume_api "$drive/files/stat?path=/users/alex&include=usage" | jq .usage
```

The same `at` query selects retained versions for listing, stat, usage and content reads. File reads support a single HTTP byte range. The API accepts octal permissions such as `mode=640` and modification times in Unix milliseconds via `mtime_ms` on direct uploads.

Other Files operations use the same named volume URL. For example, with `drive` set above, append these paths to `$drive`.

| Operation | Request | Notes |
| --- | --- | --- |
| List | `GET /files?path=/users&recursive=true&limit=100` | Pass the URL-encoded `next_cursor` back as `cursor` until it is null. A page can be short if a guest deletes files meanwhile. Maximum 10,000 entries per page. |
| Create a folder | `POST /files/folder` | Send `{"path":"/project/notes"}`. Missing parents are created. |
| Move | `POST /files/move` | Send `{"src":"/project/notes","dst":"/project/archive","overwrite":false}`. |
| Remove | `DELETE /files?path=/project/archive` | Add `recursive=true` to remove a nonempty directory. |
| Inspect a revision | `GET /commits/{id}` | Use a commit ID from `GET /commits`. Page with `limit` and `before`. |

### 3. Upload a batch through the block API

This example makes one full block, a short final block and an empty file. Kortix uses the same protocol for large files and batches. Hash the raw bytes of each chunk in order, then send only the hashes listed in `missing`.

```bash
blocks="$demo_dir/blocks"
mkdir "$blocks"
head -c 1048576 /dev/zero > "$blocks/full"
printf 'end' > "$blocks/tail"
a=$(sha256sum "$blocks/full" | cut -d' ' -f1)
b=$(sha256sum "$blocks/tail" | cut -d' ' -f1)
mv "$blocks/full" "$blocks/$a"
mv "$blocks/tail" "$blocks/$b"
plan=$(jq -n --arg a "$a" --arg b "$b" '{
  overwrite: false,
  files: [
    {path:"/project/data.bin",size:1048579,blocks:[$a,$b]},
    {path:"/project/empty.txt",size:0,blocks:[]}
  ]
}')
pending=$(volume_api --json "$plan" "$drive/files/upload")
upload="$drive/files/upload/$(jq -er .upload_id <<<"$pending")"
while read -r sha; do
  volume_api -X PUT --data-binary "@$blocks/$sha" "$upload/blocks/$sha"
done < <(jq -r '.missing[]' <<<"$pending")
volume_api -X POST "$upload/commit" | jq -e '.outcome=="fast"'
test "$(volume_api -H 'Range: bytes=-3' "$drive/files/content?path=/project/data.bin")" = end
volume_api "$drive/files/usage?path=/project" | jq -e '.bytes==1048579 and .files==2'
```

Each plan accepts up to 1 GiB across 10,000 paths with a 2 MiB JSON body limit. Use lowercase SHA-256, 1 MiB raw blocks and a final block of at most 1 MiB. Duplicate hashes within the plan need only one upload. A zero-byte file takes an empty array of blocks.

- The server checks each hash and length on receipt and again before publishing the batch. A missing block returns 409. Complete the missing PUTs and retry. A mismatched block returns 400.
- The API serializes commits and reads per volume. One busy volume does not delay others or the volume list. A repeated commit returns the original commit ID while it remains in history. Direct mount readers can observe individual file changes during a batch. A host crash can interrupt publication.
- To bind a plan to a revision, include its `base_id` from `head_commit_id`. If the head moves, cancel the stale plan and start a new one. Use `GET …/files/upload` to list outstanding uploads and `DELETE …/files/upload/{uploadId}` to cancel.
- Plans expire after one hour. Expired staging data is reclaimed on access. Each volume permits 16 pending plans and up to 2 GiB of reserved block data. The service admits 16 simultaneous binary upload requests, each for up to 30 minutes. A longer upload, or one that sends nothing for 120 seconds, returns `408 request_timeout`. On 429, wait for `Retry-After` before retrying.

### 4. Mount a workspace and two folders

The API creates missing subdirectories. A read-only mount limits writes through that mount. A client with the service key can still write over the API.

```bash
box=$(volume_api --json '{
  "ttl_seconds": 300,
  "volumes": {
    "/workspace": {"volume":"demo-work","share":"private"},
    "/drives/project": {"volume":"demo-files","share":"node","subdir":"/project","read_only":true},
    "/drives/me": {"volume":"demo-files","share":"node","subdir":"/users/alex"}
  }
}' "$origin/v1/sandboxes")
sid=$(jq -er .id <<<"$box")
sandbox="$origin/v1/sandboxes/$sid"
volume_api "$sandbox/volumes" | jq .mounts
volume_api "$drive/mounts" | jq .mounts
volume_api --json '{"cmd":["cat","/drives/me/note.txt"]}' "$sandbox/exec" \
  | jq -e '.result.exit_code==0 and .result.stdout=="second"'
volume_api -X DELETE "$sandbox" | jq .state
sid=
```

Each sandbox can mount up to 32 targets. Docker needs support for `volume-subpath` to mount a single folder. Mount paths are absolute. File operations refuse traversal through symbolic links. The guest executable path `/.sandport` and its descendants are reserved.

### 5. Restore only the disposable drive and clean up

Restoring replaces the whole live tree. In this example the batch files disappear and the original note returns. An attached volume returns 409 on restore or deletion, even when its sandbox is stopped. While a restore or deletion runs, creating a sandbox with that volume or mounting it returns `409 volume_busy`. Deleting a volume removes its local history and staged uploads. The name is free when the request returns 204. If a leftover process still writes to the volume, or [guests ran as another user](#guests-that-run-as-another-user), Sandport removes the rest in the background.

```bash
volume_api "$drive/commits?limit=5" | jq '.commits[] | {id,created_at,kind}'
volume_api --json "$(jq -n --arg to "$rev" '{to:$to}')" "$drive/restore" | jq .kind
test "$(volume_api "$file")" = first
volume_api -X DELETE "$drive"
volume_api -X DELETE "$volumes/demo-work"
trap - EXIT
finish_demo
```

## Live mounts on a dedicated host

`--live-mounts` is opt-in. It requires a dedicated Linux Docker host, shared mount propagation and host mount privileges for Sandport. Enable the flag before creating a sandbox and keep it enabled across restarts while the data directory contains any live-mount sandboxes. The `/drives` root is read-only. Attachments can be changed at direct children such as `/drives/project`. Other create-time targets such as `/workspace` remain fixed. Attach while the sandbox is running. Close open file handles before detaching. If the mount is busy, the API returns 409. `GET /v1/volumes/{name}/mounts` lists attachments and marks stopped or archived ones as `parked`. If a mounted folder no longer exists when Sandport restarts, the server still starts and reports that attachment as `failed`.

For a separate test, repeat steps 1–3 with `--live-mounts` on the server command. Run this block in place of step 4, then run step 5. The mount path occupies one URL segment, so encode each slash as `%2F`.

```bash
sid=$(volume_api --json '{"ttl_seconds":300}' "$origin/v1/sandboxes" | jq -er .id)
sandbox="$origin/v1/sandboxes/$sid"
mount="$sandbox/volumes/%2Fdrives%2Fproject"
volume_api --json '{"volume":"demo-files","share":"node","subdir":"/project","read_only":true}' "$mount"
volume_api "$mount" | jq .
volume_api -X DELETE "$mount"
volume_api -X DELETE "$sandbox" | jq .state
sid=
```

## History, storage and recovery

- Sandport keeps the 32 newest local commits, including creation until it ages out. API writes capture a snapshot of the live tree. Changes through a mount are visible immediately and enter history on the next successful API commit. Pause writers before relying on a consistent snapshot. If a guest changes a file while it is copied, the commit returns `409 file_changed`. Retry it. If a guest saves a file while a request fails, its version stays. During a failed move, it can end up under the other name. If a guest has reused the name of a file or folder that a failed request had removed, Sandport puts the original next to it as `.sandport-*`. A crash can leave such a file too. Sandport never deletes them, so check their contents and remove them yourself. Guests should leave `.sandport-*` names alone while a request runs.
- Snapshots reuse unchanged files from previous snapshots. Each commit walks the tree. Use batches for many small files. Special files such as sockets can prevent a snapshot. History requires readable files and has a limit of 200,000 entries and 64 MiB of path names. Restores use local file copies and do not preserve guest ownership.
- `GET /v1/volumes/{name}` reports live logical bytes, regular-file count and the latest API commit. Use `GET …/usage` for current totals or `GET …/files/usage?path=/project` for one folder. Check `too_large` or `complete` before treating a capped scan as exact.
- `--volume-quota` is a byte limit per volume for API writes. The default is zero, which disables it. A write over the limit returns 403 with `quota_exceeded`. Guest writes, history, staging and filesystem overhead also use host space. Use filesystem quotas and monitor free disk space separately.
- After an upgrade from v1.4.0 or earlier, the first successful commit on each volume reads the whole volume once and compares it with the last snapshot, because older versions could keep an outdated copy of a file. Plan for the time. Files whose stored copy differs are copied again, which can take history space up to the size of the volume.
- v1.4.0 and earlier could record a commit with more than 64 MiB of path names. You can still list and download its files with `at`, but you cannot restore it.
- A retained commit lives on the same host as the data. Keep independent offline backups. Sandport has no multi-host replication, object storage, tag references or automatic branch merges.

### Guests that run as another user

Files in a volume keep the numeric owner of the guest process that wrote them. With Docker, gVisor or Kata, a guest running as root creates root-owned folders. With rootless Podman, a guest with a UID other than 0 creates folders that belong to one of your subordinate UIDs. If Sandport runs as an ordinary user, as in the quick start, it cannot empty those folders itself.

After a volume deletion or a restore, Sandport then finishes in the background:

- `DELETE /v1/volumes/{name}` returns 204 once the name is free. The files can stay on disk for a while in a `.tmp*` folder. The same applies to a restore, and to the workspace of a deleted Podman sandbox.
- A short-lived helper container empties that one folder. It runs only the Sandport executable, as root with the capabilities `DAC_OVERRIDE` and `FOWNER`. It has no network and a read-only root file system.
- At most two folders are cleaned at once. A helper stops after five minutes, and a larger folder continues in its next turn.
- The helper uses the image from `--image`, `alpine:3.22` by default, but starts nothing from it. Sandport never pulls it. Keep this image loaded even if all your sandboxes use other templates.

If the helper cannot run, Sandport logs `cleanup_failed` with the folder and the reason, and keeps the files. It tries again after two minutes, then less often, up to about once an hour. A restart tries at once. This includes folders left by v1.5.0 and earlier, which had no helper: they returned 500 for the deletion and kept the files.

If the helper can never run on your host, stop Sandport and delete the leftovers as root. The command matches only Sandport's own staging folders, never files inside a volume or a workspace. Check the list it prints before you run it again with `-exec rm -rf -- {} +` in place of `-print`.

```bash
sudo find /var/lib/sandport/volumes -mindepth 1 -maxdepth 2 -name '.tmp*' -prune -print
sudo find /var/lib/sandport/boxes -mindepth 1 -maxdepth 1 -name '.tmp*' -prune -print
```

Reading and editing such files through the API still has limits. Edits inside those folders return 403, and files that Sandport cannot read stop every API commit on that volume. To avoid this, choose one of these setups before you create volumes:

- Run Sandport as root, with a data directory owned by root.
- Run guests as the user that runs Sandport. Set `USER` in the sandbox image to that numeric UID.

See the [route checklist](compatibility.csv) for the API subset.
