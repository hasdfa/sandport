---
title: Isolation and untrusted code
description: Compare the isolation each Sandport backend gives, set up a host for untrusted code, and see what Sandport leaves to you.
---

**To run code you do not trust, use Kata with the host egress filter.** Use gVisor with the same filter on hosts without KVM. Docker and local mode share the host kernel, so keep them for code you trust.

You need both parts. The backend separates the sandbox from the host kernel. The filter stops ordinary network traffic from reaching the host, private networks and cloud metadata, which a virtual machine alone does not prevent.

:::caution[Kata and gVisor support is experimental]
CI runs both on x86-64 with Docker Engine 28. ARM64 is unverified, and no independent security audit has been done. Test your own images and workloads on the host you plan to use.
:::

## Choose a backend

| Backend | What separates a sandbox from the host | Needs | Use it for |
| --- | --- | --- | --- |
| [Kata](/sandport/backends/#kata-experimental) | A virtual machine with its own Linux kernel | KVM | Untrusted code |
| [gVisor](/sandport/backends/#gvisor-experimental) | A userspace kernel that handles the sandbox's system calls | Docker with `runsc` | Untrusted code on hosts without KVM |
| Docker | Namespaces, cgroups and a reduced privilege set on the host kernel | Docker | Your own projects, Kortix template builds |
| Podman | The same mechanisms, run by an unprivileged host user | Rootless Podman | Trusted code without a root daemon |
| Local | Linux namespaces on the host kernel, with no resource limits | Linux 5.11+ | Offline development |

Every backend needs Linux 5.6 or later on the host that runs Sandport.

Remote Docker has the isolation of the Docker daemon it connects to. The network filter covers only Docker, gVisor and Kata on a local rootful Docker Engine. It does not cover Podman, local mode, rootless Docker or remote Docker.

### Kata

**Pros**
- A Linux kernel exploit inside the sandbox compromises the guest kernel. Reaching the host also takes an escape from the virtual machine.
- Workloads run on a real Linux kernel, so system call compatibility is close to an ordinary VM.
- The VM's memory and CPU limits contain a runaway process tree. Sandport's 512-process limit does not apply inside the VM.

**Cons**
- The host needs hardware virtualization. Many VPS plans do not offer it.
- Each sandbox also uses CPU and memory for its VM. Sandport's `--max-cpu` and `--max-memory-mb` do not count that overhead, so leave headroom.
- Live mounts, warm pools and `--disk-quota-gb` are unavailable. Load the `--image` onto the host in advance.
- The network appears shortly after the guest starts, 20 to 75 ms later in our CI measurements. An image entrypoint that connects immediately should retry.
- The VM monitor, the Kata shim and the shared file system are still exposed to the guest. Kata 4.5.0 fixed [several security issues](https://github.com/kata-containers/kata-containers/security/advisories), so do not run an older version.

### gVisor

**Pros**
- It works without KVM, including on most VPS hosts.
- Most system calls are handled by gVisor's own kernel, which leaves far less of the host kernel exposed than Docker does.
- Private previews and named volumes work as they do with Docker.

**Cons**
- gVisor still runs on the host kernel and uses a limited set of its system calls. It is a smaller target than Docker, but a different boundary from a VM.
- Some programs need system calls or kernel features that gVisor lacks. Check its [compatibility guide](https://gvisor.dev/docs/user_guide/compatibility/).
- Programs that make many system calls or do heavy file I/O can run slower.
- Live mounts and warm pools are unavailable. `--disk-quota-gb` is accepted, but CI does not test that it is enforced under gVisor.

### Docker

**Pros**
- It has the best image compatibility and every Sandport feature, including template builds, live mounts and warm pools.
- Sandboxes [run with few privileges](/sandport/operations/#sandbox-container-privileges) and Docker's default seccomp and AppArmor profiles where the host supports them.

**Cons**
- Every sandbox uses the host kernel. One exploitable kernel bug can expose the host and every other sandbox.
- `--builds` runs submitted Dockerfiles on that same kernel, with the builder's own network access.

## Build untrusted Dockerfiles

In v1.3.0 and later, `--builds` with Kata or gVisor runs each submitted Dockerfile in its own disposable guest. A `RUN` step sees the guest's kernel, not the host's. Earlier versions refuse builds with Kata and build on the host kernel with gVisor.

For each build, Sandport:

1. Starts a guest with BuildKit. It is not privileged and has no Docker socket or service key. Its files stay in memory, so only the finished image reaches the host's disk.
2. Gives it the same network rules as an online sandbox, including the egress filter and `--sandbox-dns`. Without `--internet` it has no network, so only `FROM scratch` can work.
3. Checks the finished image: layer digests, total size and archive entries that would expand on disk.
4. Discards the tags, labels, history and `ONBUILD` instructions in the image and gives it a new Sandport tag. A build cannot replace another template.
5. Deletes the guest and everything in it. Stopping Sandport ends running builds, and their templates become `failed`. Removing a busy Kata guest takes about 10 seconds, so stopping or restarting can take that much longer.

In v1.4.0 and later, `GET /v1/templates/{id}` returns the last 64 KiB of a failed build's output in `build_logs`. Earlier versions return only a short reason. Sandport stores that log with the template until you delete it. A `RUN` step can print secrets, and the text comes from the Dockerfile's author, so escape it before you show it on a web page.

**Pros**
- Users can bring their own Dockerfiles without a second machine.
- A kernel exploit in a `RUN` step meets the same boundary as one in a sandbox.
- Builds share no cache, so one tenant cannot poison or read another tenant's layers.

**Cons**
- Every build downloads its base image and starts from nothing. In our CI, a Node.js image with ffmpeg and a PostgreSQL client took about 95 seconds with Kata and 122 with gVisor.
- Build files live in memory. A build uses up to `--build-memory-mb`, 8 GiB by default, and up to two run at once. The finished, uncompressed image must fit in that limit too, counting 4 KiB extra for each file and folder.
- Docker on the host still unpacks the finished layers and applies `from-patch` uploads. Both handle untrusted files without running them. Keep Docker up to date.
- Private base images are not supported.
- The build log appears only after a build fails. You cannot follow a running build.

Load the BuildKit image once, then add the flag. Sandport never downloads it by itself, and prints this command if it is missing:

```bash
docker pull moby/buildkit:v0.35.2@sha256:806a47f64ca083ba5729962932a9a5221cce2caf09948e20e671161835091f0c
```

`--build-cpu` and `--build-memory-mb` set the size of a build. Builds count toward `--max-cpu` and `--max-memory-mb`, and a build that does not fit gets `409 capacity`. Leave room for them when you set those limits.

## Set up a host for untrusted code

1. **Use a dedicated machine.** Do not keep other services, credentials or data on it. Keep the kernel, Docker, and Kata or gVisor up to date. The network filter needs Docker Engine 26 or newer.
2. **Install and check the runtime.** Follow the steps for [Kata](/sandport/backends/#install-and-verify-kata) or [gVisor](/sandport/backends/#install-and-verify-runsc).
3. **Install the egress filter** for a dedicated address range. Pick a range that overlaps no existing network or route. It must not contain the address you administer the host from, because the filter blocks that range from reaching the host and could cut off SSH. The first command only checks the rules.

   ```bash
   subnet=10.247.96.0/24
   sandport firewall --docker-subnet "$subnet" | sudo nft -c -f - &&
   sudo sandport firewall --docker-subnet "$subnet" --apply
   ```

   Then [make the filter survive reboots and firewall reloads](/sandport/networking/#keep-the-filter-through-firewall-reloads-and-reboots).

4. **Start Sandport with the startup check.** First set `SANDPORT_KEY` to a random secret of at least 24 characters, load the sandbox image, and create the data directory with mode `0700`, owned by the service user. For gVisor, change `kata` to `gvisor` in both the flag and the data path. Set limits that fit the machine.

   ```bash
   sandport serve --backend kata --data /var/lib/sandport-kata \
     --docker-subnet "$subnet" --require-egress-filter \
     --max-sandboxes 20 --max-cpu 16 --max-memory-mb 32768
   ```

   Add `--internet --sandbox-dns 1.1.1.1` only if sandboxes need the public Internet. Add `--builds` after you [load the BuildKit image](#build-untrusted-dockerfiles) if users bring their own Dockerfiles. Leave out `--allow-setuid`.

5. **Alert on the filter.** Sandport checks it only at startup. If the `sandport_egress` table disappears later, running sandboxes are exposed at once.

Sandport refuses to start if the runtime or the filter fails its check. It never falls back to a weaker backend.

One kind of container uses Docker's `runc` even with gVisor and Kata: the [helper that deletes files of root guests](/sandport/volumes/#guests-that-run-as-another-user). It runs only Sandport's own code, never a guest's, and sees only the folder it deletes.

## What to handle yourself

- **Tenant access.** Sandport has one service key, and it controls every sandbox and volume. Keep the API on a private network behind your own service. Authenticate users there, check which sandbox and volume each one may use, and never send the key to a client or a sandbox.
- **Connection and request limits.** Sandport does not cap connections and cannot tell tenants apart. Put a proxy that limits connections in front, with an idle timeout for upstream connections below 120 seconds. Rate-limit upload URL requests (`POST /v1/templates/from-build/presign`) for each user, or one tenant can use up the shared upload slots. [Proxy settings](/sandport/operations/#start-and-monitor)
- **Image storage.** Finished templates stay on the host until you delete them. Limit how many builds and templates each tenant may keep.
- **Disk space.** Kata has no limit on a sandbox's writable layer. gVisor accepts `--disk-quota-gb` on overlay2 with XFS project quotas, but test on your host that it is enforced. `--volume-quota` covers API writes, not files written inside a sandbox. Use file system quotas and monitor free space, or one tenant can fill the disk for everyone.
- **Internet abuse.** With `--internet`, a sandbox can reach any public address. A create request can only turn Internet access off for its sandbox. There are no hostname rules, bandwidth limits or per-sandbox allowlists, and `firewall --allow` exceptions apply to every sandbox. Apply finer controls upstream.
- **Secrets.** Code in a sandbox can read its environment and files. Pass short-lived credentials limited to that tenant.
- **Shared volumes.** A volume mounted into two sandboxes is a channel between them. Do not share a writable volume or package cache between tenants. Put common tools in the image and shared files on a read-only mount.
- **Previews.** Sandport serves every preview from the API's own address at `/preview/{id}/{port}` and passes browser cookies through to the sandbox. Opened directly, previews of different tenants share cookies and browser storage. Put a proxy in front that exposes only `/preview/` and gives each tenant a separate hostname, on a domain with no login cookies. Preview tokens need no service key and last 24 hours by default, so treat them as credentials.
- **Hardware side channels.** Sandboxes share physical CPUs. Use separate hosts for tenants that need stronger separation than that.

## What CI checks

CI installs real Kata and gVisor on x86-64 and tests them through the Sandport API, in the [Isolation](https://github.com/hasdfa/sandport/actions/workflows/isolation.yml) and [Network](https://github.com/hasdfa/sandport/actions/workflows/network.yml) workflows. The Docker privilege check runs in the [CI](https://github.com/hasdfa/sandport/actions/workflows/ci.yml) workflow.

| Check | Kata | gVisor | Docker |
| --- | --- | --- | --- |
| Sandbox reports a different kernel from the host | Yes | Yes | Shares the host kernel |
| Reduced privileges confirmed inside the sandbox | Yes | Yes | Yes |
| With `--internet`, the host, a peer sandbox, a private network and a simulated metadata service are reachable without the filter and blocked with it | Yes | Yes | Yes |
| Public Internet, DNS and private previews still work with the filter | Yes | Yes | Yes |
| A submitted Dockerfile builds under the guest kernel, and its tags, labels and `ONBUILD` do not reach the host | Yes | Yes | Builds on the host kernel |
| A build reaches the public Internet, and is blocked from the same private targets as a sandbox | Yes | Yes | Not filtered |
| An interrupted build is removed at the next start | Yes | Yes | Not checked |
| Startup refused when the filter is missing or covers a narrower range | Yes | Yes | Yes |

For the peer sandbox check, CI first removes Docker's own separation between bridges so that the result depends on the filter.

These tests confirm the setup. They do not attempt kernel, gVisor or virtual machine escapes. CI does not cover ARM64, a full host reboot, performance or the VM overhead.
