---
title: Sandbox lifecycle
description: Start, stop, pause, archive and delete sandboxes, and configure idle timeouts and expiration.
---

Send an action with `POST /v1/sandboxes/{id}/{action}`. Sandport tracks up to 64 sandboxes by default, including stopped and archived ones. Host capacity and Docker bridge pools can reduce that limit.

## Stop, start and restart

| Action | Effect |
| --- | --- |
| `stop` | Ends active commands and preserves files. A normal stop reports `memory_saved: false`. |
| `start` | Starts the sandbox from disk. Container backends reuse the existing container. |
| `restart` | Stops the sandbox and starts it again. |

Use the [restart example](/sandport/examples/#keep-a-file-across-a-restart) to check what survives. The sandbox ID and files stay the same. A shell you opened earlier has exited, so reconnect the terminal and start any background commands you still need.

## Pause and resume

On Docker, `pause` freezes the container in host memory and reports `stopped` with `memory_saved: true`. Use `resume` to continue. Losing the daemon or host loses the paused state.

## Idle timeout and expiration

- `auto_stop_minutes` defaults to 60 for ephemeral sandboxes and 0 (disabled) for persistent ones.
- Set `ttl_seconds` to 60–86,400 for automatic deletion, even when the sandbox is stopped.

For example, set `auto_stop_minutes` to `10` and `ttl_seconds` to `3600` for a one-hour test. After ten minutes of inactivity the sandbox stops. You can start it again with its files intact. The original one-hour deadline still applies, even if you keep working. Save anything you need on a [named volume](/sandport/dashboard/#keep-files-across-sandboxes) before the deadline.

:::caution
Stopping Sandport suspends these checks and leaves Docker workloads running.
:::

## Archive and delete

Use `archive` to stop a sandbox and mark it as archived. You can still start it by ID. Stopped and archived sandboxes keep their capacity reservations and private volume attachments.

Send `DELETE /v1/sandboxes/{id}` to release those reservations and remove the sandbox, its writable layer and anonymous Docker volumes. Sandport-managed named volumes remain until you delete them separately. Use [offline backups](/sandport/storage/#verify-a-backup-before-restore) to keep an independent copy of named volume data.

## Replace a sandbox to apply a new profile

Sandport sets the profile at container creation. Existing containers keep their profile after a server upgrade, a change to `--allow-setuid` or a container restart.

1. Pause application writes. Record the template and creation settings. Use `GET /v1/sandboxes/{id}/volumes` to record volume names, mount paths, sharing modes, subdirectories and read-only settings.
2. With `SID` set to the old sandbox ID, run `docker inspect --type container --format '{{json .Mounts}}' "sandport-$SID"` on the Docker daemon that owns it. Check any `volume` mount absent from the Sandport API list. Dockerfile `VOLUME` mounts can create anonymous volumes. Copy their data out through the sandbox, for example with `GET /v1/sandboxes/{id}/files?path=/image-data/marker`. **Deleting the sandbox destroys those anonymous volumes.**
3. Export files you need from the writable layer, including any `/workspace` files stored there. The offline backup excludes this layer and anonymous Docker volumes. Back up the named volumes and start Sandport with the intended version and settings. [Backup procedure](/sandport/storage/#verify-a-backup-before-restore)
4. Send `DELETE /v1/sandboxes/{id}` and wait for success. This releases the sandbox's volume claims. Stopped and archived sandboxes still hold private volumes.
5. Send `POST /v1/sandboxes` with the desired template and the same named volume mounts. For example, attach an existing private workspace with `{"volumes":{"/workspace":{"volume":"session-a","share":"private"}}}`. Restore exported files, check the volume contents, and use the new sandbox ID in clients. [Volume mount walkthrough](/sandport/volumes/)
