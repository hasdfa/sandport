# Sandport dashboard

A private web console for one Sandport server. It runs in its own Rust process, serves a React UI built with [Cloudflare Kumo](https://github.com/cloudflare/kumo) and uses the same HTTP API as other clients. Starting or stopping it leaves Sandport and existing sandboxes running. The dashboard needs no access to the Docker socket, data directory, database or Kortix.

| Section | What you can do |
| --- | --- |
| Sandboxes | Search, filter, create and manage sandboxes. Inspect metrics, ports, mounts, logs and processes. Open an interactive terminal and edit workspace files. |
| Templates | Inspect the configured image template, build state, defaults, source and logs. |
| Volumes | Create a shared drive or private workspace, find mounts, measure folders, edit live text files and browse saved revisions. |
| System | Check connectivity, backend, database, region, reservations and capacity limits. |

This is a **single-operator admin interface**. Everyone who can sign in can run commands in sandboxes, change shared files, read sensitive logs and delete workloads. Stop and restart ask for confirmation. Deletion also requires typing the name or ID. Use the API for template uploads, volume deletion and restores.

## Start with an existing Sandport server

Use a private Linux host. Load the existing server's `SANDPORT_KEY` from your secret manager. Choose a separate random password in your password manager and keep it for sign-in. Set the connection and password in Bash before choosing one installation method.

```bash
export SANDPORT_URL=http://127.0.0.1:8787
: "${SANDPORT_KEY:?Load the existing Sandport service key}"
read -rsp 'Dashboard password: ' DASHBOARD_PASSWORD && echo
export DASHBOARD_PASSWORD
```

### Prebuilt Linux archive

Download the [v1.1.0 dashboard](https://github.com/hasdfa/sandport/releases/tag/v1.1.0) for x86-64 or ARM64. Use a separate directory from the server. These commands require curl, GNU sha256sum, tar and gzip.

```bash
release=https://github.com/hasdfa/sandport/releases/download/v1.1.0
archive="sandport-dashboard-v1.1.0-$(uname -m)-unknown-linux-musl.tar.gz"
mkdir -m 700 sandport-dashboard-v1.1.0 &&
cd sandport-dashboard-v1.1.0 &&
curl -fLO "$release/$archive" &&
curl -fLO "$release/SHA256SUMS" &&
sha256sum --check --ignore-missing SHA256SUMS &&
tar -xzf "$archive" &&
./sandport-dashboard --version &&
DASHBOARD_DIST="$PWD/dist" ./sandport-dashboard
```

Keep the included `dist/` directory alongside the executable. The dashboard starts on loopback port 8788. See [Sign in](#sign-in) for private remote access.

### Docker on Linux

This example connects to the host's loopback API using host networking. The dashboard binds to loopback on port 8788. Run the commands from the root of a [source checkout](https://github.com/hasdfa/sandport/tree/v1.1.0).

```bash
docker build -t sandport-dashboard:local dashboard &&
docker run --rm --name sandport-dashboard --network host \
  --read-only --cap-drop ALL --security-opt no-new-privileges \
  -e SANDPORT_URL -e SANDPORT_KEY -e DASHBOARD_PASSWORD \
  sandport-dashboard:local
```

The container runs as UID 65532 and needs no volumes. To stop it, use `docker stop sandport-dashboard`. For a private container network, point `SANDPORT_URL` at the reachable API, set `DASHBOARD_LISTEN=0.0.0.0:8788` and set `DASHBOARD_ORIGIN` to the browser's exact origin. Allow access only through your trusted reverse proxy.

### Build from source

Start at the repository root on Linux with Bun 1.5, Rust 1.99.1 and a C toolchain. Build dependencies stay in `dashboard/`. The runtime needs only the dashboard executable and the built `dist/` directory. The build compiles Kumo’s theme with Tailwind CSS 4 and bundles Phosphor icons, ECharts and xterm.js locally. Kumo provides the dashboard controls, typography and light and dark themes. Tailwind utilities handle layout and responsive sizing. Kumo charts load on demand for live CPU and memory readings, retaining up to five minutes of samples in the open overview. The terminal uses the xterm.js stylesheet. The browser only connects to your dashboard origin.

```bash
cd dashboard
bun install --frozen-lockfile --ignore-scripts &&
bun run build &&
cargo build --locked --release --manifest-path server/Cargo.toml &&
DASHBOARD_DIST="$PWD/dist" ./server/target/release/sandport-dashboard
```

## Sign in

On the same machine the default address is `http://127.0.0.1:8788`. For a remote server, use a private HTTPS reverse proxy or forward the loopback port from a trusted workstation with `ssh -N -L 8788:127.0.0.1:8788 user@your-host`. Use the dashboard password in the sign-in form. The Rust service adds the Sandport bearer key to its own upstream requests.

For HTTPS, set `DASHBOARD_ORIGIN=https://dashboard.example.org` and pass it to the process or container. Forward the site root to the dashboard. Preserve the browser's Host and Origin headers, terminate TLS at the proxy and restrict access to trusted operators. Use a dedicated hostname separate from Sandport previews and guest applications. Cookies are scoped to a host across ports. Keep the upstream API private and use trusted HTTPS whenever the API connection crosses a network.

| Variable | Value |
| --- | --- |
| `SANDPORT_URL` | Defaults to `http://127.0.0.1:8787`. Use the base URL without `/v1`. |
| `SANDPORT_KEY` | Required. The existing Sandport service key. |
| `DASHBOARD_PASSWORD` | Required. At least 16 characters, including eight distinct characters. Must differ from the service key. |
| `DASHBOARD_LISTEN` | Defaults to `127.0.0.1:8788`. |
| `DASHBOARD_ORIGIN` | Required for non-loopback binds or an external proxy hostname. Use the exact browser origin without a path. HTTPS enables a Secure cookie and HSTS. |
| `DASHBOARD_DIST` | Defaults to `../dist` relative to the process working directory. The image sets it to `/srv/dashboard`. |

Sessions use HttpOnly, SameSite=Strict cookies. They expire after 12 hours or on sign-out. The service keeps up to 32 sessions in memory. Restarting it signs everyone out. Ten failed logins in one minute temporarily pause login attempts. Rotate the password by replacing its value and restarting the dashboard.

## Open a terminal

Select a running sandbox, open **Terminal** and choose **Connect**. Sandport starts an interactive `/bin/sh` inside that sandbox in `/workspace`. Try `pwd` and `stty size` to confirm the working directory and terminal dimensions. On a phone, use the on-screen keys for actions such as Ctrl+C.

Choose **Disconnect** or type `exit` to finish. Leaving the Terminal tab, signing out or reaching session expiry ends the shell. **Reconnect** starts a fresh shell. Up to eight dashboard terminals can be open at once, subject to Sandport's process limits. Shell input and output may be visible in process logs. Keep secrets out of commands.

Allow HTTP/1.1 WebSocket upgrades through any reverse proxies between the browser, dashboard and Sandport. Forward the browser's `Origin` and `Sec-WebSocket-Protocol` headers to the dashboard unchanged. The dashboard authenticates the browser using its session cookie and connects to Sandport with the service key.

## Edit a text file

Open **Files** in a running sandbox or a live volume. Select an existing file, choose the **Edit file** pencil, then use **Save** or Ctrl+S (Cmd+S on macOS). The editor accepts complete UTF-8 files up to 256 KiB in sandboxes and 64 KiB on volumes. It preserves a UTF-8 byte order mark and consistent LF or CRLF line endings. Binary files, mixed line endings, partial previews and historical revisions are read-only.

If a file changed since you opened the editor, copy your draft before choosing **Load latest**. Volume saves use Sandport's version checks and create a revision. Sandbox saves compare the current contents and then replace the file atomically. Another program can still write between those two operations. Avoid simultaneous edits to the same file. Replacement can change file ownership or break hard links.

## Compatibility

- **Sandport v1.1.0** lists attached and detached volumes through [the volume inventory](https://github.com/hasdfa/sandport/blob/v1.1.0/docs/volumes.md#find-a-volume).
- On **Sandport v1.0.0** the Volumes view discovers mounts from up to 1,000 recent sandboxes. Open a detached volume by its exact name.
- Named volumes require Docker, gVisor or Podman. Local mode keeps the sandbox workspace and has no container logs or live usage counters. The backend determines which controls and metrics are available.
- Sandbox search examines up to 2,000 matches for the chosen state. The unfiltered inventory is paginated. Opening sandbox files reads them through the guest and counts as activity.
- File previews render text only, up to 256 KiB from a sandbox or 64 KiB from a volume. Sandbox downloads through the dashboard are capped at 1 MiB. Logs, file contents, process arguments and user-provided metadata can contain secrets. Protect them like the service itself.

## Verify the dashboard

Run these checks in `dashboard/` after building both the dashboard and the [Sandport executable](https://github.com/hasdfa/sandport/blob/v1.1.0/README.md#build-from-source). The browser tests launch both services with random loopback ports, fresh credentials and temporary state. They ignore your usual service URL and key. Set `SANDPORT_BIN` to test another local executable, including the v1.0.0 release.

```bash
bun run typecheck
bun run lint
cargo fmt --manifest-path server/Cargo.toml --check
cargo clippy --locked --all-targets --manifest-path server/Cargo.toml -- -D warnings
cargo test --locked --manifest-path server/Cargo.toml
bun x playwright install --only-shell chromium
bun run test:browser local
```

The local test requires unprivileged user namespaces. For Docker, use a dedicated Linux host, the static musl Sandport executable and a cached `alpine:3.22` image, then run `bun run test:browser docker`. Set `DASHBOARD_TEST_IMAGE=sandport-dashboard:local` to exercise the locally built dashboard container. Both tests remove their disposable sandboxes through the API.
