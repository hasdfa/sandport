# Operate Sandport v1.0.0

Use a dedicated Linux host for trusted projects. Run one Sandport process per data directory and database. **Keep the API private.** Anyone with `SANDPORT_KEY` can run commands, read files and control all managed sandboxes. Sandport provides a [subset of the Platinum API](compatibility.csv). It offers no hostile-tenant isolation guarantee, microVMs or durable RAM snapshots.

## Choose one backend

The service selects `--backend` at startup. Each backend needs its own data directory. Use Docker for Kortix. Local mode is for offline development.

| Backend | Status | Requirements and network | Named volumes | Private previews | Template builds |
| --- | --- | --- | --- | --- | --- |
| `docker` | Supported | Local Docker Engine and CLI. Internal bridge by default | Whole volumes, subfolders and optional live mounts | Yes | Opt in |
| `local` | Supported | Linux 5.11+, non-root user, unprivileged user namespaces, merged `/usr` and devpts. Offline | No | No | No |
| `gvisor` | Experimental | Local Docker with the `runsc` runtime. Internal bridge by default | Whole volumes and subfolders | Yes | Opt in |
| `podman` | Experimental | Local rootless Podman with an init helper and delegated cgroup v2 CPU, memory and PID controllers. Offline by default | Whole volumes only | No | Opt in |
| `docker-remote` | Experimental | Docker CLI, SSH and a trusted remote Linux Docker daemon. Internal bridge on that host by default | No | No | No |

Validate experimental backends on the intended host before relying on them. Sandport never falls back to another backend.

- Container backends bind the executable read-only at `/.sandport`. Use the static Linux release at a stable absolute path. Preload the image on the selected engine. The default `alpine:3.22` template runs an idle process. A different `--template` name uses the configured image's entrypoint.
- For Docker and gVisor use the default Docker context or an explicit Unix socket in `DOCKER_HOST`. In gVisor mode, Sandport checks that Docker's `runsc` runtime points to an executable named `runsc` and verifies the container runtime before starting it.
- For remote Docker, supply `--docker-context NAME` with a trusted `ssh://user@host` endpoint and working noninteractive SSH host verification. Install the same binary at the identical absolute path on both hosts. Start with an empty directory. Sandport records the endpoint and daemon identity and refuses a mismatch on restart.
- Local mode creates fresh namespaces per invocation and exposes selected host binaries and libraries read-only. Only `/workspace` persists. Local commands have no cgroup limits.
- Containers default to 2 CPUs, 4 GiB RAM and 512 processes. They support application logs and pause. A pause consumes memory and can be lost when the runtime stops. Process handles, terminals and their output buffers are temporary.

## Start and monitor

Run as the owner of a private persistent directory with mode `0700`. Put the verified binary on the service's PATH. Inject a stable random `SANDPORT_KEY` of at least 24 characters through the service environment. Leave `SANDPORT_DATABASE_URL` unset for SQLite. This example uses the default loopback listener.

```bash
docker image inspect alpine:3.22 --format '{{.Id}}' &&
sandport serve --backend docker --data /var/lib/sandport
```

For private network access set `--listen` and an absolute HTTPS `--origin` without a path. Terminate TLS at a trusted proxy or use `--tls-cert` and `--tls-key`. Protect service logs, preview tokens and signed upload URLs. Keep previews on an origin without privileged browser cookies.

In an operator shell with the same key, set `SANDPORT_URL` to the service origin. The CLI accepts HTTPS and loopback HTTP. Check the backend, database, reservations and sandbox states.

```bash
export SANDPORT_URL=http://127.0.0.1:8787
curl -fsS "$SANDPORT_URL/healthz" &&
sandport doctor &&
sandport list --limit 200 --offset 0
```

Health reports the selected backend even if the image is unavailable. Use the [workspace check](examples/quickstart.sh) with the default template to verify execution and files. For Kortix, also check the agent's `/kortix/health` for `runtimeReady`.

| Symptom | Check |
| --- | --- |
| Startup refuses data | Check ownership, mode, competing writers, original backend, database and daemon. Keep `--live-mounts` enabled while any sandbox requires it. Preserve identity files. |
| 409 capacity | Check `sandport doctor`. The default limit is 64 sandboxes. Stopped and archived entries count toward admission limits, including `--max-cpu` and `--max-memory-mb`. |
| 503 during creation | Check namespaces or the selected runtime, cached image, bind paths and bridge capacity. `--disk-quota-gb` requires Docker overlay2 on XFS with project quotas. Without it, disk requests are metadata. |
| 502 preview or failed command | Use `sandport inspect "$SID"`, `sandport metrics "$SID"` and, for containers, `sandport logs "$SID" --tail 100`. Check the guest listens on its container interface. Missing counters appear as null. |

Internal bridges can reach host services. Filter host access, private networks and cloud metadata before enabling `--internet`. Podman uses pasta for egress. Enable `--builds` only for trusted inputs. Builds use the builder's own network and isolation settings, including under gVisor. Monitor disk space independently. [Volume quotas](volumes.md) cover API writes and exclude guest writes, staging and history.

## Back up and restore offline

Suspend clients, builds and all writers. Stop running and paused sandboxes through the API, then stop Sandport with SIGTERM and wait for exit. Stopping Sandport alone leaves containers running and suspends the idle and expiration sweeps. Keep the original `SANDPORT_DATABASE_URL` available for PostgreSQL backup.

Choose a new archive outside the data directory. Rehearse restoration to a fresh, empty destination with a writable parent. Keep this rehearsal copy offline.

```bash
sandport backup ./snapshot.tar --data /var/lib/sandport &&
sandport verify-backup ./snapshot.tar &&
sandport restore ./snapshot.tar --data ./restore-drill
```

Store the unencrypted archive privately off-host. It includes portable SQLite metadata, workspaces under the data directory, volume contents and history, and template records. It can contain secrets. Verification detects corruption. Restore only trusted archives. Symlinks and special files block backup. Review numeric ownership after a non-root restore.

**Container images, writable layers and live mounts are excluded.** Keep independent copies of images and durable guest data. After host loss, reload images and provision replacement containers on restored volumes. Never run two copies against the same resources.

## Migrate metadata to PostgreSQL

Back up first. Keep the same backend and persistent data path. Set `SANDPORT_DATABASE_URL` through the service environment to a dedicated empty PostgreSQL database with permission to create tables in `public`. Use a direct session for the exclusive advisory lock. TLS and hostname verification are required unless explicitly disabled with `sslmode=disable` for a trusted isolated connection.

On startup Sandport imports SQLite rows transactionally and pairs the directory with the database. Confirm `sandport doctor` reports `postgres`. A lost session stops the server. Repair connectivity before restarting. The original SQLite copy becomes stale. To return to SQLite, restore a current offline archive and unset the URL. To restore into PostgreSQL, supply a fresh empty database.

## Upgrade v0.6.0 to v1.0.0

1. Retain the old binary and configuration. Stage the verified new binary separately. Check the Docker endpoint rules above. Keep the backend, database, key and absolute paths unchanged. Schedule database migration separately.
2. Block client traffic and finish writes. Use the staged v1 CLI against the running v0.6.0 API. Record active IDs and follow `has_more` by increasing the list offset. A paused sandbox reports `stopped` with `memory_saved` true. Set `SID` to each running or paused ID in turn.

   ```bash
   ./sandport-1.0.0 list --limit 200 --offset 0
   ./sandport-1.0.0 stop "$SID" &&
   ./sandport-1.0.0 inspect "$SID"
   ```

   Confirm `state` is `stopped` and `memory_saved` is false. **Stop Docker sandboxes through the API before replacing the binary.** Running containers retain the old helper mount. A full stop and start refreshes it. Leave Docker Engine available.
3. Stop Sandport and wait for exit. Make and verify a pre-upgrade backup with the retained v0.6.0 binary.

   ```bash
   ./sandport-0.6.0 --data /var/lib/sandport --backup ./before-v1.tar &&
   ./sandport-0.6.0 --verify-backup ./before-v1.tar
   ```

4. Replace the executable atomically at the original path and restart Sandport with the existing settings. Check `sandport --version` and `sandport doctor`. Use `sandport start "$SID"` for one previously active sandbox. Verify a command, a known workspace file and any required agent before starting the rest and reopening traffic.

## Roll back

Suspend writes again, stop the sandboxes through the API and stop Sandport. Preserve the v1 data separately. Account for any active host mounts before moving a data tree. Restore the original executable and configuration. Use **v0.6.0** to restore its own pre-upgrade archive to the original, now empty or absent data path.

```bash
./sandport-0.6.0 --verify-backup ./before-v1.tar &&
./sandport-0.6.0 --data /var/lib/sandport --restore ./before-v1.tar
```

Select SQLite or a fresh PostgreSQL database as described above. Restart v0.6.0, check the inventory and verify a restored file before resuming clients. The archive restores data to backup time. Reconcile later writes and any containers created, changed or deleted after the backup separately.
