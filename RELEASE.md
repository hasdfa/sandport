Sandport v1.3.0 lets untrusted users bring their own Dockerfiles. With Kata or gVisor, each submitted Dockerfile builds in a disposable guest instead of on the host. Kata and gVisor support is experimental.

## Before you upgrade

**gVisor with `--builds` needs a new image.** Run this on the host first, or Sandport refuses to start:

```bash
docker pull moby/buildkit:v0.35.2@sha256:806a47f64ca083ba5729962932a9a5221cce2caf09948e20e671161835091f0c
```

Builds under gVisor now reserve 2 CPUs and 8 GiB of memory each by default, and need `--internet` to download a base image. Docker and Podman builds work as before.

Stop sandboxes through the API and make a verified offline backup with the old executable. Follow the [upgrade and rollback guide](https://github.com/hasdfa/sandport/blob/v1.3.0/docs/operations.md#upgrade-to-v130). From v1.1.0 or earlier, also read the [v1.2.0 notes](https://github.com/hasdfa/sandport/releases/tag/v1.2.0): `sudo` stops working by default in new sandboxes.

## What changed since v1.2.0

- **Isolated builds.** `--builds` now works with Kata, and no longer runs Dockerfiles on the host kernel with gVisor. A build follows the same network rules as a sandbox, including the egress filter. [Build untrusted Dockerfiles](https://hasdfa.github.io/sandport/isolation/#build-untrusted-dockerfiles)
- **Checked images.** Sandport verifies each finished image and discards its tags, labels and `ONBUILD` instructions, so a build cannot replace another template.
- **Build limits.** `--build-cpu` and `--build-memory-mb` set the size of a build. Builds count toward `--max-cpu` and `--max-memory-mb`.
- **Clean stops.** Isolated builds end when Sandport stops, and leftovers from a crash are removed at the next start.

## Limits

- Kata and gVisor are tested in CI on x86-64 with Docker Engine 28. ARM64 is unverified for both.
- Docker on the host still unpacks finished images. Keep it up to date.
- Isolated builds share no cache, do not support private base images and return no build log on failure.
- Stopping or restarting Sandport during a Kata build can take about 10 seconds longer.
- One service key controls every sandbox. Keep the API private behind a service that authenticates your users.

## Install

Download the archive for your Linux architecture and verify it against [SHA256SUMS](https://github.com/hasdfa/sandport/releases/download/v1.3.0/SHA256SUMS). Extract each component in its own directory.

| Component | Linux x86-64 | Linux ARM64 |
| --- | --- | --- |
| [Server quick start](https://hasdfa.github.io/sandport/quick-start/) | [Server archive](https://github.com/hasdfa/sandport/releases/download/v1.3.0/sandport-v1.3.0-x86_64-unknown-linux-musl.tar.gz) | [Server archive](https://github.com/hasdfa/sandport/releases/download/v1.3.0/sandport-v1.3.0-aarch64-unknown-linux-musl.tar.gz) |
| [Optional dashboard](https://github.com/hasdfa/sandport/blob/v1.3.0/dashboard/README.md#prebuilt-linux-archive) | [Dashboard archive](https://github.com/hasdfa/sandport/releases/download/v1.3.0/sandport-dashboard-v1.3.0-x86_64-unknown-linux-musl.tar.gz) | [Dashboard archive](https://github.com/hasdfa/sandport/releases/download/v1.3.0/sandport-dashboard-v1.3.0-aarch64-unknown-linux-musl.tar.gz) |

The [server image](https://hasdfa.github.io/sandport/container/) is `ghcr.io/hasdfa/sandport:1.3.0`.
