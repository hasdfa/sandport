# Operate Sandport v1.1.0

Use a dedicated Linux host for trusted projects. Run one Sandport process per data directory and database. **Keep the API private.** Anyone with `SANDPORT_KEY` can run commands, read files and control all managed sandboxes. Sandport provides a [subset of the Platinum API](compatibility.csv). Kata gives each sandbox a guest kernel. Sandport offers no hostile-tenant isolation guarantee or durable RAM snapshots.

## Choose one backend

The service selects `--backend` at startup. Each backend needs its own data directory. Use Docker for the documented Kortix setup and local mode for trusted offline development. Choose gVisor for a userspace kernel without KVM or Kata for a separate Linux guest kernel with KVM. Kata is available in v1.2.0 and later. [Backend setup and verification](https://hasdfa.github.io/sandport/backends/)

| Backend | Status | Requirements and network | Named volumes | Private previews | Template builds |
| --- | --- | --- | --- | --- | --- |
| `docker` | Supported | Local Docker Engine and CLI. Internal bridge by default | Whole volumes, subfolders and optional live mounts | Yes | Opt in |
| `local` | Supported | Linux 5.11+, non-root user, unprivileged user namespaces, merged `/usr` and devpts. Offline | No | No | No |
| `gvisor` | Experimental | Local Docker with the `runsc` userspace kernel. Internal bridge by default | Whole volumes and subfolders | Yes | Opt in |
| `kata` | Experimental, ARM64 unverified | Local Docker, Kata Containers with QEMU and KVM. Internal bridge by default | Whole volumes and subfolders | Yes | No |
| `podman` | Experimental | Local rootless Podman with an init helper and delegated cgroup v2 CPU, memory and PID controllers. Offline by default | Whole volumes only | No | Opt in |
| `docker-remote` | Experimental | Docker CLI, SSH and a trusted remote Linux Docker daemon. Internal bridge on that host by default | No | No | No |

Validate experimental backends on the intended host before relying on them. Keep `runsc` and `io.containerd.kata.v2` mapped to their original implementations while sandboxes exist. Restart Sandport after changing Docker runtime configuration. Docker resolves the stored runtime name again when a container starts.

- Container backends bind the executable read-only at `/.sandport`. Use a static Linux executable at a stable absolute path. Preload the image on the selected engine. The default `alpine:3.22` template runs an idle process. A different `--template` name uses the configured image's entrypoint.
- For Docker, gVisor and Kata, use the default Docker context or an explicit Unix socket in `DOCKER_HOST`. In gVisor mode, Sandport checks that Docker's `runsc` runtime points to an executable named `runsc` and verifies the container runtime before starting it. Keep the release’s `gvisor-bin` sidecars beside the executable.
- Kata uses Docker’s fully qualified `io.containerd.kata.v2` runtime. Install the `kata-go-static` package for Kata Containers 4.5.0 with QEMU and make `containerd-shim-kata-v2` available on containerd’s `PATH`. Sandport refuses a Docker runtime entry for `io.containerd.kata.v2` unless Docker reports that it points to the Kata shim. Docker 28 and 29 omit the configured shim type from `docker info`, so use the shim on containerd’s `PATH` without an override on those versions. It boots the preloaded template image at startup and checks that the guest kernel release differs from the host’s. It also checks the runtime before starting each sandbox. Kata refuses `--live-mounts`, `--warm-pool`, `--disk-quota-gb` and `--builds`. Docker builds would execute outside the guest VM. gVisor and Kata use the Docker CLI for sandbox operations. Live mounts, warm pools and custom subnet pools require `--backend docker`. [Docker runtime configuration](https://docs.docker.com/engine/daemon/alternative-runtimes/)
- With `--internet` on gVisor or Kata, repeat `--sandbox-dns IP` to set the upstream IPv4 nameservers used by new online guests. The default exposes the host’s non-loopback IPv4 nameserver addresses in the guest’s writable `/etc/resolv.conf`. Each new sandbox gets a private copy. Sandport uses its configured or detected resolvers to initialize each copy. Sandport falls back to `/run/systemd/resolve/resolv.conf` when `/etc/resolv.conf` has no usable addresses. It copies nameservers only. The guest must be able to reach them under the host’s egress policy. If no resolver is configured or detected, provisioning an online sandbox fails. Offline sandboxes remain available.
- For remote Docker, supply `--docker-context NAME` with a trusted `ssh://user@host` endpoint and working noninteractive SSH host verification. Install the same binary at the identical absolute path on both hosts. Start with an empty directory. Sandport records the endpoint and daemon identity and refuses a mismatch on restart.
- Local mode creates fresh namespaces per invocation and exposes selected host binaries and libraries read-only. Only `/workspace` persists. Local commands have no cgroup limits.
- Containers default to 2 CPUs and 4 GiB RAM. Sandport passes `--pids-limit=512` to the container engine. Kata does not apply that limit inside the VM. The guest may have its own PID limits. The VM’s memory and CPU bound how much host capacity a runaway process tree can consume. Kata uses CPU and memory for the base VM in addition to the sandbox reservation. The `--max-cpu` and `--max-memory-mb` admission limits do not account for that host overhead. Containers support application logs and pause. A pause consumes memory and can be lost when the runtime stops. Process handles, terminals and their output buffers are temporary.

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

Health reports the selected backend. Kata checks that the configured image can boot in a guest before the server listens. Use the [workspace check](examples/quickstart.sh) with the default template to verify execution and files. For Kortix, also check the agent's `/kortix/health` for `runtimeReady`.

| Symptom | Check |
| --- | --- |
| Startup refuses data | Check ownership, mode, competing writers, original backend, database and daemon. Keep `--live-mounts` enabled while any sandbox requires it. Preserve identity files. |
| 409 capacity | Check `sandport doctor`. The default limit is 64 sandboxes. Stopped and archived entries count toward admission limits, including `--max-cpu` and `--max-memory-mb`. |
| 503 during creation | Check namespaces or the selected runtime, cached image, bind paths and bridge capacity. `--disk-quota-gb` requires Docker overlay2 on XFS with project quotas. Without it, disk requests are metadata. [Runtime startup and DNS errors](https://hasdfa.github.io/sandport/troubleshooting/#gvisor-or-kata-will-not-start) |
| 502 preview or failed command | Use `sandport inspect "$SID"`, `sandport metrics "$SID"` and, for containers, `sandport logs "$SID" --tail 100`. Check the guest listens on its container interface. Missing counters appear as null. |

Internal bridges can reach host services. Filter host access, private networks and cloud metadata before enabling `--internet`. Podman uses pasta for egress. Enable `--builds` only for trusted inputs. Builds use the builder's own network and isolation settings, including under gVisor. Monitor disk space independently. [Volume quotas](volumes.md) cover API writes and exclude guest writes, staging and history.

## Tune local Docker

The Docker backend reuses connections to the local Engine Unix socket. It keeps one guest channel per active sandbox for commands and non-streaming file operations. Overlapping requests can open independent channels. Maintenance retires idle channels after 30 seconds. Keep the Docker CLI installed for terminals, background processes, file watches, builds and compatibility with older helpers. Set `SANDPORT_DOCKER_CLI=1` to use the previous CLI transport. The two options below require the Engine API.

- **Bridge capacity.** Each sandbox needs its own network, even when stopped. If creation returns `503 network_capacity`, delete unneeded sandboxes or set `--docker-subnet` to an unused, dedicated private IPv4 range with a prefix between `/16` and `/28`. Sandport allocates one `/29` per bridge, so a `/24` holds up to 32. Check for conflicts with Docker, host routes, VPNs and other networks before assigning a range. This option affects new bridges only.
- **Prewarming.** Set `--warm-pool 1` to keep one unused default sandbox running when capacity permits. The default is zero. Each spare reserves one sandbox, two CPUs, 4096 MiB and a bridge. It runs the configured image with the idle helper. This requires the `default` template name and excludes `--live-mounts`. Requests with custom resource sizes, environment variables, mounts, templates or different networking provision normally. Sandport may discard a spare to make room. Use an immutable image reference or restart the service after changing an image tag.

`GET /v1/diagnostics` includes the pool target and ready count. Reservations include spares. User inventories exclude them. A claimed sandbox is never reused. Sandport deletes unused spares on graceful shutdown and reconciles leftovers on the next startup.

Docker events refresh sandbox state. While connected, reads can reuse an inspection for up to two seconds. Lifecycle changes and private previews check Docker directly. A separate maintenance pass reconciles state every ten seconds. The first running metrics request waits for a sample. While a sandbox has been queried within the past 15 seconds, a background collector refreshes it roughly every three seconds. Check `ts` for the sample time. Samples expire after ten seconds or a sandbox state change.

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

## Upgrade to v1.1.0

Schedule a maintenance window. The examples below assume the previous server is v1.0.0. For a v0.6.0 server, follow the same sequence using the legacy backup commands below.

1. Keep the old binary and configuration. [Verify the new server archive](../README.md#1-download-and-verify) and stage the executable separately as `./sandport-1.1.0`. Keep the backend, database, service key, image and absolute paths unchanged. Schedule any database migration separately.
2. Block client traffic, stop the optional dashboard and finish writes. Use the staged CLI against the running server. Record active IDs and follow `has_more` by increasing the list offset. A paused sandbox reports `stopped` with `memory_saved` true. Set `SID` to each running or paused ID in turn.

   ```bash
   ./sandport-1.1.0 list --limit 200 --offset 0
   ./sandport-1.1.0 stop "$SID" &&
   ./sandport-1.1.0 inspect "$SID"
   ```

   Confirm `state` is `stopped` and `memory_saved` is false. **Stop Docker sandboxes through the API before replacing the binary.** Running containers retain the old helper mount. A full stop and start refreshes it. Leave Docker Engine available.
3. Stop Sandport and wait for exit. Make and verify a pre-upgrade backup with the retained binary. Use your actual data directory and an unused archive path. Keep the original PostgreSQL URL set if applicable.

   ```bash
   ./sandport-1.0.0 backup ./before-v1.1.tar --data /var/lib/sandport &&
   ./sandport-1.0.0 verify-backup ./before-v1.1.tar
   ```

   For v0.6.0 use `./sandport-0.6.0 --data /var/lib/sandport --backup ./before-v1.1.tar` followed by `./sandport-0.6.0 --verify-backup ./before-v1.1.tar`.
4. Replace the executable atomically at the original path and restart with the existing settings. For the [GHCR image](../README.md#run-sandport-as-a-docker-image), recreate the controller with the v1.1.0 image, the original directory mount and the same key. Check `sandport --version` and `sandport doctor`. Use `sandport start "$SID"` for one previously active sandbox. Verify a command, a known workspace file and any required agent before starting the rest and reopening traffic.
5. Install the [optional dashboard](../dashboard/README.md#prebuilt-linux-archive) separately. Leave the warm pool and custom subnet disabled until the upgraded service has been verified.

## Roll back

Suspend writes again, stop sandboxes through the API and stop Sandport. Preserve the v1.1.0 data separately. Account for active host mounts before moving a data tree. Restore the original executable and configuration. Use the previous binary to restore its own pre-upgrade archive to the original, now empty or absent data path.

```bash
./sandport-1.0.0 verify-backup ./before-v1.1.tar &&
./sandport-1.0.0 restore ./before-v1.1.tar --data /var/lib/sandport
```

For v0.6.0 verify with `--verify-backup` and restore with `./sandport-0.6.0 --data /var/lib/sandport --restore ./before-v1.1.tar`. Select SQLite or a fresh PostgreSQL database as described above. Restart the previous version, check the inventory and verify a restored file before resuming clients. The archive restores data to backup time. Reconcile later writes and any containers created, changed or deleted after the backup separately.
