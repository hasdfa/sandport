# Operate Sandport v1.5.1

Use a dedicated Linux host. Run one Sandport process per data directory and database. **Keep the API private.** Anyone with `SANDPORT_KEY` can run commands, read files and control all managed sandboxes. Sandport provides a [subset of the Platinum API](compatibility.csv). Kata gives each sandbox a guest kernel. For untrusted code, follow the [isolation guide](https://hasdfa.github.io/sandport/isolation/) and its limits. Sandport has no durable RAM snapshots.

## Choose one backend

The service selects `--backend` at startup. Each backend needs its own data directory. Use Docker for the documented Kortix setup and local mode for trusted offline development. Choose gVisor for a userspace kernel without KVM or Kata for a separate Linux guest kernel with KVM. Kata is available in v1.2.0 and later. [Backend setup and verification](https://hasdfa.github.io/sandport/backends/)

Every backend requires Linux 5.6 or later on the host that runs Sandport, because Sandport deletes guest files through the `openat2` system call. A seccomp filter around Sandport must allow that call. Sandport checks it at startup and refuses to run without it. Local mode and live mounts need a newer kernel, as listed below.

| Backend | Status | Requirements and network | Named volumes | Private previews | Template builds |
| --- | --- | --- | --- | --- | --- |
| `docker` | Supported | Local Docker Engine and CLI. Internal bridge by default | Whole volumes, subfolders and optional live mounts | Yes | Opt in |
| `local` | Supported | Linux 5.11+, non-root user, unprivileged user namespaces, merged `/usr` and devpts. Offline | No | No | No |
| `gvisor` | Experimental | Local Docker with the `runsc` userspace kernel. Internal bridge by default | Whole volumes and subfolders | Yes | Opt in |
| `kata` | Experimental, ARM64 unverified | Local Docker, Kata Containers with QEMU and KVM. Internal bridge by default | Whole volumes and subfolders | Yes | Opt in |
| `podman` | Experimental | Local rootless Podman with an init helper and delegated cgroup v2 CPU, memory and PID controllers. Offline by default | Whole volumes only | No | Opt in |
| `docker-remote` | Experimental | Docker CLI, SSH and a trusted remote Linux Docker daemon. Internal bridge on that host by default | No | No | No |

Validate experimental backends on the intended host before relying on them. Keep `runsc` and `io.containerd.kata.v2` mapped to their original implementations while sandboxes exist. Restart Sandport after changing Docker runtime configuration. Docker resolves the stored runtime name again when a container starts.

- Container backends bind the executable read-only at `/.sandport`. Use a static Linux executable at a stable absolute path. Preload the image on the selected engine. The default `alpine:3.22` template runs an idle process. A different `--template` name uses the configured image's entrypoint.
- For Docker, gVisor and Kata, use the default Docker context or an explicit Unix socket in `DOCKER_HOST`. In gVisor mode, Sandport checks that Docker's `runsc` runtime points to an executable named `runsc` and verifies the container runtime before starting it. Keep the release’s `gvisor-bin` sidecars beside the executable.
- Kata uses Docker’s fully qualified `io.containerd.kata.v2` runtime. Install the `kata-go-static` package for Kata Containers 4.5.0 with QEMU and make `containerd-shim-kata-v2` available on containerd’s `PATH`. Sandport refuses a Docker runtime entry for `io.containerd.kata.v2` unless Docker reports that it points to the Kata shim. Docker 28 and 29 omit the configured shim type from `docker info`, so use the shim on containerd’s `PATH` without an override on those versions. It boots the preloaded template image at startup and checks that the guest kernel release differs from the host’s. It also checks the runtime before starting each sandbox. Kata refuses `--live-mounts`, `--warm-pool` and `--disk-quota-gb`. gVisor and Kata use the Docker CLI for sandbox operations and the local Engine API for custom subnet pools. Live mounts and warm pools require `--backend docker`. [Docker runtime configuration](https://docs.docker.com/engine/daemon/alternative-runtimes/)
- With `--internet` on gVisor or Kata, repeat `--sandbox-dns IP` to set the upstream IPv4 nameservers used by new online guests. The default exposes the host’s non-loopback IPv4 nameserver addresses in the guest’s writable `/etc/resolv.conf`. Each new sandbox gets a private copy. Sandport uses its configured or detected resolvers to initialize each copy. Sandport falls back to `/run/systemd/resolve/resolv.conf` when `/etc/resolv.conf` has no usable addresses. It copies nameservers only. The guest must be able to reach them under the host’s egress policy. If no resolver is configured or detected, provisioning an online sandbox fails. Offline sandboxes remain available.
- For remote Docker, supply `--docker-context NAME` with a trusted `ssh://user@host` endpoint and working noninteractive SSH host verification. Install the same binary at the identical absolute path on both hosts. Start with an empty directory. Sandport records the endpoint and daemon identity and refuses a mismatch on restart.
- Local mode creates fresh namespaces per invocation and exposes selected host binaries and libraries read-only. Only `/workspace` persists. Local commands have no cgroup limits.
- Containers default to 2 CPUs and 4 GiB RAM. Sandport passes `--pids-limit=512` to the container engine. Kata does not apply that limit inside the VM. The guest may have its own PID limits. The VM’s memory and CPU bound how much host capacity a runaway process tree can consume. Kata uses CPU and memory for the base VM in addition to the sandbox reservation. The `--max-cpu` and `--max-memory-mb` admission limits do not account for that host overhead. Containers support application logs and pause. A pause consumes memory and can be lost when the runtime stops. Process handles, terminals and their output buffers are temporary.

## Sandbox container privileges

In v1.2.0 and later, the built-in `default` template keeps zero capabilities. Preloaded non-default, built and patched templates use the following capability list for root processes. Docker, gVisor and Kata drop all capabilities before adding back this list through the same Sandport profile. Rootless Podman keeps only capabilities in both this list and its configured defaults. Non-root image users start with empty effective and ambient capability sets.

| Capabilities | Purpose |
| --- | --- |
| `CHOWN`, `DAC_OVERRIDE`, `FOWNER`, `FSETID` | Change ownership, work with files across ownership and permission boundaries, and preserve set-ID mode bits. |
| `SETGID`, `SETUID` | Switch groups and users. |
| `KILL` | Signal processes running as other users. |
| `NET_BIND_SERVICE` | Bind ports below 1024 when the kernel requires the capability. |

Omitted capabilities include `NET_RAW` for raw and packet sockets, `MKNOD` for device nodes, `SYS_CHROOT` for changing a process's root directory, `AUDIT_WRITE` for writing to the kernel audit log, and `SETFCAP` and `SETPCAP` for managing file and process capabilities. These operations are outside the privileges Sandport grants to image templates.

No-new-privileges is on by default for both template types, so an executable cannot gain privileges from setuid, setgid or file capabilities. Docker retains its default seccomp and AppArmor profiles where supported. These restrictions reduce attack surface. Docker still shares the host kernel and provides no boundary for hostile tenants.

### Image compatibility

| If the image relies on | Change to make |
| --- | --- |
| `sudo` or another setuid or setgid tool | Do privileged setup during the trusted image build, or run the required setup directly as the image's root user if the available capabilities suffice. |
| `ping` that opens raw sockets | Use an HTTP or TCP check for application reachability. Ping behavior depends on the tool and the kernel's support for unprivileged ping sockets. |
| `HEALTHCHECK` | Sandport disables it in new sandboxes, because the engine does the work of starting each check outside the sandbox's CPU limit. Run the check with `exec`, or from your own service. |
| Very large image metadata, such as long labels | On `--backend docker`, creating a sandbox from an image other than the configured `--image` returns `503 image_unavailable` if the image's inspect data exceeds 256 KiB. Shorten the metadata and rebuild. |
| `chroot` at runtime | Prepare the required filesystem during the image build, or configure the application to use a directory directly if it supports one. |

For an image that must use setuid, an operator can start Sandport with `--allow-setuid`. This omits no-new-privileges for **all new non-default template containers** on that server. A setuid, setgid or file-capability executable can then grant privileges permitted by the runtime, increasing the impact of running untrusted code or a vulnerable helper. The capability list remains in force. The flag is off by default and unavailable through the API. It has no effect if the Docker daemon itself sets `no-new-privileges` by default.

### Replace containers without losing volume data

Existing containers keep their original profile through upgrades and restarts. Pause writers and export required files from the writable layer, including any `/workspace` files stored there. The offline backup excludes this layer and Docker's anonymous volumes. Back up named volumes and start the upgraded server before deleting any old sandboxes. [Offline backup procedure](#back-up-and-restore-offline)

Record the template and creation settings. Use `GET /v1/sandboxes/{id}/volumes` to record Sandport-managed mounts. Then list the container's mounts on the host that owns it, with `SID` set to the old sandbox ID. Set `engine=podman` and run as the Sandport service user for the Podman backend.

```bash
engine=docker
"$engine" inspect --type container --format '{{json .Mounts}}' "sandport-$SID"
```

A Dockerfile `VOLUME` creates an anonymous volume that is missing from the Sandport API and the offline backup. **Sandbox deletion destroys it.** Check the `Destination` of every `volume` mount absent from the API list. The files API returns contents without owners or modes, so archive the whole directory instead. This example uses `/image-data`. Stop the old sandbox through the API first, and repeat the export for each path.

```bash
umask 077
"$engine" run --rm --network none --volumes-from "sandport-$SID:ro" \
  docker.io/library/alpine:3.22 tar -C /image-data -cf - . > image-data.tar
tar -tf image-data.tar
```

Continue only if both commands succeed and the listing contains the files you need. The archive keeps numeric owners, modes and symbolic links. It does not keep extended attributes or ACLs.

Delete the old sandbox with `DELETE /v1/sandboxes/{id}` to release its private volume claims. Sandport-managed named volumes remain. Create a replacement with `POST /v1/sandboxes` using the same volume names, paths, sharing modes, subdirectories and read-only settings.

To restore the archive, stop the replacement through the API and set `NEW_SID` to its ID. **This replaces everything in the new sandbox's `/image-data`.** Start the sandbox through the API afterwards and check the contents before resuming work. Keep the archive until then. [Volume walkthrough](volumes.md)

```bash
"$engine" run --rm -i --network none --volumes-from "sandport-$NEW_SID" \
  docker.io/library/alpine:3.22 \
  sh -ec 'find /image-data -mindepth 1 -delete; tar -C /image-data -xpf -' < image-data.tar
```

## Start and monitor

Run as the owner of a private persistent directory with mode `0700`. If guests run as root and use named volumes, keep the `--image` image loaded, because Sandport [deletes their files with it](volumes.md#guests-that-run-as-another-user). To edit those files through the API, run Sandport as root too. Put the verified binary on the service's PATH. Inject a stable random `SANDPORT_KEY` of at least 24 characters through the service environment. Leave `SANDPORT_DATABASE_URL` unset for SQLite. This example uses the default loopback listener.

```bash
docker image inspect alpine:3.22 --format '{{.Id}}' &&
sandport serve --backend docker --data /var/lib/sandport
```

For private network access set `--listen` and an absolute HTTPS `--origin` without a path. Terminate TLS at a trusted proxy or use `--tls-cert` and `--tls-key`. Protect service logs, preview tokens and signed upload URLs. Keep previews on an origin without privileged browser cookies.

Put a proxy that limits connections in front of any listener that others can reach. Sandport does not cap connections. It closes a connection after 120 seconds without a request, and answers `408 request_timeout` when the body of an API request stops arriving for 120 seconds.

- Limit concurrent connections per client and in total, including open previews, which can stay open for hours.
- Set the proxy's idle timeout for unused upstream connections below 120 seconds. Otherwise it can reuse a connection that Sandport is closing, and that request fails. This is separate from the response timeout, which must cover commands of up to 300 seconds and up to a minute more when requests wait for a free slot.
- Rate-limit `POST /v1/templates/from-build/presign` for each user in your own service. The API has no tenant identity, so its limits of 256 pending upload URLs and four started uploads are shared by everyone.

In an operator shell with the same key, set `SANDPORT_URL` to the service origin. The CLI accepts HTTPS and loopback HTTP. Check the backend, database, reservations and sandbox states.

```bash
export SANDPORT_URL=http://127.0.0.1:8787
curl -fsS "$SANDPORT_URL/healthz" &&
sandport doctor &&
sandport list --limit 200 --offset 0
```

`--guest-memory-mb` (default 1024, minimum 512) bounds the server memory that requests and replies of commands and file operations can hold. One sandbox can use up to 192 MiB of it. On backends other than `docker`, each running command also has a CLI process outside this limit.

Health reports the selected backend. Kata checks that the configured image can boot in a guest before the server listens. Use the [workspace check](examples/quickstart.sh) with the default template to verify execution and files. For Kortix, also check the agent's `/kortix/health` for `runtimeReady`.

| Symptom | Check |
| --- | --- |
| Startup refuses data | Check ownership, mode, competing writers, original backend, database and daemon. Keep `--live-mounts` enabled while any sandbox requires it. Preserve identity files. |
| 409 capacity | Check `sandport doctor`. The default limit is 64 sandboxes. Stopped and archived entries count toward admission limits, including `--max-cpu` and `--max-memory-mb`. |
| 503 during creation | Check namespaces or the selected runtime, cached image, bind paths and bridge capacity. `--disk-quota-gb` requires Docker overlay2 on XFS with project quotas. Without it, disk requests are metadata. [Runtime startup and DNS errors](https://hasdfa.github.io/sandport/troubleshooting/#gvisor-or-kata-will-not-start) |
| Log line `skipped an invalid stored sandbox record` | A database row is corrupt. [Recover the sandbox](#recover-a-skipped-sandbox) |
| Log event `delete_not_recorded` | The database rejected a write during a deletion, for example on a full disk. The deletion continues. If Sandport stops before it finishes, the sandbox returns with its old record. Container backends report `lost` once the container is gone. **Local mode reports the old state even if part of the workspace is already deleted.** Free disk space and delete the sandbox again. |
| Log event `cleanup_failed` | Sandport could not start the helper that deletes files of root guests. The event names the folder and the reason, often a missing `--image` image. The files stay until a later attempt succeeds. [How it works](volumes.md#guests-that-run-as-another-user) |
| 502 preview or failed command | Use `sandport inspect "$SID"`, `sandport metrics "$SID"` and, for containers, `sandport logs "$SID" --tail 100`. Check the guest listens on its container interface. Missing counters appear as null. |

Internal bridges can reach host services unless filtered. Podman uses pasta for egress. With Docker or Podman, enable `--builds` only for trusted inputs: Dockerfiles run on the host kernel with the builder's own network. In v1.3.0 and later, Kata and gVisor [build untrusted Dockerfiles in a disposable guest](https://hasdfa.github.io/sandport/isolation/#build-untrusted-dockerfiles). Monitor disk space independently. [Volume quotas](volumes.md) cover API writes and exclude guest writes, staging and history.

### Recover a skipped sandbox

Sandport starts without a sandbox whose database row is corrupt, logs its ID and keeps the row. The API no longer lists that sandbox. Its container keeps running without idle or expiry limits, and Sandport no longer reserves its CPU, memory or volumes. **Another sandbox can then mount a private volume that this one still writes to.** Local mode has no container, only the workspace.

1. Set `SID` to the logged ID and stop the container on the host that runs it. Use `podman` for the Podman backend.

   ```bash
   docker stop "sandport-$SID"
   ```

2. Check the disk for errors. The same fault can affect other data.
3. To get the sandbox back, stop Sandport and [restore a backup](#back-up-and-restore-offline) made before the corruption. This returns all metadata, workspaces and volumes to the time of the backup.
4. To give the sandbox up, first copy the files you need from the container and from `boxes/$SID` in the data directory. Then remove the container and its network. **This deletes the writable layer and anonymous volumes.** Podman has no network to remove.

   ```bash
   docker rm -v "sandport-$SID" && docker network rm "sandport-$SID"
   ```

   Sandport logs the line at every start until you stop it and delete the row with this `id` from the `sandboxes` table in `sandport.sqlite3`, or from `public.sandport_sandboxes` in PostgreSQL.

If the logged ID is `unknown`, compare the `sandport-sbx_` containers on the host with `sandport list`.

## Tune local Docker

The Docker backend reuses connections to the local Engine Unix socket. It keeps one guest channel per active sandbox for commands and non-streaming file operations. Overlapping requests can open independent channels. Maintenance retires idle channels after 30 seconds. Keep the Docker CLI installed for terminals, background processes, file watches, builds and compatibility with older helpers. Set `SANDPORT_DOCKER_CLI=1` to use the previous CLI transport. The two options below use the Engine API.

- **Bridge capacity.** Each Docker, gVisor or Kata sandbox needs its own network, even when stopped. If creation returns `503 network_capacity`, delete unneeded sandboxes or set `--docker-subnet` to an unused, dedicated private IPv4 range with a prefix between `/16` and `/28`. Sandport allocates one `/29` per bridge, so a `/24` holds up to 32, or 31 with `--require-egress-filter`. Check for conflicts with Docker, host routes, VPNs and other networks before assigning a range. This option affects new bridges only.
- **Prewarming.** Set `--warm-pool 1` to keep one unused default sandbox running when capacity permits. The default is zero. Each spare reserves one sandbox, two CPUs, 4096 MiB and a bridge. It runs the configured image with the idle helper. This requires the `default` template name and excludes `--live-mounts`. Requests with custom resource sizes, environment variables, mounts, templates or different networking provision normally. Sandport may discard a spare to make room. Use an immutable image reference or restart the service after changing an image tag.

`GET /v1/diagnostics` includes the pool target and ready count. Reservations include spares. User inventories exclude them. A claimed sandbox is never reused. Sandport deletes unused spares on graceful shutdown and reconciles leftovers on the next startup.

Docker events refresh sandbox state. While connected, reads can reuse an inspection for up to two seconds. Lifecycle changes and private previews check Docker directly. A separate maintenance pass reconciles state every ten seconds. The first running metrics request waits for a sample. While a sandbox has been queried within the past 15 seconds, a background collector refreshes it roughly every three seconds. Check `ts` for the sample time. Samples expire after ten seconds or a sandbox state change.

### Filter sandbox egress

For local Docker, gVisor and Kata, Sandport's optional host firewall restricts sandbox-initiated connections to the host, peer sandboxes, private networks and cloud metadata while preserving private previews. For untrusted workloads, use this filter with gVisor or Kata. Use the same dedicated `--docker-subnet` for the firewall and server. Add `--require-egress-filter` to verify the filter under the selected runtime before serving. Guarded servers using `--internet` also require explicit `--sandbox-dns` entries. Keep the table installed while sandboxes exist. See the [Docker networking guide](https://hasdfa.github.io/sandport/networking/) for installation, allowlists, boot setup and troubleshooting.

## Back up and restore offline

Suspend clients, builds and all writers. Stop running and paused sandboxes through the API, then stop Sandport with SIGTERM and wait for exit. Stopping Sandport alone leaves containers running and suspends the idle and expiration sweeps. Keep the original `SANDPORT_DATABASE_URL` available for PostgreSQL backup.

Choose a new archive outside the data directory. Rehearse restoration to a fresh, empty destination with a writable parent. Keep this rehearsal copy offline.

```bash
sandport backup ./snapshot.tar --data /var/lib/sandport &&
sandport verify-backup ./snapshot.tar &&
sandport restore ./snapshot.tar --data ./restore-drill
```

Store the unencrypted archive privately off-host. It includes portable SQLite metadata, workspaces under the data directory, volume contents and history, and template records. It leaves out deleted data that still waits for its removal. It can contain secrets. Verification detects corruption. Restore only trusted archives. Symlinks and special files block backup. So does a path of 4096 bytes or more, or more than 256 levels deep, counted from the data directory. Guests can create such paths in volumes. The error names the path. Shorten or remove it and retry. Review numeric ownership after a non-root restore.

**Container images, writable layers and live mounts are excluded.** Keep independent copies of images and durable guest data. After host loss, reload images and provision replacement containers on restored volumes. Never run two copies against the same resources.

## Migrate metadata to PostgreSQL

Back up first. Keep the same backend and persistent data path. Set `SANDPORT_DATABASE_URL` through the service environment to a dedicated empty PostgreSQL database with permission to create tables in `public`. Use a direct session for the exclusive advisory lock. TLS and hostname verification are required unless explicitly disabled with `sslmode=disable` for a trusted isolated connection.

On startup Sandport imports SQLite rows transactionally and pairs the directory with the database. Confirm `sandport doctor` reports `postgres`. A lost session stops the server. Repair connectivity before restarting. The original SQLite copy becomes stale. To return to SQLite, restore a current offline archive and unset the URL. To restore into PostgreSQL, supply a fresh empty database.

## Upgrade to v1.5.1

Schedule a maintenance window. The examples below assume the previous server is v1.5.0. For a v0.6.0 server, follow the same sequence using the legacy backup commands below.

**From v1.5.0, no settings change.** If guests write to volumes as root and Sandport runs as an ordinary user, two things differ:

- **Keep the `--image` image loaded.** Sandport starts a [short-lived helper container](volumes.md#guests-that-run-as-another-user) from it to delete their files. At startup it also deletes what earlier versions left in `.tmp*` folders.
- **Deleting such a volume returns 204 instead of 500.** The files can stay on disk for a while. Watch the log for `cleanup_failed`.

If you upgrade from v1.4.0 or earlier, check the changes that arrived in v1.5.0.

- **Linux 5.6 or later is required on every backend.** Check `uname -r`. Sandport refuses to start, before it touches any data, if the kernel or a seccomp filter blocks `openat2`. Ubuntu 20.04 with its original kernel and RHEL 8 are too old.
- **Connections without a request close after 120 seconds.** Set your proxy's upstream idle timeout below that, or it can send a request into a closing connection. Sandport does not cap connections, so the proxy must. Also limit template upload URLs per user.
- **Guest commands and file transfers have limits.** One sandbox can run 32 at once and use 192 MiB of server memory for them. All sandboxes share `--guest-memory-mb`, 1024 by default. Clients must handle `429` with `Retry-After`, and `502 reply_refused`.
- **Stalled requests end.** A request body that stops for 120 seconds gets `408`. A volume upload can take 30 minutes in total.
- **Volumes need spare disk space and time.** The first successful commit on each volume reads the whole volume and can store changed files again.
- **Image health checks no longer run** in new sandboxes.

If you upgrade from v1.3.0 or earlier, note that the log of a failed Kata or gVisor build now appears in `build_logs`. It can contain anything the Dockerfile prints, including secrets, so check who can read it.

If you upgrade from v1.2.0 or earlier, check the changes that arrived in v1.3.0.

- **gVisor with `--builds` needs a new image.** Submitted Dockerfiles now build in a gVisor guest instead of Docker's builder. [Load the BuildKit image](https://hasdfa.github.io/sandport/isolation/#build-untrusted-dockerfiles) before you restart, or Sandport refuses to start. Each build reserves 2 CPUs and 8 GiB of memory by default, and needs `--internet` to download a base image.
- **Rebuild gVisor templates that contain `ONBUILD`** before you patch them with `from-patch`.
- Other backends need no changes. Docker and Podman builds work as before.

If you upgrade from v1.1.0 or earlier, also check the changes that arrived in v1.2.0.

- **New sandboxes from image templates lose most root privileges.** `sudo`, raw-socket `ping` and `chroot` stop working in them by default. Test your images, or see [image compatibility](#image-compatibility) for alternatives and the `--allow-setuid` flag. Existing sandboxes keep their old profile until you [replace them](#replace-containers-without-losing-volume-data).
- **New online gVisor sandboxes get the host's upstream DNS servers** in place of Docker's resolver. Use `--sandbox-dns` to choose others.
- **With `--docker-subnet`, new bridges get `sp-eg-*` names and have IPv6 disabled.** Existing bridges are unchanged. The egress filter is off until you [install it](https://hasdfa.github.io/sandport/networking/), and its startup check refuses older sandboxes, so replace them first.

1. Keep the old binary and configuration. [Verify the new server archive](../README.md#1-download-and-verify) and stage the executable separately as `./sandport-1.5.1`. Keep the backend, database, service key, image and absolute paths unchanged. Schedule any database migration separately.
2. Block client traffic, stop the optional dashboard and finish writes. Use the staged CLI against the running server. Record active IDs and follow `has_more` by increasing the list offset. A paused sandbox reports `stopped` with `memory_saved` true. Set `SID` to each running or paused ID in turn.

   ```bash
   ./sandport-1.5.1 list --limit 200 --offset 0
   ./sandport-1.5.1 stop "$SID" &&
   ./sandport-1.5.1 inspect "$SID"
   ```

   Confirm `state` is `stopped` and `memory_saved` is false. **Stop Docker sandboxes through the API before replacing the binary.** Running containers retain the old helper mount. A full stop and start refreshes it. Leave Docker Engine available.
3. Stop Sandport and wait for exit. Make and verify a pre-upgrade backup with the retained binary. Use your actual data directory and an unused archive path. Keep the original PostgreSQL URL set if applicable.

   ```bash
   ./sandport-1.5.0 backup ./before-v1.5.1.tar --data /var/lib/sandport &&
   ./sandport-1.5.0 verify-backup ./before-v1.5.1.tar
   ```

   If the v1.5.0 backup stops with `Permission denied`, run the same commands with `./sandport-1.5.1`. It leaves out deleted data that v1.5.0 could not remove. Both versions can restore the archive.

   For v0.6.0 use `./sandport-0.6.0 --data /var/lib/sandport --backup ./before-v1.5.1.tar` followed by `./sandport-0.6.0 --verify-backup ./before-v1.5.1.tar`.
4. Replace the executable atomically at the original path and restart with the existing settings. For the [GHCR image](../README.md#run-sandport-as-a-docker-image), recreate the controller with the v1.5.1 image, the original directory mount and the same key. Check `sandport --version` and `sandport doctor`. Use `sandport start "$SID"` for one previously active sandbox. Verify a command, a known workspace file and any required agent before starting the rest and reopening traffic.
5. Install the [optional dashboard](../dashboard/README.md#prebuilt-linux-archive) separately. Leave the warm pool and custom subnet disabled until the upgraded service has been verified.

## Roll back

Suspend writes again, stop sandboxes through the API and stop Sandport. Preserve the v1.5.1 data separately. Account for active host mounts before moving a data tree. Restore the original executable and configuration. Use the previous binary to restore its own pre-upgrade archive to the original, now empty or absent data path.

```bash
./sandport-1.5.0 verify-backup ./before-v1.5.1.tar &&
./sandport-1.5.0 restore ./before-v1.5.1.tar --data /var/lib/sandport
```

For v0.6.0 verify with `--verify-backup` and restore with `./sandport-0.6.0 --data /var/lib/sandport --restore ./before-v1.5.1.tar`. Select SQLite or a fresh PostgreSQL database as described above. Restart the previous version, check the inventory and verify a restored file before resuming clients. The archive restores data to backup time. Reconcile later writes and any containers created, changed or deleted after the backup separately.
