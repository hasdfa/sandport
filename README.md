# Sandport

[Download v0.3.0](https://github.com/hasdfa/sandport/releases/tag/v0.3.0) · [Documentation](https://hasdfa.github.io/sandport/) · [Examples](https://hasdfa.github.io/sandport/#examples) · [Kortix setup](https://hasdfa.github.io/sandport/#kortix) · [Benchmarks](https://hasdfa.github.io/sandport/benchmarks.html)

Sandport runs Linux sandboxes for self-hosted Kortix. A single Rust executable serves a [subset of the Platinum API](https://hasdfa.github.io/sandport/compatibility.csv), runs commands, manages files and proxies private previews. State lives on local disk. You can run it without a separate database, object store or language runtime.

**Use Docker for Kortix.** Choose local mode for trusted, offline development. Sandport is experimental. Keep the API private and use a dedicated host for trusted projects. Both backends share the host kernel.

## Quick start

The [first release](https://github.com/hasdfa/sandport/releases/tag/v0.3.0) targets Linux x86-64. For the Docker walkthrough, install Docker Engine and its CLI, Bash, curl 7.82+, jq, OpenSSL, tar, gzip and sha256sum. Run these steps from the same Bash session.

### 1. Download and verify

```bash
release=https://github.com/hasdfa/sandport/releases/download/v0.3.0
archive=sandport-v0.3.0-x86_64-unknown-linux-musl.tar.gz
mkdir -m 700 sandport-v0.3.0 &&
cd sandport-v0.3.0 &&
curl -fLO "$release/$archive" &&
curl -fLO "$release/SHA256SUMS" &&
sha256sum -c SHA256SUMS &&
tar -xzf "$archive" &&
./sandport --version
```

Continue after the checksum passes and the executable prints `sandport 0.3.0`. The archive includes the executable, a verification script, this guide, the license and third-party notices.

### 2. Start the server

```bash
docker pull alpine:3.22
export SANDPORT_KEY="$(openssl rand -hex 32)"
./sandport --backend docker --data ./sandport-data-docker &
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

## Choose a backend

| Capability | Docker | Local |
| --- | --- | --- |
| Requirements | Linux host with local Docker Engine and CLI | Linux 5.11+, non-root user, unprivileged user namespaces, merged `/usr` |
| Isolation | One container and bridge network per sandbox | New user, mount, PID, network, IPC and UTS namespaces per command |
| Persistent files | Container filesystem and optional named volumes | Only `/workspace` |
| Commands and files | Yes | Yes |
| Long-running image entrypoint and private previews | Yes | No |
| Kortix builds, session agent and drives | Yes, with limits below | No |
| Network access | Internal bridge by default. `--internet` opts into egress | Offline |
| Stop and start | Cold boot from disk. Explicit pause keeps RAM while Docker lives | Ends active commands, keeps the workspace |

Choose the backend at startup. Requests cannot change the backend or supply a host filesystem path.

The same executable runs on the host and in the sandbox. Docker mounts it read-only at `/.sandport`. Keep it at a stable path visible to the local daemon. Local mode starts a new process in namespaces for every command or file operation. Run `./sandport --help` to see all options.

**Coming from a prototype?** Start with a new private data directory for each backend. Sandport has no automatic migration for earlier state formats. Keep the old data and executable until you have verified the new installation.

For the Platinum SDK, set `PT_API_URL` to the Sandport origin without `/v1` and `PT_TOKEN` to the same service key. `GET /healthz` reports the selected backend. Authenticated `GET /v1/templates` lists the available templates. The default Docker template uses the preloaded `--image` with an idle process. To use the image's own entrypoint instead, set `--template` to a different name, for example `--template kortix-computer --image my-kortix:tested`. The default Alpine image cannot run a Kortix session.

## Connect a separate Kortix test instance

Use a fresh project and isolated storage. **Changing the Platinum URL does not migrate existing hosted sandbox IDs, templates, files or volumes.** Switching a populated instance in place could cause its recovery jobs to treat remote sandboxes as missing. Keep the existing instance and its provider settings intact until a separate session has been verified.

1. Run Sandport on a dedicated Linux Docker host. Give it a stable absolute binary path and persistent private data directory. Docker must see those same paths. Preload an image only if you intend to use a fixed template.
2. Give the service a private DNS name reachable from the Kortix API containers. Use HTTPS with a matching certificate trusted by those containers. Production Kortix rejects plaintext uploads, localhost and private IP literals for its presigned PUT. Keep the API private. A private DNS name with a trusted certificate works without a public tunnel.
3. Enable `--builds` for Kortix to build session templates. Enable `--internet` only on a host where the sandbox network is allowed to reach the intended Kortix API, LLM gateway, repositories and package sources. Filter access to unrelated private services and cloud metadata at the host or network boundary.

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

The [route checklist](https://hasdfa.github.io/sandport/compatibility.csv) covers 154 method and path combinations in the sandbox, template, volume, region and runtime groups of the Platinum OpenAPI snapshot. Docker implements a subset of 42 operations and local implements a subset of 23. One additional Docker route signals a full rebuild with HTTP 501. Check the agent’s `/kortix/health` for `runtimeReady` because the sandbox’s `agent_ready` field reflects only its running state.

| Surface | Implemented behavior |
| --- | --- |
| Sandboxes | Create, name, get, list, pagination, metadata, idempotency, patch, start, stop, restart, archive, delete, idle timeout and TTL. Docker also supports pause and resume. Creation waits synchronously for the backend. |
| Execution | Shell strings and argv arrays, exit code, stdout, stderr, 100–300000 ms timeout, 1 MiB per output stream. Docker environment values must be single-line. |
| Files | Binary read, byte ranges, write, atomic replace, mkdir, list, stat and delete. 16 MiB per request. |
| Previews | Private HTTP, SSE and WebSocket forwarding, expiring tokens, revocation and unexpose. Tokens use `x-pt-preview-token`, `x-pt-token` or `?t=`. Public exposure and raw TCP are disabled. |
| Templates | Authenticated list and detail. Docker adds signed upload, build, polling, prepare and delete. Build limit is 1 GiB compressed, 4 GiB expanded and 10 minutes. An agent-only patch returns 501 so Kortix can use a full rebuild. |
| Storage | Docker volume open, get, health, delete, limits, create-time mounts, subfolders, read-only sharing and basic Files operations with 64 MiB uploads. Private mounts allow one sandbox. Data is live on local disk. |
| Unsupported | VM snapshots, durable RAM restore, forks, backup recovery, network policy APIs, hot volume attachment, versioned drives, block uploads, PTY and background process APIs, SSH, hosted browsers, inference, billing and multi-region operation. |

The default Docker container gets 2 CPUs, 4 GiB RAM and 512 processes. CPU and memory requests are capped at 8 and 16 GiB. Disk sizes are metadata only. Sandport has no disk quota. Local commands have no cgroup resource limits. Stop keeps files and reports `memory_saved: false`. Docker pause uses host RAM and cannot survive daemon or host loss. Archive keeps a stopped container on local disk. Workspaces and named volumes need independent backups. Deleting a sandbox removes its writable layer, while explicitly named volumes survive until deleted separately.

### Security and operations

- This is a single-operator service for trusted projects. Its bearer key grants full control of all managed workloads. Use a dedicated machine, protect the data directory and Docker daemon, and avoid logging signed URLs. Local environment values are saved in private state files. Docker administrators can inspect container environment values.
- Both backends share the host kernel. Neither provides a hostile multi-tenant boundary. Docker builds execute supplied Dockerfiles with the builder's normal network access. The Docker daemon is highly privileged. Do not expose this service to the public internet.
- A Docker bridge can reach services on the host. `--internet` additionally allows routed destinations. The preview URLs share one origin and are intended for a trusted server-side proxy. Do not use that origin for browser login or privileged cookies.
- Run one process per data directory. Lifecycle operations are serialized. Up to 64 sandboxes can be tracked, subject to Docker bridge pools and host capacity. Keep the binary at its installed path. Sandport reopens its state on restart. Stopping Sandport leaves Docker workloads running and suspends the idle and TTL sweeps until restart.
- For microVM isolation, durable snapshots and wider API coverage, see the [upstream Platinum deployment requirements](https://github.com/kortix-ai/platinum#self-hosting). Those sandbox hosts require KVM. Sandport uses neither KVM nor Platinum server code.

## Build from source

Use Linux x86-64 with Git, rustup, Cargo, a C compiler and musl headers. On Debian or Ubuntu, install `build-essential` and `musl-tools`. The published executable uses Rust 1.99.1 and the static musl target so it can also run inside minimal container images.

```bash
git clone --branch v0.3.0 --depth 1 https://github.com/hasdfa/sandport.git sandport-src
cd sandport-src
rustup target add x86_64-unknown-linux-musl
cargo build --locked --release --target x86_64-unknown-linux-musl
mkdir -m 700 dist
cp target/x86_64-unknown-linux-musl/release/sandport docs/examples/quickstart.sh dist/
cd dist
./sandport --version
```

Continue at [step 2](https://hasdfa.github.io/sandport/#start) to use the executable you built. A native glibc build can depend on libraries absent from the guest image.

### Repository layout

| Location | Responsibility |
| --- | --- |
| `src/main.rs`, `src/config.rs`, `src/api.rs` | CLI, state directory, HTTP, TLS and request routing |
| `src/sandbox.rs`, `src/backend.rs` | Sandbox state, lifecycle, Docker and backend selection |
| `src/local.rs`, `src/guest.rs`, `src/guest/` | Namespace setup, guest protocol, command execution and file I/O |
| `src/preview.rs`, `src/templates.rs`, `src/volumes.rs` | Private proxy, image builds and persistent storage |
| `tests/api/` | End-to-end tests, capacity checks and mixed workload |
| `docs/` | Static GitHub Pages site, example script, compatibility and benchmark data |

## Tests and benchmarks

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
cargo test --locked --release --target "$target" -- --include-ignored --skip workload --test-threads=1
cargo test --locked --release --target "$target" --test api workload::mixed -- --ignored --nocapture
```

The capacity test fills 64 local slots, checks refusals and concurrent retries, deletes the sandboxes and fills the slots again. The benchmark prints CSV rows for six trials per backend. See the [report and measurements](https://hasdfa.github.io/sandport/benchmarks.html) for the workload, environment and limits.

Release checks also exercised the [CompanyOS Platinum provider](https://github.com/kortix-ai/CompanyOS/blob/38afee6c84fcf48c0edb2466aa4b27d287a59c30/apps/api/src/platform/providers/platinum.ts), Platinum SDK 0.13.7 and the Kortix agent separately. Those external clients are outside the Cargo test suite. Live model turns and a full desktop session remain unverified.

## License

[MIT](https://github.com/hasdfa/sandport/blob/v0.3.0/LICENSE). Sandport is independent of Kortix and Platinum. External clients, images and the Kortix agent retain their own licenses.
