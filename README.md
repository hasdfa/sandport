# Sandport

[Download v1.5.1](https://github.com/hasdfa/sandport/releases/tag/v1.5.1) · [Documentation](https://hasdfa.github.io/sandport/) · [Examples](https://hasdfa.github.io/sandport/#examples) · [Kortix setup](https://hasdfa.github.io/sandport/#kortix)

Sandport runs Linux sandboxes for self-hosted Kortix. A single Rust executable serves a [subset of the Platinum API](https://hasdfa.github.io/sandport/compatibility.csv), runs commands, manages files and proxies private previews. Sandbox records use embedded SQLite by default, with PostgreSQL available by configuration. Workspaces, volumes and template files stay on the host.

**Use Docker for the documented Kortix setup.** Docker and local mode share the host kernel. For an additional boundary, Sandport can use gVisor’s userspace kernel or a separate guest kernel with experimental Kata. Keep the API private.

[Quick start](#quick-start) · [Docker image](#run-sandport-as-a-docker-image) · [Dashboard](dashboard/README.md) · [Developer API examples](docs/developer-tools.md) · [Operations, upgrades and rollback](docs/operations.md)

| Milestone | What to try |
| --- | --- |
| v0.4.0 | [Run the isolated Kortix agent check](tests/kortix/README.md) with a signed HTTPS upload, streaming, a tool call and optional local inference. |
| v0.5.0 | [Create a private workspace and shared drives](docs/volumes.md), reject stale writes, upload blocks, read history and restore a revision. |
| v0.6.0 | [Select a database](#choose-a-database), configure admission limits and [verify an offline backup](#back-up-and-restore). |
| v0.7.0 | [Open a terminal, stream a process and watch files](docs/developer-tools.md), patch an agent image or use the [CLI](#manage-sandboxes). |
| v0.8.0 | [Choose a backend](docs/operations.md#choose-one-backend), including experimental rootless Podman, gVisor and Docker over SSH. |
| v1.0.0 | Check the [compatibility contract](#compatibility-and-limits) and run the Platinum SDK tests. |
| v1.1.0 | [Install the dashboard](dashboard/README.md#prebuilt-linux-archive), [list detached volumes](docs/volumes.md#find-a-volume) and [tune Docker](docs/operations.md#tune-local-docker). |
| v1.2.0 | [Run untrusted code](https://hasdfa.github.io/sandport/isolation/) with Kata or gVisor and a [host egress filter](https://hasdfa.github.io/sandport/networking/). |
| v1.3.0 | [Build untrusted Dockerfiles](https://hasdfa.github.io/sandport/isolation/#build-untrusted-dockerfiles) inside a disposable Kata or gVisor guest. |
| v1.4.0 | Read [the log of a failed Kata or gVisor build](https://hasdfa.github.io/sandport/troubleshooting/#a-kata-or-gvisor-template-build-fails). |
| v1.5.0 | [Check your kernel and proxy](docs/operations.md#upgrade-to-v151), then upgrade for safer volumes and limits that keep one sandbox from blocking the others. |
| v1.5.1 | Delete volumes [that root guests wrote to](docs/volumes.md#guests-that-run-as-another-user) without running Sandport as root. |

**[Upgrading to v1.5.1](docs/operations.md#upgrade-to-v151)** requires a maintenance window. Stop running and paused containers through the API and make a verified offline backup before replacing the executable.

## Quick start

Use Linux on [x86-64](https://github.com/hasdfa/sandport/releases/download/v1.5.1/sandport-v1.5.1-x86_64-unknown-linux-musl.tar.gz) or [ARM64](https://github.com/hasdfa/sandport/releases/download/v1.5.1/sandport-v1.5.1-aarch64-unknown-linux-musl.tar.gz). For the Docker walkthrough, install Docker Engine and its CLI, Bash, curl 7.82+, jq, OpenSSL, tar, gzip and GNU sha256sum. Run these steps from the same Bash session.

### 1. Download and verify

```bash
release=https://github.com/hasdfa/sandport/releases/download/v1.5.1
archive="sandport-v1.5.1-$(uname -m)-unknown-linux-musl.tar.gz"
mkdir -m 700 sandport-v1.5.1 &&
cd sandport-v1.5.1 &&
curl -fLO "$release/$archive" &&
curl -fLO "$release/SHA256SUMS" &&
sha256sum --check --ignore-missing SHA256SUMS &&
tar -xzf "$archive" &&
./sandport --version
```

Continue after the checksum passes and the executable prints `sandport 1.5.1`. The archive includes the executable, a verification script, this guide, the license and third-party notices.

### 2. Start the server

```bash
docker pull alpine:3.22
export SANDPORT_KEY="$(openssl rand -hex 32)"
./sandport serve --backend docker --data ./sandport-data-docker &
server_pid=$!
```

To use local namespaces, skip the image pull and replace the server command with `./sandport --backend local --data ./sandport-data-local &`. Run it as a non-root user. If namespace setup fails, Sandport refuses to create the sandbox.

The service listens on loopback by default. For persistent use, generate a random key once, store it privately and reuse it on restart. The key must be at least 24 characters and grants full control of all managed workloads.

### 3. Check a sandbox

```bash
export SANDPORT_URL=http://127.0.0.1:8787
curl -fsS --retry 5 --retry-connrefused -w '\n' "$SANDPORT_URL/healthz" &&
bash quickstart.sh
```

The script creates a sandbox, executes a command, reads the resulting file and deletes the sandbox. Expect `Verified /workspace/hello.txt`. Try the [command and restart examples](https://hasdfa.github.io/sandport/#examples), then run `kill "$server_pid"` to stop the server.

## Run Sandport as a Docker image

The public [GitHub Container Registry package](https://github.com/hasdfa/sandport/pkgs/container/sandport) supports Linux AMD64 and ARM64. Use `1.5.1` or `v1.5.1` to select this release. The `latest` tag follows the newest stable release. Check the version without granting any Docker access.

```bash
docker run --rm ghcr.io/hasdfa/sandport:1.5.1 --version
```

**Use a dedicated Linux host.** The server creates sibling containers through the host Docker socket. Access to that socket grants control equivalent to root on the host. This example uses a local Docker Engine and host networking for private previews. The API listens on loopback. Keep port 8787 free and run the following once from a private directory on a filesystem that allows execution. Use a path without spaces or commas.

```bash
image=ghcr.io/hasdfa/sandport:1.5.1
root="$(pwd -P)/sandport-runtime"
export SANDPORT_KEY="$(openssl rand -hex 32)"
export SANDPORT_URL=http://127.0.0.1:8787
docker pull "$image" &&
docker pull alpine:3.22 &&
mkdir -m 700 "$root" &&
docker run -d --name sandport --network host --stop-timeout 60 \
  --user "$(id -u):$(id -g)" --group-add "$(stat -c %g /var/run/docker.sock)" \
  --cap-drop ALL --security-opt no-new-privileges \
  --mount type=bind,src=/var/run/docker.sock,dst=/var/run/docker.sock \
  --mount "type=bind,src=$root,dst=$root" --workdir "$root" \
  -e SANDPORT_KEY "$image" &&
curl -fs --retry 5 --retry-connrefused -o /dev/null "$SANDPORT_URL/healthz" &&
docker exec sandport sandport doctor
```

Try the [curl examples](https://hasdfa.github.io/sandport/#examples) in the same shell. The image includes the Docker CLI and Buildx. The entrypoint installs a copy of the static helper in `$root/.sandport-helper`. State lives under `$root/sandport-data`. Keep the same absolute host and container paths so the host daemon can mount the helper and workspace into guests. A Docker named volume cannot replace this bind mount.

Store the original key privately for reuse. After stopping sandboxes through the API, use `docker stop sandport` and `docker start sandport` to stop and restart the service. When upgrading, take a verified offline backup and recreate the controller with the same directory and key. Skip key generation and directory creation when reusing an existing installation. Use the stand-alone binary for local namespace mode or live mounts.

## Optional dashboard

The [operator dashboard](dashboard/README.md) runs as a separate service on loopback port 8788. Manage sandboxes, open an interactive shell inside a running sandbox, edit text files in the sandbox or a live volume, and inspect capacity, processes, logs and templates. Every signed-in operator can run commands. Keep the dashboard private and enable WebSocket upgrades on your reverse proxy. It needs no Docker socket, database or access to the Sandport data directory.

[Download the separate Linux archive](dashboard/README.md#prebuilt-linux-archive) for x86-64 or ARM64. It includes the dashboard executable and web assets. You can also build from source or use the dashboard Dockerfile. Sandport v1.1.0 and later list both attached and detached volumes. With v1.0.0, open detached volumes by name.

## Manage sandboxes

The CLI reads `SANDPORT_KEY` from the environment. `SANDPORT_URL` defaults to `http://127.0.0.1:8787`. Use HTTPS with a publicly trusted certificate for remote management. Online commands write JSON on success and exit nonzero on errors.

```bash
./sandport doctor
./sandport list --limit 20 --offset 0
```

Set `SID` to a sandbox ID from `rows`. Follow `has_more` by increasing the offset. The quick start script removes its own sandbox, so the first list may be empty.

```bash
./sandport inspect "${SID:?Set a sandbox ID}"
./sandport metrics "$SID"
./sandport logs "$SID" --tail 50  # container backends only
./sandport stop "$SID"
./sandport start "$SID"
```

The server also accepts the original flag-only syntax. Use `./sandport --help` for flags and `./sandport list --help` for command options.

## Choose a backend

| Capability | Docker | Local |
| --- | --- | --- |
| Requirements | Linux 5.6+ host with local Docker Engine and CLI | Linux 5.11+, non-root user, unprivileged user namespaces, merged `/usr` |
| Isolation | One container and bridge network per sandbox | New user, mount, PID, network, IPC and UTS namespaces per command |
| Persistent files | Container filesystem and optional named volumes | Only `/workspace` |
| Commands, background processes, terminals and file tools | Yes | Yes |
| Long-running image entrypoint and private previews | Yes | No |
| Kortix builds, session agent and drives | Yes, with limits below | No |
| Network access | Internal bridge by default. `--internet` permits routed access. Optional [host egress filter](https://hasdfa.github.io/sandport/networking/). | Offline |
| Stop and start | Cold boot from disk. Explicit pause keeps RAM while Docker lives | Ends active commands, keeps the workspace |

Choose one backend at startup and keep a separate data directory for it. API requests cannot switch backends or supply host mount paths.

- **gVisor (`--backend gvisor`)** runs each sandbox through Docker’s `runsc` userspace kernel. It needs no KVM. With `--builds`, submitted Dockerfiles build in their own gVisor guest.
- **Kata (`--backend kata`)** runs each sandbox in a QEMU VM with its own Linux guest kernel. It requires KVM and a preloaded image. ARM64 is unverified. With `--builds`, submitted Dockerfiles build in their own VM. Kata refuses live mounts, warm pools and writable-layer quotas. Kata is available in v1.2.0 and later. Its per-VM CPU and memory overhead is outside `--max-cpu` and `--max-memory-mb` reservations.

Both backends are experimental. Restart Sandport after changing Docker runtime configuration and keep runtime names mapped to their original implementations while sandboxes exist. For online sandboxes, use repeatable `--sandbox-dns IP` to override the host’s upstream IPv4 nameservers. x86-64 CI covers create-time named volumes and subfolders, private previews and Internet access with DNS when enabled. The operations guide also covers experimental Podman and Docker over SSH. [Backend setup and verification](https://hasdfa.github.io/sandport/backends/) · [Operations guide](docs/operations.md#choose-one-backend)

The same executable runs on the host and in the sandbox. Docker mounts it read-only at `/.sandport`. Keep it at a stable path visible to the local daemon. Local mode starts a new process in namespaces for every command or file operation. Run `./sandport --help` to see all options.

**Upgrading from Rust v0.3.0?** Stop all writers and back up the data first. Keep the same backend and absolute paths for the data directory and executable so existing Docker bindings still work. Sandport imports valid sandbox JSON records into SQLite once, leaves the old files in place and logs invalid entries. A backend mismatch stops startup. Keep an untouched copy for rollback. Use a fresh directory for earlier prototypes.

For the Platinum SDK, set `PT_API_URL` to the Sandport origin without `/v1` and `PT_TOKEN` to the same service key. `GET /healthz` reports the selected backend. Authenticated `GET /v1/templates` lists the available templates. The default Docker, gVisor and Kata templates use the preloaded `--image` with an idle process. To use the image's own entrypoint instead, set `--template` to a different name, for example `--template kortix-computer --image my-kortix:tested`. The default Alpine image cannot run a Kortix session.

## Choose a database

Leave `SANDPORT_DATABASE_URL` unset or set it to `sqlite` for the embedded database. To opt in to PostgreSQL, supply a secret URL from your service environment. The example uses a variable populated by a secret manager.

```bash
export SANDPORT_DATABASE_URL="${SANDPORT_POSTGRES_URL:?Set a dedicated PostgreSQL URL}"
./sandport --backend docker --data ./sandport-data-docker
```

- Use a new empty database and a role with permission to create tables in `public`. Use a URL such as `postgresql://sandport@db.example.org/sandport?sslmode=require`. Keep passwords out of command arguments and logs. Sandport reads only `SANDPORT_DATABASE_URL` for this selection. Give the service a direct session. Transaction pooling breaks the exclusive session lock.
- The client requires TLS and verifies the hostname with Mozilla roots, including when `sslmode=prefer` is specified. Reserve `sslmode=disable` for a trusted isolated socket. A lost session stops the service. Fix the connection before restarting.
- On first use, Sandport imports SQLite rows into PostgreSQL in a transaction. The data directory and database are paired by a random identifier. Once paired, starting with a different database, the wrong backend or a missing URL fails. The SQLite copy from migration becomes stale. Restore a fresh backup to return to SQLite.
- PostgreSQL stores sandbox metadata and lifecycle intent. Both modes need a private persistent `--data` directory on the same host as Docker. Run one server per directory and database. Template records, volume history, workspace data and images remain local.

### Back up and restore

First stop the sandboxes and any other writers, then stop Sandport. Stopping Sandport alone leaves Docker containers running. Keep the PostgreSQL URL in the environment for backup if selected.

```bash
./sandport backup ./snapshot.tar --data ./sandport-data-docker &&
./sandport verify-backup ./snapshot.tar &&
./sandport restore ./snapshot.tar --data ./restored
```

Each new archive is reread and verified before publication. It includes a portable SQLite database, workspaces under the data directory, volume contents and history, and template records. It excludes live mount points, Docker images and container writable layers. Keep durable user data on volumes. Only regular files and directories are supported. Symbolic links and special files stop backup. Hard links expand into independent copies. Allow space for both the archive and restored data.

Protect the unencrypted tar like the service data. It may contain environment values and user files. SHA-256 detects corruption. Restore only trusted archives. Restore checks SQLite integrity in a private staging directory and requires an empty destination with a writable parent. Preserve numeric ownership by restoring as root with the correct service directory ownership, or review ownership after a non-root restore.

For SQLite, unset `SANDPORT_DATABASE_URL` before starting the restored service. For PostgreSQL, point it at a fresh empty database. Preserve the service key, original absolute paths and backend for existing Docker bindings. Never run two copies against the same Docker resources. After host loss reload images and provision replacements on the restored volumes. Restore cannot recreate a container's writable layer.

## Connect a separate Kortix test instance

Use a fresh project and isolated storage. **Changing the Platinum URL does not migrate existing hosted sandbox IDs, templates, files or volumes.** Switching a populated instance in place could cause its recovery jobs to treat remote sandboxes as missing. Keep the existing instance and its provider settings intact until a separate session has been verified.

1. Run Sandport on a dedicated Linux Docker host. Give it a stable absolute binary path and persistent private data directory. Docker must see those same paths. Preload an image only if you intend to use a fixed template.
2. Give the service a private DNS name reachable from the Kortix API containers. Use HTTPS with a matching certificate trusted by those containers. Production Kortix rejects plaintext uploads, localhost and private IP literals for its presigned PUT. Keep the API private. A private DNS name with a trusted certificate works without a public tunnel.
3. Enable `--builds` for Kortix to build session templates. Enable `--internet` where sandboxes need to reach the Kortix API, LLM gateway, repositories and package sources. Use the [Docker egress filter](https://hasdfa.github.io/sandport/networking/) or equivalent host rules to restrict private-network and metadata access. With the Sandport filter, use a routed private endpoint on another host if the Kortix API needs an allowlist entry.

Example with TLS terminated by Sandport. Replace the sample address, name and certificate paths with the dedicated host's values.

```sh
./sandport --backend docker --builds --internet \
  --data /var/lib/sandport --listen 10.20.0.5:8787 \
  --origin https://sandport.example.org:8787 \
  --tls-cert /etc/sandport/chain.pem --tls-key /etc/sandport/private.key
```

Set these variables for every Kortix API replica and worker that calls the sandbox provider. Use the actual Sandport secret in the private environment. Do not send a hosted Platinum key to Sandport.

```dotenv
ALLOWED_SANDBOX_PROVIDERS=platinum
PLATINUM_TARGET=prod
PLATINUM_API_URL=https://sandport.example.org:8787
PLATINUM_API_KEY=<same secret as SANDPORT_KEY>
KORTIX_PLATINUM_UPLOAD_HOST_ALLOWLIST=sandport.example.org
```

`PLATINUM_TARGET=prod` selects the standard URL and key variables in the tested Kortix source. The URL decides where they go. `PLATINUM_TARGET=local` instead reads `PLATINUM_API_URL_LOCAL` and `PLATINUM_API_KEY_LOCAL`. Neither setting chooses the Sandport backend. Leave optional US region and residential proxy features disabled. Set `PLATINUM_TEMPLATE` only if a real fallback image is registered under that name.

When Kortix creates a session template, it requests a signed URL, uploads the compressed context, registers the build and polls for readiness. Allow up to 1 GiB per upload through any intervening proxy. The sandbox agent then starts on port 8000. Sandport returns private URLs for Kortix to proxy, including WebSocket upgrades and event streams. The agent must be able to reach the configured Kortix and model endpoints from inside the container.

For the first test session, confirm `runtimeReady` on the agent health response, run one actual model turn, write a workspace file, stop the session and reopen it. Verify the file and conversation independently. For rollback, stop new provisioning on the test instance, clean up its disposable sandboxes through the API and restore its previous provider settings. Leave any source volumes intact.

## Compatibility and limits

**The v1 contract covers the documented Docker and local behaviors below.** During v1.x, existing documented request fields, successful response fields and CLI flags remain available. Clients should accept additional JSON fields. Match API errors by HTTP status and `code`, as human-readable messages can change. Unsupported operations normally return HTTP 501. Experimental runtimes and undocumented fields may change.

The client baseline is `@platinum-dev/sdk` 0.13.7. The Kortix integration target is the Linux x86-64 agent and provider request sequence from [CompanyOS revision 38afee6](https://github.com/kortix-ai/CompanyOS/tree/38afee6c84fcf48c0edb2466aa4b27d287a59c30) used with 1.4.4-slim. The [isolated check](tests/kortix/README.md) covers the real agent, private HTTPS previews, streaming, a tool call and workspace recovery. Full CompanyOS UI, desktop, hosted features and other revisions need separate validation.

The [source route checklist](docs/compatibility.csv) covers 154 method and path combinations in the sandbox, template, volume, region and runtime groups of the Platinum OpenAPI snapshot. Sandport v1.5.1 implements part or all of 77 operations on Docker and 39 on local, including a [volume inventory](docs/volumes.md#find-a-volume) for Docker. Check the agent’s `/kortix/health` for `runtimeReady` because the sandbox’s `agent_ready` field reflects only its running state.

| Surface | Implemented behavior |
| --- | --- |
| Sandboxes | Create, name, get, list, pagination, metadata, idempotency, patch, start, stop, restart, archive, delete, idle timeout and TTL. Docker also supports pause and resume. Creation waits synchronously for the backend. |
| Execution | Shell strings and argv arrays, exit code, stdout, stderr, 100–300000 ms timeout, 1 MiB per output stream. Docker environment values must be single-line, and all variables together can take up to 96 KiB as JSON. On gVisor, Kata, Podman, remote Docker and with `SANDPORT_DOCKER_CLI=1`, each `NAME=value` can have at most 65,535 bytes. A larger one returns `413 invalid_env`. `PATCH …/env` changes future commands. Existing processes and image entrypoints retain their starting environment. |
| Processes | WebSocket terminal, background process handles, stdin, signals, resize, logs and SSE. Up to 16 records per sandbox. Handles and logs are temporary. Up to 32 commands, file operations and watches run at once per sandbox. |
| Observability | Diagnostics and per-sandbox metrics, including live container usage where available. Application log tails on container backends. |
| Files | Binary read, byte ranges, write, atomic replace, mkdir, list, stat, delete, find, grep, replace and polling watches over SSE. 16 MiB per file transfer. Requests and replies of one sandbox can hold up to 192 MiB of server memory, and those of all sandboxes up to `--guest-memory-mb` (default 1024). |
| Previews | Private HTTP, SSE and WebSocket forwarding, expiring tokens, revocation and unexpose. Tokens use `x-pt-preview-token`, `x-pt-token` or `?t=`. Up to 256 open requests and WebSockets per sandbox. Public exposure and raw TCP are disabled. |
| Templates | Authenticated list and detail. Docker adds signed upload, build, polling, prepare and delete. Build limit is 1 GiB compressed, 4 GiB expanded and 10 minutes. Incremental builds layer up to four uploaded files over an existing ready image. A template is `building`, `ready`, `failed` or, while its image is removed, `deleting`. |
| Storage | Private directory-backed workspaces, shared drives, read-only subfolders, usage, conditional writes, 32 retained revisions, restore, 64 MiB direct uploads and 1 GiB block batches. Guest writes enter history at the next API commit. |
| Unsupported | VM snapshots, durable RAM restore, forks, network policy APIs, raw block devices, guest SSH, Firecracker, hosted browsers, inference, billing and multi-region operation. |

A request over a limit waits for up to 30 seconds where that can help, and then returns 429 with a `Retry-After` header. A request whose body stops arriving for 120 seconds returns `408 request_timeout`. [Limits for commands and files](https://hasdfa.github.io/sandport/tools/)

The default Docker container gets 2 CPUs, 4 GiB RAM and a 512-process limit. Kata does not apply Sandport’s 512-process setting inside the VM. The guest may have its own PID limits. The VM’s memory and CPU bound how much host capacity a runaway process tree can consume. CPU and memory requests are capped at 8 and 16 GiB. Use `--max-cpu` and `--max-memory-mb` for aggregate reservations including stopped sandboxes. Set `--disk-quota-gb` to cap new writable layers on Docker overlay2 with XFS project quotas. Unsupported drivers return 503. With the default zero, disk sizes are metadata only. `--volume-quota` limits live bytes per volume for API writes. Apply filesystem quotas separately to direct guest writes, staging and history. Local commands have no cgroup resource limits. Stop keeps files and reports `memory_saved: false`. Docker pause uses host RAM and cannot survive daemon or host loss. Archive keeps a stopped container on local disk. Workspaces and named volumes need independent backups. Deleting a sandbox removes its writable layer, while explicitly named volumes survive until deleted separately.

### Docker settings

Sandport reuses the local Docker Engine connection and guest channels for commands and files. Keep the Docker CLI installed for streaming operations and builds. Set `SANDPORT_DOCKER_CLI=1` to use the previous transport.

Both of these options are off by default and use the local Engine API. See [Docker configuration](docs/operations.md#tune-local-docker) for requirements and limits.

- `--warm-pool 1` keeps a single-use default sandbox ready under `--backend docker` when capacity allows. It reserves a sandbox slot, 2 CPUs, 4 GiB of memory and a bridge.
- `--docker-subnet` allocates a separate /29 bridge per new sandbox on Docker, gVisor or Kata. Choose a private range that avoids existing networks and routes.

For untrusted workloads, follow the [isolation guide](https://hasdfa.github.io/sandport/isolation/). Pair Kata or gVisor with the [host firewall](https://hasdfa.github.io/sandport/networking/) and check it at startup with `--require-egress-filter`. Guarded online sandboxes also require explicit `--sandbox-dns` entries.

### Live mounts

On a dedicated Linux 5.12+ Docker host with mount privileges, `--live-mounts` enables attaching and detaching one folder under `/drives` while a sandbox runs. Sandport creates a shared staging mount per sandbox and passes it into Docker with downstream propagation. The parent stays read-only, so guest writes of `/drives/README.md` are unavailable in this mode. Docker must support `bind-recursive=writable` and share the host mount namespace. Use ordinary create-time mounts for other paths, including `/workspace`. See the [storage walkthrough](docs/volumes.md) for examples.

### Security and operations

- This is a single-operator service for trusted projects. Its bearer key grants full control of all managed workloads. Use a dedicated machine, protect the data directory and Docker daemon, and avoid logging signed URLs. Local environment values and environment patches are stored in the database. Keep backups private. Docker administrators can inspect container environment values.
- Docker and local mode share the host kernel. With those backends, `--builds` runs supplied Dockerfiles on the host kernel with the builder's own network. Kata and gVisor [build in a disposable guest](https://hasdfa.github.io/sandport/isolation/#build-untrusted-dockerfiles) in v1.3.0 and later. The Docker daemon is highly privileged. Do not expose this service to the public internet.
- Sandport does not cap connections or identify tenants. Put a proxy that limits connections in front and rate-limit upload URLs for each user in your own service. [Proxy settings](docs/operations.md#start-and-monitor)
- In v1.2.0 and later, new sandbox containers use no-new-privileges and a restricted capability set. The built-in `default` template keeps zero capabilities. Image templates can use up to eight capabilities for ordinary root operations. Docker retains its default seccomp and AppArmor profiles where supported. These restrictions reduce attack surface. [Sandbox container privileges](docs/operations.md#sandbox-container-privileges)
- Images that use `sudo`, raw-socket `ping` or runtime `chroot` may need changes. `--allow-setuid` stops Sandport from setting no-new-privileges on new image templates while retaining the capability limits. A Docker daemon that sets it by default still applies it. Enabling it lets eligible executables gain privileges within those limits. [Image compatibility](docs/operations.md#image-compatibility)
- Existing sandboxes keep their original profile through upgrades and restarts. To apply the new profile, export files from the writable layer and any anonymous volumes, then recreate each sandbox with the same named volumes. [Replacement procedure](docs/operations.md#replace-containers-without-losing-volume-data)
- An unfiltered Docker bridge can reach host services even with `--internet` off. The optional [host egress filter](https://hasdfa.github.io/sandport/networking/) blocks sandbox-initiated host connections and preserves host-initiated private previews. The preview URLs share one origin and are intended for a trusted server-side proxy. Do not use that origin for browser login or privileged cookies.
- Run one process per data directory. Lifecycle operations serialize per sandbox. `--max-sandboxes` defaults to 64, subject to Docker bridge pools and host capacity. Keep the binary at its installed path. Sandport reopens its state on restart. Stopping Sandport leaves Docker workloads running and suspends the idle and TTL sweeps until restart.
- Sandport listens for local Docker events and checks state on startup and every ten seconds. Check the metrics timestamp (`ts`) for sample freshness. It retries interrupted provisioning cleanup and deletions using label-checked resource IDs. SIGTERM and SIGINT allow up to 30 seconds for HTTP requests and 15 seconds for builds. Authenticated `GET /v1/diagnostics` returns the database, backend, state counts, reservations and limits. It omits environment values and keys.
- For durable snapshots and wider API coverage, see the [upstream Platinum deployment requirements](https://github.com/kortix-ai/platinum#self-hosting). Platinum’s microVM backend and Sandport’s Kata backend both require KVM.

## Build from source

Use Linux x86-64 with rustup, Cargo, a C compiler and musl headers. On Debian or Ubuntu, install `build-essential` and `musl-tools`. The source build uses Rust 1.99.1 and the static musl target so it can also run inside minimal container images. Start in the repository root of the version you want to test.

```bash
rustup target add x86_64-unknown-linux-musl
cargo build --locked --release --target x86_64-unknown-linux-musl
mkdir -p dist/source
cp target/x86_64-unknown-linux-musl/release/sandport docs/examples/quickstart.sh dist/source/
cd dist/source
./sandport --version
```

Continue at [step 2](https://hasdfa.github.io/sandport/#start) to use the executable you built. A native glibc build can depend on libraries absent from the guest image.

### Repository layout

| Location | Responsibility |
| --- | --- |
| `src/main.rs`, `src/admin.rs`, `src/config.rs`, `src/api.rs` | CLI, state directory, HTTP, TLS and request routing |
| `src/sandbox.rs`, `src/backend.rs`, `src/backend/` | Sandbox state, lifecycle, Docker and backend selection |
| `src/local.rs`, `src/guest.rs`, `src/guest/` | Namespace setup, guest protocol, command execution and file I/O |
| `src/processes.rs`, `src/processes/`, `src/sandbox/` | PTY, process control, streams and metrics |
| `src/preview.rs`, `src/templates.rs` | Private proxy and image builds |
| `src/store.rs`, `src/store/`, `src/backup.rs` | Sandbox metadata, migration and offline recovery |
| `src/volumes.rs`, `src/volumes/`, `src/mounts.rs` | File history, uploads and Docker mounts |
| `dashboard/` | Optional Rust web service and React operator interface |
| `tests/api/` | End-to-end API and backend tests |
| `docs/` | GitHub Pages site, example script and API compatibility checklist |

## Tests

Run the following from the repository root. The default tests need no Docker daemon. The second group uses real namespaces and Docker on a disposable Linux host with a non-root user and a cached Alpine image.

```bash
cargo fmt --check
cargo check --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

```bash
docker pull alpine:3.22
target=x86_64-unknown-linux-musl
cargo test --locked --release --target "$target" --test api -- \
  --include-ignored --skip workload --skip optional_runtime --skip isolated_live --skip sqlite_to_postgres --test-threads=1
```

Use separate disposable empty PostgreSQL databases for the store and migration tests. The migration test leaves the database initialized. The mount tests use real Linux mounts in a private user namespace and a Docker CLI fixture.

```bash
SANDPORT_TEST_POSTGRES_EMPTY_URL="${TEST_STORE_URL:?}" \
  cargo test --locked --bin sandport exclusive_postgres_session -- --ignored
SANDPORT_TEST_DATABASE_URL="${TEST_MIGRATION_URL:?}" \
  cargo test --locked --test api sqlite_to_postgres -- --ignored
cargo test --locked --no-run
```

For each executable printed by the last command, run `unshare --user --map-root-user --mount --propagation private <test-executable> --test-threads=1 --ignored isolated_mount` for the binary unit tests or replace the filter with `isolated_live_mounts` for the API suite.

On a dedicated x86-64 test host with the required runtime installed, preload the pinned Python image for the gVisor or Kata API tests. Set `backend=kata` to test Kata.

```bash
backend=gvisor
target=x86_64-unknown-linux-musl
docker pull python:3.13-alpine@sha256:2dafa4c95926379dcc636436837cce19e084c7c42cf65f141e011529febca06e &&
cargo test --locked --release --target "$target" --test api -- --ignored "isolation::optional_runtime_$backend" --exact --nocapture
```

The `optional_runtime_podman` filter uses `alpine:3.22` and rootless Podman. The Docker SSH transport test uses a real Docker daemon and a local stand-in for SSH. [Isolation workflow](.github/workflows/isolation.yml)

### SDK and release checks

The server and guest require only the Rust executable. The client test uses Bun 1.5.0 and the pinned official SDK. To include upgrade and rollback checks, set `SANDPORT_PREVIOUS_BIN` to the absolute path of a verified v1.5.0, v1.4.0, v1.3.0, v1.2.0, v1.1.0, v1.0.0 or v0.6.0 binary. Use an isolated test host with Alpine cached and namespaces available.

```bash
(cd tests/sdk && bun install --frozen-lockfile --ignore-scripts)
export SANDPORT_BIN="$PWD/target/$target/release/sandport"
bun tests/sdk/conformance.mjs local
bun tests/sdk/conformance.mjs docker
```

The [release workflow](https://github.com/hasdfa/sandport/actions/workflows/release.yml) builds and tests both native Linux architectures, verifies the locked dependency list against the notices and packages the binaries. A manual run builds artifacts for inspection. Pushing a matching version tag publishes a server archive and a separate dashboard archive for each architecture, with SHA-256 checksums. The [image workflow](https://github.com/hasdfa/sandport/actions/workflows/image.yml) then verifies the archives, tests a container on each architecture and publishes the image to GHCR. The [real Kortix agent check](tests/kortix/README.md) needs separate, operator-supplied inputs.

## License

[MIT](LICENSE). Sandport is independent of Kortix and Platinum. External clients, images and the Kortix agent retain their own licenses.
