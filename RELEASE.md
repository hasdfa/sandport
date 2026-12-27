Sandport v1.4.0 shows why a Dockerfile failed to build. With Kata or gVisor, a failed template now returns the end of its build log. Kata and gVisor support is experimental.

## Before you upgrade

**Check who can read your templates.** A build log can contain anything the Dockerfile prints, including secrets. Sandport keeps it with the failed template until you delete that template. Escape the text before you show it on a web page.

No settings change from v1.3.0. Stop sandboxes through the API and make a verified offline backup with the old executable. Follow the [upgrade and rollback guide](https://github.com/hasdfa/sandport/blob/v1.4.0/docs/operations.md#upgrade-to-v140). From v1.2.0 or earlier, also read the [v1.3.0 notes](https://github.com/hasdfa/sandport/releases/tag/v1.3.0): gVisor with `--builds` needs a new image before you restart.

## What changed since v1.3.0

- **Build logs.** `GET /v1/templates/{id}` returns a reason and the last 64 KiB of a failed build's output in `build_logs`. This includes builds that ran out of time. [Find the cause of a failed build](https://hasdfa.github.io/sandport/troubleshooting/#a-kata-or-gvisor-template-build-fails)
- **Safe to store.** Terminal escapes and control characters are removed. Docker's own start errors, which can name paths on the host, stay out of the log.

## Limits

- The log appears only after a build fails. You cannot follow a running build.
- Docker and Podman builds still return only a short reason.
- Kata and gVisor are tested in CI on x86-64 with Docker Engine 28. ARM64 is unverified for both.
- Docker on the host still unpacks finished images. Keep it up to date.
- Isolated builds share no cache and do not support private base images.
- One service key controls every sandbox. Keep the API private behind a service that authenticates your users.

## Install

Download the archive for your Linux architecture and verify it against [SHA256SUMS](https://github.com/hasdfa/sandport/releases/download/v1.4.0/SHA256SUMS). Extract each component in its own directory.

| Component | Linux x86-64 | Linux ARM64 |
| --- | --- | --- |
| [Server quick start](https://hasdfa.github.io/sandport/quick-start/) | [Server archive](https://github.com/hasdfa/sandport/releases/download/v1.4.0/sandport-v1.4.0-x86_64-unknown-linux-musl.tar.gz) | [Server archive](https://github.com/hasdfa/sandport/releases/download/v1.4.0/sandport-v1.4.0-aarch64-unknown-linux-musl.tar.gz) |
| [Optional dashboard](https://github.com/hasdfa/sandport/blob/v1.4.0/dashboard/README.md#prebuilt-linux-archive) | [Dashboard archive](https://github.com/hasdfa/sandport/releases/download/v1.4.0/sandport-dashboard-v1.4.0-x86_64-unknown-linux-musl.tar.gz) | [Dashboard archive](https://github.com/hasdfa/sandport/releases/download/v1.4.0/sandport-dashboard-v1.4.0-aarch64-unknown-linux-musl.tar.gz) |

The [server image](https://hasdfa.github.io/sandport/container/) is `ghcr.io/hasdfa/sandport:1.4.0`.
