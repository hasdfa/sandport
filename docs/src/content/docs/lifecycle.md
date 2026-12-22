---
title: Sandbox lifecycle
description: Start, stop, pause, archive and delete sandboxes, and configure idle timeouts and expiration.
---

Send an action with `POST /v1/sandboxes/{id}/{action}`. Sandport tracks up to 64 sandboxes by default, including stopped and archived ones. Host capacity and Docker bridge pools can reduce that limit.

## Stop, start and restart

| Action | Effect |
| --- | --- |
| `stop` | Ends active commands and preserves files. A normal stop reports `memory_saved: false`. |
| `start` | Boots the sandbox from disk. |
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

Send `DELETE /v1/sandboxes/{id}` to release those reservations and remove the sandbox and its writable files. Named volumes remain until you delete them separately. Use [offline backups](/sandport/storage/#verify-a-backup-before-restore) to keep an independent copy of the volume data.
