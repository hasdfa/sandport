---
title: Quick start
description: Install Sandport on Linux, start the Docker backend and verify a disposable sandbox.
---

In this walkthrough, Sandport runs directly on your Linux host. When you ask its API to create a sandbox, Sandport starts an Alpine container in Docker. You’ll run a command inside that container and read the file it creates. You can try this before connecting Kortix.

Use a Linux x86-64 or ARM64 host with kernel 5.6 or later, Docker Engine and its CLI. You’ll also need Bash, curl 7.82 or later, jq, OpenSSL, tar, gzip and GNU sha256sum. Run all three steps in the same Bash session so the verification script inherits the API key and you can stop the background server afterward.

If you already run Sandport, read the [upgrade notes](/sandport/operations/#upgrade-to-v140) first. To run the server itself in a container, follow the [Docker image guide](/sandport/container/).

## Download and verify Sandport

Start in a writable directory. The commands below create a private directory, download the [x86-64](https://github.com/hasdfa/sandport/releases/download/v1.4.0/sandport-v1.4.0-x86_64-unknown-linux-musl.tar.gz) or [ARM64](https://github.com/hasdfa/sandport/releases/download/v1.4.0/sandport-v1.4.0-aarch64-unknown-linux-musl.tar.gz) archive for your host and verify its [SHA-256 checksum](https://github.com/hasdfa/sandport/releases/download/v1.4.0/SHA256SUMS) before extraction.

```bash
release=https://github.com/hasdfa/sandport/releases/download/v1.4.0
archive="sandport-v1.4.0-$(uname -m)-unknown-linux-musl.tar.gz"
mkdir -m 700 sandport-v1.4.0 &&
cd sandport-v1.4.0 &&
curl -fLO "$release/$archive" &&
curl -fLO "$release/SHA256SUMS" &&
sha256sum --check --ignore-missing SHA256SUMS &&
tar -xzf "$archive" &&
./sandport --version
```

Continue when you see `OK` and `sandport 1.4.0`. You can also [build the executable from source](/sandport/build/).

## Start Sandport

Pull `alpine:3.22` first so Docker has the image that Sandport’s default template expects. The server listens on `127.0.0.1:8787` and keeps its state in `./sandport-data-docker`. For offline commands without Docker, follow the [local setup](/sandport/backends/#run-without-docker).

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

The first request checks that the API responds and reports the expected backend. The [quick start script](/sandport/examples/quickstart.sh) included in the archive then uses your key to create a sandbox. It runs `echo` inside the sandbox and reads the resulting file through the files API.

```bash
export SANDPORT_URL=http://127.0.0.1:8787
curl -fsS --retry 5 --retry-connrefused -w '\n' "$SANDPORT_URL/healthz" &&
bash quickstart.sh
```

Look for `"status":"ok"` and `"backend":"docker"` (or `"local"`), then `Verified /workspace/hello.txt`. The script deletes its sandbox on exit, so an empty [sandbox list](/sandport/tools/#inspect-a-sandbox) afterward is expected. You can [follow the four API requests](/sandport/architecture/#follow-a-request-through-sandport) to see how the file gets from the guest to your shell.

If the health check succeeds but the script fails, check the [API key and backend](/sandport/troubleshooting/). The health check works without a key and never starts a container.

Keep the server running to try the [curl examples](/sandport/examples/) or the dashboard below. When you’re done, run `kill "$server_pid"` in the same shell. This stops the server and leaves its data directory in place.

## Optional dashboard

Download the separate Linux console for [x86-64](https://github.com/hasdfa/sandport/releases/download/v1.4.0/sandport-dashboard-v1.4.0-x86_64-unknown-linux-musl.tar.gz) or [ARM64](https://github.com/hasdfa/sandport/releases/download/v1.4.0/sandport-dashboard-v1.4.0-aarch64-unknown-linux-musl.tar.gz). Follow the [dashboard guide](/sandport/dashboard/) to verify the checksum and connect to your running server. Keep the console private because every signed-in operator can run commands.
