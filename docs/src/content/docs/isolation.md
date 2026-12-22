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

Remote Docker has the isolation of the Docker daemon it connects to. The network filter does not cover it.

### Kata

**Pros**
- A Linux kernel exploit inside the sandbox compromises the guest kernel. Reaching the host also takes an escape from the virtual machine.
- Workloads run on a real Linux kernel, so system call compatibility is close to an ordinary VM.
- The VM's memory and CPU limits contain runaway process trees.

**Cons**
- The host needs hardware virtualization. Many VPS plans do not offer it.
- Each sandbox also uses CPU and memory for its VM. Sandport's `--max-cpu` and `--max-memory-mb` do not count that overhead, so leave headroom.
- `--builds`, live mounts, warm pools and `--disk-quota-gb` are unavailable. Load images onto the host in advance.
- The VM monitor, the Kata shim and the shared file system are still exposed to the guest. Kata 4.5.0 fixed [several security issues](https://github.com/kata-containers/kata-containers/security/advisories), so do not run an older version.

### gVisor

**Pros**
- It works without KVM, including on most VPS hosts.
- Most system calls are handled by gVisor's own kernel, which leaves far less of the host kernel exposed than Docker does.
- Private previews, volumes and optional disk quotas work as they do with Docker.

**Cons**
- gVisor still runs on the host kernel and uses a limited set of its system calls. It is a smaller target than Docker, but a different boundary from a VM.
- Some programs need system calls or kernel features that gVisor lacks. Check its [compatibility guide](https://gvisor.dev/docs/user_guide/compatibility/).
- Programs that make many system calls or do heavy file I/O can run slower.
- `--builds` runs Dockerfiles in Docker's builder, outside gVisor. Leave it off for untrusted users.

### Docker

**Pros**
- It has the best image compatibility and every Sandport feature, including template builds, live mounts and warm pools.
- Sandboxes [run with few privileges](/sandport/operations/#sandbox-container-privileges) and Docker's default seccomp and AppArmor profiles where the host supports them.

**Cons**
- Every sandbox uses the host kernel. One exploitable kernel bug can expose the host and every other sandbox.
- `--builds` runs submitted Dockerfiles on that same kernel, with the builder's own network access.

## Set up a host for untrusted code

1. **Use a dedicated machine.** Do not keep other services, credentials or data on it. Keep the kernel, Docker, and Kata or gVisor up to date. The network filter needs Docker Engine 26 or newer.
2. **Install and check the runtime.** Follow the steps for [Kata](/sandport/backends/#install-and-verify-kata) or [gVisor](/sandport/backends/#install-and-verify-runsc).
3. **Install the egress filter** for a dedicated address range, and [make it survive reboots and firewall reloads](/sandport/networking/#keep-the-filter-through-firewall-reloads-and-reboots).

   ```bash
   subnet=10.247.96.0/24
   sudo sandport firewall --docker-subnet "$subnet" --apply
   ```

4. **Start Sandport with the startup check.** Change `kata` to `gvisor` if the host has no KVM. Set limits that fit the machine.

   ```bash
   sandport serve --backend kata --data /var/lib/sandport-kata \
     --docker-subnet "$subnet" --require-egress-filter \
     --max-sandboxes 20 --max-cpu 16 --max-memory-mb 32768
   ```

   Add `--internet --sandbox-dns 1.1.1.1` only if sandboxes need the public Internet. Leave out `--builds` and `--allow-setuid`.

5. **Alert on the filter.** Sandport checks it only at startup. If the `sandport_egress` table disappears later, running sandboxes are exposed at once.

Sandport refuses to start if the runtime or the filter fails its check. It never falls back to a weaker backend.

## What to handle yourself

- **Tenant access.** Sandport has one service key, and it controls every sandbox and volume. Keep the API on a private network behind your own service. Authenticate users there, check which sandbox and volume each one may use, and never send the key to a client or a sandbox.
- **Image builds.** Build user-supplied Dockerfiles on a separate, disposable machine and load the finished images. Isolated builds are not part of Sandport.
- **Disk space.** Kata has no limit on a sandbox's writable layer, and gVisor enforces one only with `--disk-quota-gb` on XFS. `--volume-quota` covers API writes, not files written inside a sandbox. Use file system quotas and monitor free space, or one tenant can fill the disk for everyone.
- **Internet abuse.** With `--internet`, a sandbox can reach any public address. Sandport has no hostname rules, bandwidth limits or per-sandbox network policy. Apply those upstream.
- **Secrets.** Code in a sandbox can read its environment and files. Pass short-lived credentials limited to that tenant.
- **Shared volumes.** A volume mounted into two sandboxes is a channel between them. Do not share a writable volume or package cache between tenants. Put common tools in the image and shared files on a read-only mount.
- **Previews.** Preview URLs share one origin. Serve them from a domain that has no login cookies.
- **Hardware side channels.** Sandboxes share physical CPUs. Use separate hosts for tenants that need stronger separation than that.

## What CI checks

The [Isolation](https://github.com/hasdfa/sandport/actions/workflows/isolation.yml) and [Network](https://github.com/hasdfa/sandport/actions/workflows/network.yml) workflows install real Kata and gVisor on x86-64 and test them through the Sandport API.

| Check | Kata | gVisor | Docker |
| --- | --- | --- | --- |
| Sandbox reports a different kernel from the host | Yes | Yes | Shares the host kernel |
| Reduced privileges confirmed inside the sandbox | Yes | Yes | Yes |
| Host, peer sandbox, private network and metadata reachable without the filter, blocked with it | Yes | Yes | Yes |
| Public Internet, DNS and private previews still work with the filter | Yes | Yes | Yes |
| Startup refused when the filter is missing or covers a different range | Yes | Yes | Yes |

These tests confirm the setup. They do not attempt kernel, gVisor or virtual machine escapes. CI does not cover ARM64, a full host reboot, performance or the VM overhead.
