Sandport v1.1.0 adds an optional web dashboard, a volume inventory and new controls for local Docker. The sandbox server still runs as one Linux executable with SQLite by default or PostgreSQL by configuration.

## What changed since v1.0.0

- Manage sandboxes in a private [operator dashboard](https://github.com/hasdfa/sandport/blob/v1.1.0/dashboard/README.md). Open a terminal, edit text files, inspect logs and monitor resource usage. The dashboard runs separately and keeps the Sandport key on the server.
- Find attached and detached volumes with [`GET /v1/volumes`](https://github.com/hasdfa/sandport/blob/v1.1.0/docs/volumes.md#find-a-volume). The Platinum SDK can page through the results.
- Local Docker reuses Engine connections and guest channels for commands and files. Docker events update sandbox state. Metrics refresh on demand, with `ts` indicating the sample time. Keep the Docker CLI installed. Set `SANDPORT_DOCKER_CLI=1` to use the previous transport.
- Optionally reserve one single-use default sandbox with `--warm-pool 1` or assign a dedicated private bridge range with `--docker-subnet`. Both are off by default. Review [capacity and networking requirements](https://github.com/hasdfa/sandport/blob/v1.1.0/docs/operations.md#tune-local-docker) first.

## Install

Download the archive for your Linux architecture and verify it against [SHA256SUMS](https://github.com/hasdfa/sandport/releases/download/v1.1.0/SHA256SUMS). Extract each component in its own directory.

| Component | Linux x86-64 | Linux ARM64 |
| --- | --- | --- |
| [Server quick start](https://hasdfa.github.io/sandport/#quick-start) | [Server archive](https://github.com/hasdfa/sandport/releases/download/v1.1.0/sandport-v1.1.0-x86_64-unknown-linux-musl.tar.gz) | [Server archive](https://github.com/hasdfa/sandport/releases/download/v1.1.0/sandport-v1.1.0-aarch64-unknown-linux-musl.tar.gz) |
| [Optional dashboard](https://github.com/hasdfa/sandport/blob/v1.1.0/dashboard/README.md#prebuilt-linux-archive) | [Dashboard archive](https://github.com/hasdfa/sandport/releases/download/v1.1.0/sandport-dashboard-v1.1.0-x86_64-unknown-linux-musl.tar.gz) | [Dashboard archive](https://github.com/hasdfa/sandport/releases/download/v1.1.0/sandport-dashboard-v1.1.0-aarch64-unknown-linux-musl.tar.gz) |

The [server image](https://hasdfa.github.io/sandport/#container) is `ghcr.io/hasdfa/sandport:1.1.0`. The dashboard archive includes its web assets. Keep both services private on a dedicated host for trusted projects. Every dashboard operator can run commands.

## Upgrade and compatibility

**Before upgrading**, stop running and paused containers through the API, stop Sandport and make a verified offline backup with the old executable. Preserve the absolute paths, key, backend and database. Follow the [upgrade and rollback guide](https://github.com/hasdfa/sandport/blob/v1.1.0/docs/operations.md#upgrade-to-v110).

The [compatibility checklist](https://github.com/hasdfa/sandport/blob/v1.1.0/docs/compatibility.csv) covers 77 supported or partially supported Docker operations and 39 for local Linux. Automated client checks use Platinum SDK 0.13.7. Sandport shares the host kernel and does not provide microVM isolation or durable RAM snapshots.
