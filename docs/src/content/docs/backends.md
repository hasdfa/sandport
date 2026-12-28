---
title: Backends
description: Compare Docker, local Linux, gVisor and Kata, and set up and verify the backend you choose.
---

**Choose Docker for the documented Kortix setup.** Use local mode for trusted, offline development. For code you do not trust, use Kata or gVisor and follow the [isolation guide](/sandport/isolation/). The `--backend` flag selects one backend for the whole server. Each backend uses a separate data directory. API requests cannot switch backends or mount arbitrary host paths.

:::caution[Keep the API private]
The service key grants control over all managed sandboxes. Docker and local sandboxes share the host kernel. gVisor and Kata are experimental. A sandbox on an internal bridge can still reach services on the host.
:::

## Compare Docker and local Linux

| Feature | Docker | Local |
| --- | --- | --- |
| Host | Linux 5.6+ with a local Docker Engine and CLI | Linux 5.11+, non-root user, unprivileged user namespaces and merged `/usr` |
| Isolation | One container and bridge per sandbox | New Linux namespaces for each command |
| Files | Container filesystem and optional named volumes | Only `/workspace` persists |
| Network | Internal bridge by default. Enable egress with `--internet`. | Offline |
| Services | Image entrypoint, template builds, private previews and drives | Terminal, processes and file tools |
| Limits | Defaults to 2 CPUs, 4 GiB RAM and 512 processes. Up to 8 CPUs and 16 GiB RAM. | No cgroup resource limits |

gVisor, Kata, Podman and remote Docker also need Linux 5.6 or later on the host that runs Sandport. Sandport refuses to start on an older kernel.

## How Sandport talks to Docker

With `--backend docker`, Sandport reuses connections to the local Docker Engine Unix socket and keeps a guest channel open for commands and file transfers. Keep the Docker CLI installed for terminals, background processes, file watches and builds.

Docker events refresh sandbox state. While connected, Sandport can reuse an inspection for up to two seconds. Lifecycle changes and private previews check Docker directly. Sandport also checks all sandboxes at startup and every ten seconds.

## Run without Docker

After downloading the release, use these commands in place of step 2 of the [quick start](/sandport/quick-start/). Stop any previous server on the same port first.

```bash
export SANDPORT_KEY="$(openssl rand -hex 32)"
./sandport --backend local --data ./sandport-data-local &
server_pid=$!
```

If namespace creation fails, Sandport refuses to run the command. Continue with [workspace verification](/sandport/quick-start/#verify-the-workspace). The same script works with the default template on Docker and local Linux.

## gVisor (experimental)

Choose gVisor when you want a userspace kernel to handle sandbox system calls and your host lacks KVM. Sandport launches each sandbox through `runsc`, which still uses the host kernel. Check application compatibility with gVisor’s Linux system call implementation. gVisor keeps create-time volume mounts and private previews. With `--builds`, submitted Dockerfiles [build in their own gVisor guest](/sandport/isolation/#build-untrusted-dockerfiles) in v1.3.0 and later.

### Install and verify runsc

Use a dedicated x86-64 Linux host with a rootful local Docker Engine and its CLI, GNU tar with zstd, and the default Docker context or a Unix socket in `DOCKER_HOST`. The isolation workflow used Docker Engine 28.0.4 and gVisor `release-20261222.0`. In a writable directory on a fresh host, download the verified archive and install `runsc` with its sidecars. Keep the `gvisor-bin` directory beside `runsc`.

```bash
curl -fL https://github.com/google/gvisor/releases/download/release-20261222.0/gvisor-x86_64.tar.zstd -o runsc.tar.zst &&
printf '%s\n' 'e4423520273a343a3ad51b3147036999553facaec9a06fdf1039282d868b6496  runsc.tar.zst' | sha256sum --check &&
sudo tar --zstd -xf runsc.tar.zst -C /usr/local/bin runsc gvisor-bin
```

Merge this runtime entry into `/etc/docker/daemon.json`, keeping the existing settings and default runtime.

```json
{
  "runtimes": {
    "runsc": { "path": "/usr/local/bin/runsc" }
  }
}
```

Apply the configuration on the dedicated host. The last command prints `4.19.0-gvisor` with the tested build. Sandport checks the runtime registration at startup and checks each container’s runtime before starting it.

```bash
sudo dockerd --validate --config-file=/etc/docker/daemon.json &&
sudo systemctl restart docker &&
docker pull alpine:3.22 &&
docker run --rm --runtime=runsc --network=none --entrypoint uname alpine:3.22 -r
```

[gVisor installation documentation](https://gvisor.dev/docs/user_guide/install/) · [gVisor Linux compatibility](https://gvisor.dev/docs/user_guide/compatibility/)

## Kata (experimental)

Choose Kata when each sandbox needs a separate Linux guest kernel and your host can run KVM guests. Kata starts a QEMU VM for each sandbox. It needs hardware virtualization. The VM uses host CPU and memory in addition to the sandbox reservation, outside the `--max-cpu` and `--max-memory-mb` admission limits. Kata does not apply Sandport’s 512-process setting inside the VM. Guest PID limits may still apply. With `--builds`, submitted Dockerfiles [build in their own virtual machine](/sandport/isolation/#build-untrusted-dockerfiles) in v1.3.0 and later. Preload a trusted image and set `--image`. ARM64 is unverified.

### Install and verify Kata

Use a dedicated x86-64 Linux host with a rootful local Docker Engine and CLI, a working `/dev/kvm` accessible to the runtime, and GNU tar with zstd. If the host is itself a VM, its provider must expose nested virtualization. The isolation workflow used Docker Engine 28.0.4 and Kata Containers 4.5.0 with QEMU. Install the tested `kata-go-static` archive on a fresh host and put `containerd-shim-kata-v2` on containerd’s `PATH`. Sandport selects the fully qualified Docker runtime `io.containerd.kata.v2`.

```bash
test -c /dev/kvm &&
curl -fL https://github.com/kata-containers/kata-containers/releases/download/4.5.0/kata-go-static-4.5.0-amd64.tar.zst -o kata.tar.zst &&
printf '%s\n' 'f4159b24c3057f8426f4054cec3cd3721aa6b050b0ca836a3f2e3bf64f213dcf  kata.tar.zst' | sha256sum --check &&
sudo tar --zstd -xf kata.tar.zst -C / &&
sudo ln -s /opt/kata/bin/containerd-shim-kata-v2 /usr/local/bin/containerd-shim-kata-v2
```

Compare the guest and host kernel releases. Sandport also boots a guest using the configured image before opening the API. Startup fails if the guest cannot boot or its kernel release matches the host’s. Sandport refuses a configured override unless Docker reports that it points to the Kata shim. Docker 28 and 29 omit the configured shim type from `docker info`. Use the shim on containerd’s `PATH` without an override on those versions. Each sandbox’s runtime name is checked before it starts.

```bash
docker pull alpine:3.22 &&
guest_kernel=$(docker run --rm --runtime=io.containerd.kata.v2 --network=none --entrypoint uname alpine:3.22 -r) &&
host_kernel=$(uname -r) &&
printf 'Kata guest: %s\nHost: %s\n' "$guest_kernel" "$host_kernel" &&
test -n "$guest_kernel" && test "$guest_kernel" != "$host_kernel"
```

[Kata’s Docker setup](https://github.com/kata-containers/kata-containers/blob/4.5.0/docs/how-to/how-to-use-kata-with-docker.md) · [Docker’s runtime names](https://docs.docker.com/engine/daemon/alternative-runtimes/)

## Start and verify gVisor or Kata

Keep `runsc` and `io.containerd.kata.v2` mapped to their original implementations while sandboxes exist. Docker resolves the runtime name at container start. Restart Sandport after changing Docker runtime configuration.

[Download and verify Sandport](/sandport/quick-start/#download-and-verify-sandport) v1.2.0 or later. Run the static executable from a stable absolute path visible to Docker. Run the following in Bash from the extracted directory, which contains `sandport` and `quickstart.sh`. Use the preloaded default image and a free loopback port. Set `backend=kata` to select Kata. For a persistent installation, inject a private `SANDPORT_KEY` of at least 24 characters and reuse it across restarts.

```bash
backend=gvisor
export SANDPORT_KEY="$(openssl rand -hex 32)"
export SANDPORT_URL=http://127.0.0.1:8787
./sandport serve --backend "$backend" --data "./sandport-data-$backend" &
server_pid=$!
```

Check the backend and run the workspace test from the same shell. The script creates and deletes a disposable sandbox. Expect `Verified /workspace/hello.txt`.

```bash
curl -fsS --retry 5 --retry-connrefused "$SANDPORT_URL/healthz" | jq -e --arg backend "$backend" '.backend == $backend' &&
bash quickstart.sh
```

Run `kill "$server_pid"` when finished. The CI suite also tests stop/start with a persistent volume, whole-volume and subfolder mounts, private preview tokens, the effective CPU and memory limits, no Internet egress from the default bridge, and outbound TCP and DNS on an Internet-enabled bridge. It checks for a live runsc sentry in gVisor and a different guest kernel in Kata. [Isolation workflow](https://github.com/hasdfa/sandport/blob/main/.github/workflows/isolation.yml)

| Feature | gVisor | Kata |
| --- | --- | --- |
| Named volumes | Whole volumes or subfolders at creation | Whole volumes or subfolders at creation |
| Private HTTP previews | Yes | Yes |
| Internet access | Opt in with `--internet` | Opt in with `--internet` |
| Template builds | Opt in with `--builds`, in a disposable guest | Opt in with `--builds`, in a disposable guest |
| PID limits | Docker receives `--pids-limit=512` | Kata does not apply the 512-process setting in the guest. The VM bounds memory and CPU use. |
| Writable-layer disk quota | Requires Docker overlay2 on XFS with project quotas. Outside the isolation CI checks. | Refuses `--disk-quota-gb` |
| Dedicated bridge subnet pool and host egress filter | [Supported](/sandport/networking/) | [Supported](/sandport/networking/) |
| Live mounts and warm pools | Require `--backend docker` | Require `--backend docker` |

Both backends use an internal Docker bridge by default. For untrusted workloads, configure a dedicated `--docker-subnet`, apply the [host egress filter](/sandport/networking/) and start Sandport with `--require-egress-filter`. To enable routed access, start Sandport with `--internet`. Add `--sandbox-dns IP` once per upstream IPv4 resolver and choose addresses reachable under your host’s egress policy. Guarded online sandboxes require these explicit addresses. Without the flag, Sandport copies nameservers from `/etc/resolv.conf` or falls back to `/run/systemd/resolve/resolv.conf`. The guest can read and edit its private `/etc/resolv.conf`. Sandport copies nameservers only, so host search domains stay on the host. A missing resolver fails online provisioning. Requests with `allow_internet_access: false` can still start offline sandboxes.

## Other experimental backends

Sandport also supports rootless `podman` and `docker-remote` over SSH. Both lack private previews. Remote Docker also excludes volumes and builds. Check the [requirements and operating guide](/sandport/operations/) before selecting one.
