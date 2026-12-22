---
title: Quick start
description: Install Sandport on Linux, start the Docker backend and verify a disposable sandbox.
---

Use a Linux x86-64 or ARM64 host with Docker Engine and its CLI. You’ll also need Bash, curl 7.82 or later, jq, OpenSSL, tar, gzip and GNU sha256sum. Run all three steps in the same Bash session.

If you already run Sandport, read the [upgrade notes](/sandport/operations/#upgrade-to-v110) first. To run the server itself in a container, follow the [Docker image guide](/sandport/container/).

## Download and verify Sandport

Start in a writable directory. The commands below create a private directory, download the [x86-64](https://github.com/hasdfa/sandport/releases/download/v1.1.0/sandport-v1.1.0-x86_64-unknown-linux-musl.tar.gz) or [ARM64](https://github.com/hasdfa/sandport/releases/download/v1.1.0/sandport-v1.1.0-aarch64-unknown-linux-musl.tar.gz) archive for your host and verify its [SHA-256 checksum](https://github.com/hasdfa/sandport/releases/download/v1.1.0/SHA256SUMS) before extraction.

```bash
release=https://github.com/hasdfa/sandport/releases/download/v1.1.0
archive="sandport-v1.1.0-$(uname -m)-unknown-linux-musl.tar.gz"
mkdir -m 700 sandport-v1.1.0 &&
cd sandport-v1.1.0 &&
curl -fLO "$release/$archive" &&
curl -fLO "$release/SHA256SUMS" &&
sha256sum --check --ignore-missing SHA256SUMS &&
tar -xzf "$archive" &&
./sandport --version
```

Continue when you see `OK` and `sandport 1.1.0`. You can also [build the executable from source](/sandport/build/).

## Start Sandport

Pull Alpine and start a disposable server on loopback. For offline commands without Docker, follow the [local setup](/sandport/backends/#run-without-docker).

:::caution[Protect the API key]
`SANDPORT_KEY` grants full control of all sandboxes and must be at least 24 characters long. For a persistent installation, generate the key once, store it privately and reuse it on restart.
:::

```bash
docker pull alpine:3.22
export SANDPORT_KEY="$(openssl rand -hex 32)"
./sandport serve --backend docker --data ./sandport-data-docker &
server_pid=$!
```

## Verify the workspace

Check the backend and run the [quick start script](/sandport/examples/quickstart.sh) included in the archive. It creates a sandbox, writes and reads a file, then deletes the sandbox on exit.

```bash
export SANDPORT_URL=http://127.0.0.1:8787
curl -fsS --retry 5 --retry-connrefused -w '\n' "$SANDPORT_URL/healthz" &&
bash quickstart.sh
```

Look for `Verified /workspace/hello.txt`. Keep the server running for the [examples](/sandport/examples/). When you’re done, run `kill "$server_pid"` in the same shell.

## Optional dashboard

Download the separate Linux console for [x86-64](https://github.com/hasdfa/sandport/releases/download/v1.1.0/sandport-dashboard-v1.1.0-x86_64-unknown-linux-musl.tar.gz) or [ARM64](https://github.com/hasdfa/sandport/releases/download/v1.1.0/sandport-dashboard-v1.1.0-aarch64-unknown-linux-musl.tar.gz). Follow the [dashboard guide](/sandport/dashboard/) to verify the checksum and connect to your running server. Keep the console private because every signed-in operator can run commands.
