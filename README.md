# Sandport

[Documentation](https://hasdfa.github.io/sandport/) · [Runnable examples](https://hasdfa.github.io/sandport/#examples) · [Kortix setup](https://hasdfa.github.io/sandport/#kortix) · [Benchmarks](https://hasdfa.github.io/sandport/benchmarks.html)

A single Linux executable that serves a subset of the [Platinum sandbox API](https://api.platinum.dev/openapi.json) for self-hosted Kortix. Sandport runs the HTTP API, private preview proxy, build queue and lifecycle timers in one process. It keeps state on disk. No database or external object store is required.

Choose a server written in Go, TypeScript compiled with Bun 1.5.0, or Rust. Each runs as one executable and accepts the same backend flags. Use a fresh private data directory for each implementation and backend. Their on-disk formats differ. Keep the executable at a stable path and the data directory on an executable filesystem.

The Bun and Rust servers each embed a static Linux helper built from the same Go namespace, file and command code used in the original server. On startup they write the helper to the private data directory. Local operations use an extra launcher process. Docker mounts the helper read-only at `/.sandport`. The Go version uses its own executable there. None requires a language runtime on the sandbox host.

**Use Docker for Kortix.** The local backend is a lightweight command and file runner for trusted development. This release has been tested with the Kortix provider and agent separately. It is experimental and implements only part of Platinum.

## Choose a backend

| Capability | Docker | Local |
| --- | --- | --- |
| Requirements | Linux host with local Docker Engine and CLI | Non-root Linux user, unprivileged user namespaces, merged `/usr` |
| Isolation | One container and bridge network per sandbox | New user, mount, PID, network, IPC and UTS namespaces per command |
| Persistent files | Container filesystem and optional named volumes | Only `/workspace` |
| Commands and files | Yes | Yes |
| Long-running image entrypoint and private previews | Yes | No |
| Kortix builds, session agent and drives | Yes, with limits below | No |
| Network access | Internal bridge by default. `-internet` opts into egress | Offline |
| Stop and start | Cold boot from disk. Explicit pause keeps RAM while Docker lives | Ends active commands, keeps the workspace |

Choose the backend at startup. Requests cannot change the backend or supply a host filesystem path.

## Quick start

The static Go build needs only the Go toolchain. The following commands build from source on Linux.

```sh
git clone https://github.com/hasdfa/sandport.git
cd sandport
CGO_ENABLED=0 go build -buildvcs=false -trimpath -ldflags="-s -w" -o sandport .
```

### Other builds

From the repository root, run `bun install --frozen-lockfile` once. The tested toolchains are Go 1.26.12, Bun 1.5.0 and Rust 1.99.1 on Linux x86-64. The Bun builds require glibc and a CPU supported by the standard Bun Linux x64 build. Rust requires Cargo and a C toolchain. The build scripts use Go for the embedded helper.

| Command | Executables in `dist/bin/` |
| --- | --- |
| `bun run build` | `sandport-go` and `sandport-bun` (compiled with `--minify`) |
| `bun run build:bun` | `sandport-bun` |
| `bun run build:bun bytecode` | `sandport-bytecode` only. Substitute `aot` or `trim` to build either AOT variant. |
| `bun run build:rust` | Experimental `sandport-rust` |
| `bun run build:variants` | All three plus `sandport-bytecode`, `sandport-aot` and `sandport-trim` |

Every TypeScript target uses `bun build --compile`. The additional builds use `--bytecode`, `--aot` and `--aot --trim` respectively. Each flag set is independent. AOT and trimming are experimental. See the [performance report](https://hasdfa.github.io/sandport/benchmarks.html) for measurements and limitations.

### Run Sandport

Use the Go executable from the quick start, or copy your chosen executable to `./sandport` before starting it.

Generate a new service key once and keep it in your private secret store. Use the same key on restart. The server requires at least 24 characters.

```sh
export SANDPORT_KEY="$(openssl rand -hex 32)"
docker pull alpine:3.22
./sandport -backend docker -data ./sandport-data
```

For the local runner, use `./sandport -backend local -data ./sandport-data-local` as an unprivileged user. Namespace creation must succeed. Sandport never falls back to running commands directly on the host.

### Exercise the API

Run either example from the repository root in another shell with the same `SANDPORT_KEY` available. Each creates a sandbox with a five-minute TTL, checks a workspace file and deletes the sandbox on exit. Set `SANDPORT_URL` to override the default origin `http://127.0.0.1:8787`.

```sh
# Bash, curl 7.82+ and jq
bash docs/examples/quickstart.sh

# Bun and the SDK installed by bun install --frozen-lockfile
bun docs/examples/sdk.ts
```

For the Platinum SDK, set `PT_API_URL` to the Sandport origin without `/v1` and `PT_TOKEN` to the same service key. `GET /healthz` reports the selected backend. Authenticated `GET /v1/templates` lists the available templates. The default Docker template uses the preloaded `-image` with an idle process. To use the image's own entrypoint instead, set `-template` to a different name, for example `-template kortix-computer -image my-kortix:tested`. A generic Alpine image cannot run a Kortix session.

## Connect a separate Kortix test instance

Use a fresh project and isolated storage. **Changing the Platinum URL does not migrate existing hosted sandbox IDs, templates, files or volumes.** Switching a populated instance in place could cause its recovery jobs to treat remote sandboxes as missing. Keep the existing instance and its provider settings intact until a separate session has been verified.

1. Run Sandport on a dedicated Linux Docker host. Give it a stable absolute binary path and persistent private data directory. Docker must see those same paths. Preload an image only if you intend to use a fixed template.
2. Give the service a private DNS name reachable from the Kortix API containers. Use HTTPS with a matching certificate trusted by those containers. Production Kortix rejects plaintext uploads, localhost and private IP literals for its presigned PUT. Keep the API private. A private DNS name with a trusted certificate works without a public tunnel.
3. Enable `-builds` for Kortix to build session templates. Enable `-internet` only on a host where the sandbox network is allowed to reach the intended Kortix API, LLM gateway, repositories and package sources. Filter access to unrelated private services and cloud metadata at the host or network boundary.

Example with TLS terminated by Sandport. Replace the sample address, name and certificate paths with the dedicated host's values.

```sh
./sandport -backend docker -builds -internet \
  -data /var/lib/sandport -listen 10.20.0.5:8787 \
  -origin https://sandport.example.org:8787 \
  -tls-cert /etc/sandport/chain.pem -tls-key /etc/sandport/private.key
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

The [route checklist](docs/compatibility.csv) covers 154 method and path combinations in the sandbox, template, volume, region and runtime groups of the Platinum OpenAPI snapshot. Docker implements a subset of 42 operations and local implements a subset of 23. One additional Docker route signals a full rebuild with HTTP 501. These counts describe the handlers in all three servers. The tests exercise selected workflows. Check the agent’s `/kortix/health` for `runtimeReady` because the sandbox’s `agent_ready` field reflects only its running state.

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
- A Docker bridge can reach services on the host. `-internet` additionally allows routed destinations. The preview URLs share one origin and are intended for a trusted server-side proxy. Do not use that origin for browser login or privileged cookies.
- Run one process per data directory. Lifecycle operations are serialized. Up to 64 sandboxes can be tracked, subject to Docker bridge pools and host capacity. Keep the binary at its installed path. Sandport reopens its state on restart. Stopping Sandport leaves Docker workloads running and suspends the idle and TTL sweeps until restart.
- For microVM isolation, durable snapshots and wider API coverage, see the [upstream Platinum deployment requirements](https://github.com/kortix-ai/platinum#self-hosting). Those sandbox hosts require KVM. Sandport uses neither KVM nor Platinum server code.

## Reproduce the checks

The reference client was the [CompanyOS Platinum provider](https://github.com/kortix-ai/CompanyOS/blob/38afee6c84fcf48c0edb2466aa4b27d287a59c30/apps/api/src/platform/providers/platinum.ts) at revision `38afee6c84fcf48c0edb2466aa4b27d287a59c30`. The SDK test uses `@platinum-dev/sdk` 0.13.7. The suites exercise namespaces, concurrent retries, restarts, expiry, command timeouts, token handling, upgraded connections, Docker builds and shared mounts. Use a non-root Linux user with namespace support and a disposable Docker environment.

```sh
bun install --frozen-lockfile
bun run build:variants
bun run typecheck
bun run lint
docker pull caddy:2.10.2-alpine
cargo fmt --manifest-path rust/Cargo.toml --check
cargo clippy --locked --manifest-path rust/Cargo.toml --all-targets -- -D warnings
cargo test --locked --release --manifest-path rust/Cargo.toml
go vet ./...
go test ./...
SANDBOX_DOCKER_TEST=1 SANDBOX_TEST_IMAGE=caddy:2.10.2-alpine go test -race -count=1 ./...
export SANDPORT_BIN="$PWD/dist/bin/sandport-bun"
SANDBOX_DOCKER_TEST=1 SANDBOX_TEST_IMAGE=caddy:2.10.2-alpine bun test ./tests/*.test.ts
for implementation in go bun bytecode aot trim rust; do
  SANDPORT_BIN="$PWD/dist/bin/sandport-$implementation" bun test ./tests/api.test.ts
  SANDPORT_BIN="$PWD/dist/bin/sandport-$implementation" bun tests/sdk.ts
done
```

For a 16 MiB binary transfer over loopback HTTPS, run `python3 tests/https.py` with `SANDPORT_BIN` set. It uses OpenSSL to create a temporary certificate and Python 3 with requests to verify it.

The optional Kortix checks use a separate CompanyOS source tree and its compiled Linux agent. Set `COMPANYOS` to the root containing `apps`. Run once with each `SANDPORT_BIN`. The provider test substitutes configuration, logging and two database lookups. The agent test requires Python 3 and requests, and uses the Debian userspace of a cached image without starting Redis.

```sh
KORTIX_API_SRC="$COMPANYOS/apps/api/src" bun test ./tests/kortix.ts
docker pull redis:8
KORTIX_AGENT_BIN="$COMPANYOS/apps/kortix-sandbox-agent-server/dist/kortix-agent" \
KORTIX_ENTRYPOINT="$COMPANYOS/apps/sandbox/entrypoint.sh" python3 tests/agent.py
```

The agent test uses a minimal image, generated credentials and a dummy model address. It checks private access, UID 1000, runtime readiness and workspace persistence across restart. It does not exercise a live model, full desktop or production deployment.

## Performance and stress checks

Use an otherwise idle test host and the six executables from `bun run build:variants`. The servers run one at a time on loopback with separate temporary storage and disposable credentials. The Docker suite uses the cached Caddy image. The order rotates once each round so every build runs once in each position. The capacity test fills 64 local slots, checks the next 16 refusals, retries while full, drains, fills again and checks deleted IDs.

```bash
docker pull caddy:2.10.2-alpine
mkdir -p dist/matrix
builds=()
for name in go bun bytecode aot trim rust; do
  builds+=("--$name" "dist/bin/sandport-$name")
done
bun tests/capacity.ts "${builds[@]}" > dist/matrix/capacity.json
for backend in docker local; do
  bun tests/bench.ts "${builds[@]}" --backend "$backend" --repetitions 6 > "dist/matrix/$backend.json"
done
bun scripts/results.ts > dist/matrix/measurements.csv
```

To validate the published results and regenerate their CSV without running the workloads, use `bun scripts/results.ts docs > dist/matrix/replayed.csv` after creating the output directory.

Throughput counts successfully validated operations per second. A file operation writes and reads back 64 KiB, and a lifecycle operation creates and deletes a sandbox. Percentiles use successful operations. CPU and memory describe the main server process only. Docker, helper processes, clients and guests consume additional resources. The measurements describe short bursts on this host and do not establish production capacity.

## License

MIT. This independent project is unaffiliated with Kortix and Platinum. The test clients, external images and Kortix agent retain their own licenses.
