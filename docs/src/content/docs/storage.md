---
title: Data and recovery
description: Upgrade safely, choose a database, persist workspaces, reserve Docker capacity and verify offline backups.
---

## Upgrade an existing server

:::caution[Upgrading from an earlier version]
Stop running and paused containers through the API before replacing the binary. A running container can retain the old helper. Stop the service, then create and verify an offline backup with the old executable. Keep the executable and backup for rollback. Follow the [upgrade and rollback procedure](/sandport/operations/#upgrade-to-v151).
:::

If you’re upgrading from Rust v0.3.0, stop all writers and back up your data before the first start. Keep the same backend and absolute paths for the data directory and executable so existing Docker bindings still work. Sandport imports valid JSON sandbox records once. Check the startup log for skipped records. Run one server per private data directory.

## Choose SQLite or PostgreSQL

Leave `SANDPORT_DATABASE_URL` unset or set it to `sqlite` to use embedded SQLite.

To switch to PostgreSQL, stop Sandport, back up your data and create an empty dedicated database. Supply its URL in the service environment. A direct session is required for the exclusive database lock.

```bash
export SANDPORT_DATABASE_URL="${SANDPORT_POSTGRES_URL:?Set a dedicated PostgreSQL URL}"
./sandport --backend docker --data ./sandport-data-docker
```

Use a secret manager to provide a URL such as `postgresql://sandport@db.example.org/sandport?sslmode=require`. TLS with host verification is the default.

Sandport imports sandbox records in one transaction. A lost session stops the service. After migration, the original directory needs its paired database. To switch back to SQLite, restore a current backup and unset `SANDPORT_DATABASE_URL`.

## Keep a workspace across replacements

Open a private workspace with `PUT /v1/volumes/session-a` and `{"type":"block"}`. Include `{"volumes":{"/workspace":{"volume":"session-a"}}}` when creating the first sandbox and each replacement.

A block workspace is a single-writer directory on the Docker host. Before creating a replacement, delete the sandbox that currently holds the volume to release its claim. Stopped sandboxes keep their claims.

For shared drives, use `{"type":"sharedfs"}` and set `"share":"node"` on the mount. Add `subdir` to expose a single folder. The optional `--live-mounts` mode requires host mount privileges, Docker mount propagation and direct children of a read-only `/drives`. Use fixed mounts elsewhere.

Sandport keeps 32 local revisions. Guest writes enter history on the next API commit. Use the [volume walkthrough](/sandport/volumes/) to test conditional writes, block uploads, usage, mounts and revision restore.

## Set limits and check capacity

Use `--max-sandboxes`, `--max-cpu` and `--max-memory-mb` for reservations. The authenticated `GET /v1/diagnostics` shows limits, reservations and state counts. Lifecycle operations on different sandboxes can run concurrently.

| Flag | Enforcement |
| --- | --- |
| `--disk-quota-gb` | Requires Docker overlay2 with XFS project quotas. Unsupported drivers return 503. With this flag unset, disk sizes are metadata only. |
| `--volume-quota` | Limits live bytes per volume for API writes. Direct guest writes and revision storage require separate filesystem quotas. |

`--disk-quota-gb` limits only a sandbox's writable layer. It does not cover:

- data in anonymous volumes, which Docker creates for each `VOLUME` in the image
- the `/etc/hosts`, `/etc/hostname` and `/etc/resolv.conf` files that Docker keeps on the host for each container
- the writable `/etc/resolv.conf` that Sandport keeps in its data directory for each online gVisor or Kata sandbox

A sandbox can fill the host's disk through any of them. Kata does not support the flag at all. Put Docker's storage and the Sandport data directory under filesystem quotas, and monitor free space.

## Reserve Docker capacity

Both settings need a local Docker Engine. The warm pool works only with `--backend docker`. The custom bridge subnet also works with gVisor and Kata.

### Keep a spare sandbox running

Set `--warm-pool 1` to keep one spare sandbox running. The pool is off by default. Each spare reserves one sandbox slot, two CPUs, 4096 MiB of memory and a bridge. Sandport assigns each spare only once. Check `warm_pool.target` and `warm_pool.ready` in diagnostics. Reservations include spares.

Use the `default` template with live mounts disabled. Requests with custom sizes, environment variables, mounts, other templates or different networking start a fresh sandbox.

### Allocate bridge addresses

If creation returns `503 network_capacity`, delete unused sandboxes or set `--docker-subnet` to an unused private IPv4 range with a prefix from `/16` to `/28`. Each new sandbox gets a `/29` bridge. Check the [Docker configuration guide](/sandport/operations/#tune-local-docker) before reserving a range.

## Verify a backup before restore

Stop all writers, including the Docker sandboxes, then stop Sandport. Keep the database URL available during a PostgreSQL backup. Choose a new archive outside the data directory and an empty restore destination with a writable parent.

```bash
./sandport backup ./snapshot.tar --data ./sandport-data-docker &&
./sandport verify-backup ./snapshot.tar &&
./sandport restore ./snapshot.tar --data ./restored
```

The verified tar contains portable SQLite metadata, local workspaces, volumes, history and template records. It accepts regular files and directories only.

:::caution[Protect the unencrypted archive]
Restore only trusted copies. Stop and start actions preserve the writable layer, but a backup excludes Docker images, writable layers and live mounts. Keep independent copies of images and durable guest data.
:::

Keep the original absolute paths for existing Docker bindings. Avoid running two copies against the same containers.
