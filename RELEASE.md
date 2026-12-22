Sandport v1.2.0 adds a setup for running untrusted code. Each sandbox can run in its own Kata virtual machine or under gVisor, behind a host filter that blocks access to the host, private networks and cloud metadata. Kata and gVisor support is experimental.

## Before you upgrade

**`sudo` stops working by default in new sandboxes created from image templates.** They now run with no-new-privileges and eight capabilities. Raw-socket `ping` and `chroot` are affected too. Test your images first. An operator can restore setuid tools with `--allow-setuid`. [Image compatibility](https://github.com/hasdfa/sandport/blob/v1.2.0/docs/operations.md#image-compatibility)

Existing sandboxes keep their old privileges until you replace them. Deleting a sandbox destroys data in volumes declared by its Dockerfile, so [export that data first](https://github.com/hasdfa/sandport/blob/v1.2.0/docs/operations.md#replace-containers-without-losing-volume-data).

Stop sandboxes through the API and make a verified offline backup with the old executable. Follow the [upgrade and rollback guide](https://github.com/hasdfa/sandport/blob/v1.2.0/docs/operations.md#upgrade-to-v120).

## What changed since v1.1.0

- **Kata virtual machines.** `--backend kata` gives each sandbox its own Linux kernel on hosts with KVM. Sandport refuses to start if Kata does not work and never falls back to a weaker runtime. [Set up Kata](https://hasdfa.github.io/sandport/backends/#kata-experimental)
- **Host egress filter.** `sandport firewall` installs nftables rules for Docker, gVisor and Kata sandboxes. Public Internet access and private previews keep working. `--require-egress-filter` stops the server from starting without the rules. The filter is off by default and needs Docker Engine 26 or newer. [Set up the filter](https://hasdfa.github.io/sandport/networking/)
- **Fewer privileges for every sandbox** on Docker, gVisor, Kata and Podman.
- **DNS for online sandboxes.** `--sandbox-dns` chooses the resolvers. New online gVisor sandboxes now use the host's upstream resolvers by default.
- **Isolation guide.** Compare the pros and cons of each backend, set up a host for untrusted code and see what Sandport leaves to you. [Read the guide](https://hasdfa.github.io/sandport/isolation/)

## Limits

- Kata and gVisor are tested in CI on x86-64 with Docker Engine 28. ARM64 is unverified for both.
- Kata does not support template builds, live mounts, warm pools or writable-layer disk quotas. Its virtual machines use memory and CPU beyond Sandport's reservations.
- Sandport checks the egress filter only at startup. Monitor the rules while sandboxes run.
- One service key controls every sandbox. Keep the API private behind a service that authenticates your users.

## Install

Download the archive for your Linux architecture and verify it against [SHA256SUMS](https://github.com/hasdfa/sandport/releases/download/v1.2.0/SHA256SUMS). Extract each component in its own directory.

| Component | Linux x86-64 | Linux ARM64 |
| --- | --- | --- |
| [Server quick start](https://hasdfa.github.io/sandport/quick-start/) | [Server archive](https://github.com/hasdfa/sandport/releases/download/v1.2.0/sandport-v1.2.0-x86_64-unknown-linux-musl.tar.gz) | [Server archive](https://github.com/hasdfa/sandport/releases/download/v1.2.0/sandport-v1.2.0-aarch64-unknown-linux-musl.tar.gz) |
| [Optional dashboard](https://github.com/hasdfa/sandport/blob/v1.2.0/dashboard/README.md#prebuilt-linux-archive) | [Dashboard archive](https://github.com/hasdfa/sandport/releases/download/v1.2.0/sandport-dashboard-v1.2.0-x86_64-unknown-linux-musl.tar.gz) | [Dashboard archive](https://github.com/hasdfa/sandport/releases/download/v1.2.0/sandport-dashboard-v1.2.0-aarch64-unknown-linux-musl.tar.gz) |

The [server image](https://hasdfa.github.io/sandport/container/) is `ghcr.io/hasdfa/sandport:1.2.0`.
