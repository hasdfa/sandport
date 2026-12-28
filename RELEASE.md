Sandport v1.5.0 protects stored volume data and keeps one sandbox from blocking the others. It fixes three data-loss bugs and about 40 ways to crash, stall or fill a shared server. **Upgrade if you run code you do not trust.** Kata and gVisor support is experimental.

## Before you upgrade

1. **Check your kernel.** Every backend now needs Linux 5.6 or later. Sandport refuses to start on an older one, before it touches any data. Ubuntu 20.04 with its original kernel and RHEL 8 are too old.
2. **Check your proxy.** Sandport closes connections without a request after 120 seconds, so set the proxy's upstream idle timeout below that. Sandport does not cap connections or tell your users apart. The proxy must limit connections, and your service must limit template upload URLs and parallel transfers per user.
3. **Prepare clients for new limits.** They must handle `429` with `Retry-After`, `408` for stalled uploads and `502 reply_refused`. Terminal clients must answer WebSocket pings, as browsers do.
4. **Check the service user.** If guests write to volumes as root and Sandport does not run as root, it [cannot delete their folders](https://hasdfa.github.io/sandport/volumes/#guests-that-run-as-another-user).

Stop sandboxes through the API and make a verified offline backup with the old executable. Then follow the [upgrade and rollback guide](https://github.com/hasdfa/sandport/blob/v1.5.0/docs/operations.md#upgrade-to-v150).

## Fixed

**Stored data**
- A power loss could leave a file empty after its upload had succeeded. Sandport now flushes uploads, snapshots and deletions to disk before it reports success. Writes can be slower.
- Volume history could keep an older copy of a file that a guest wrote during a commit. The first commit on each volume after the upgrade checks every file.
- A failed or conditional API write could overwrite a file that a guest had just saved. The guest's file now stays.
- A guest could make backups that verified but could not be restored.

**Shared servers**
- Deeply nested folders in a volume or workspace could crash the server when it deleted them.
- Guest replies, uploads and long file lists could exhaust server memory.
- Stalled uploads, unused upload URLs, slow volume work and frozen guests could block other users.
- Silent connections could stop the server from accepting new ones.
- A small image layer could fill the host's disk with folders.

**Recovery**
- One corrupt record, a deleted shared folder or a stuck build no longer stops startup.
- Sandboxes can be deleted when the disk is full.
- Containers and networks that Docker finishes creating after a timeout or crash are removed.
- PostgreSQL releases the lock of a dead server after about a minute instead of up to two hours.

**Previews and terminals**
- Previews work over HTTP/2, and Vite's hot reload works behind a proxy that sends the token in a header.
- Large terminal output no longer closes the terminal.

## Changed limits and responses

| What | Limit | Response |
| --- | --- | --- |
| Commands and file operations per sandbox | 32 at once | `429 rate_limited` |
| Server memory for them | 192 MiB per sandbox, `--guest-memory-mb` in total (1024) | `429 rate_limited`, or `502 reply_refused` if a command already ran |
| Open preview requests per sandbox | 256 | `429 preview_busy` |
| Request body without data | 120 seconds | `408 request_timeout` |
| Volume upload | 30 minutes | `408 request_timeout` |
| Template uploads | 256 pending URLs, 4 started | `429 rate_limited` |
| One environment variable, except with the local Docker API and local mode | 65,535 bytes | `413 invalid_env` |
| Volume that is being restored or deleted | | `409 volume_busy` |
| File that changes during a volume commit | | `409 file_changed` |
| Path names in one volume | 64 MiB | `413 volume_too_large` |

Image health checks no longer run in new sandboxes. On the Docker backend, a template image with a configuration above 256 KiB is refused. Templates can briefly be `deleting`, and a live mount can be `failed` after a restart.

## Limits

- Six or more busy sandboxes can use up the shared guest memory. Others then get `429` until it is free.
- `--disk-quota-gb` does not cover data in image `VOLUME`s. Use file system quotas as well.
- Pausing a sandbox ends processes started through the API.
- Kata and gVisor are tested in CI on x86-64 with Docker Engine 28. ARM64 is unverified for both.
- Sandport has not had an external security audit.
- One service key controls every sandbox. Keep the API private behind a service that authenticates your users.

## Install

Download the archive for your Linux architecture and verify it against [SHA256SUMS](https://github.com/hasdfa/sandport/releases/download/v1.5.0/SHA256SUMS). Extract each component in its own directory.

| Component | Linux x86-64 | Linux ARM64 |
| --- | --- | --- |
| [Server quick start](https://hasdfa.github.io/sandport/quick-start/) | [Server archive](https://github.com/hasdfa/sandport/releases/download/v1.5.0/sandport-v1.5.0-x86_64-unknown-linux-musl.tar.gz) | [Server archive](https://github.com/hasdfa/sandport/releases/download/v1.5.0/sandport-v1.5.0-aarch64-unknown-linux-musl.tar.gz) |
| [Optional dashboard](https://github.com/hasdfa/sandport/blob/v1.5.0/dashboard/README.md#prebuilt-linux-archive) | [Dashboard archive](https://github.com/hasdfa/sandport/releases/download/v1.5.0/sandport-dashboard-v1.5.0-x86_64-unknown-linux-musl.tar.gz) | [Dashboard archive](https://github.com/hasdfa/sandport/releases/download/v1.5.0/sandport-dashboard-v1.5.0-aarch64-unknown-linux-musl.tar.gz) |

The [server image](https://hasdfa.github.io/sandport/container/) is `ghcr.io/hasdfa/sandport:1.5.0`.
