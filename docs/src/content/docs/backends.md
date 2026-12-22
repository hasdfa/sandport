---
title: Backends
description: Compare Docker and local Linux, check host requirements, and run Sandport without Docker.
---

**Choose Docker for Kortix.** Use local mode for trusted, offline development. The `--backend` flag selects one backend for the whole server. API requests cannot switch backends or mount arbitrary host paths.

:::caution[Use a dedicated host for trusted projects]
Docker and local sandboxes share the host kernel. Neither isolates hostile tenants. Keep the API private and protect the Docker daemon. An internal bridge can still reach services on the host.
:::

## Compare Docker and local Linux

| Feature | Docker | Local |
| --- | --- | --- |
| Host | Linux with a local Docker Engine and CLI | Linux 5.11+, non-root user, unprivileged user namespaces and merged `/usr` |
| Isolation | One container and bridge per sandbox | New Linux namespaces for each command |
| Files | Container filesystem and optional named volumes | Only `/workspace` persists |
| Network | Internal bridge by default. Enable egress with `--internet`. | Offline |
| Services | Image entrypoint, template builds, private previews and drives | Terminal, processes and file tools |
| Limits | Defaults to 2 CPUs, 4 GiB RAM and 512 processes. Up to 8 CPUs and 16 GiB RAM. | No cgroup resource limits |

## How Sandport talks to Docker

Sandport reuses connections to the local Docker Engine Unix socket and keeps a guest channel open for commands and file transfers. Keep the Docker CLI installed for terminals, background processes, file watches and builds.

Docker events refresh sandbox state. While connected, Sandport can reuse an inspection for up to two seconds. Lifecycle changes and private previews check Docker directly. Sandport also checks all sandboxes at startup and every ten seconds.

## Run without Docker

After downloading the release, use these commands in place of step 2 of the [quick start](/sandport/quick-start/). Stop any previous server on the same port first.

```bash
export SANDPORT_KEY="$(openssl rand -hex 32)"
./sandport --backend local --data ./sandport-data-local &
server_pid=$!
```

If namespace creation fails, Sandport refuses to run the command. Continue with [workspace verification](/sandport/quick-start/#verify-the-workspace). The same script works on both backends.

## Experimental backends

Sandport also supports rootless `podman`, Docker with `gvisor` and `docker-remote` over SSH. Podman and remote Docker lack private previews. Remote Docker also excludes volumes and builds. Check the [requirements and operating guide](/sandport/operations/) before selecting one.
