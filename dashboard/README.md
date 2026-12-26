# Sandport dashboard

The dashboard is a private web console for one Sandport server. It runs in its own Rust process and uses the same HTTP API as the CLI. You can restart the dashboard while sandboxes keep running. It needs no access to the Docker socket, data directory, database or Kortix.

[Install the dashboard](#start-with-an-existing-sandport-server) or jump to [your first sandbox](#create-a-test-sandbox). The screenshots follow `docs-preview` on a disposable Docker server. Select any screenshot to see it at full size.

<a href="https://hasdfa.github.io/sandport/images/dashboard/sandboxes.webp">
  <picture>
    <source media="(max-width: 480px)" srcset="https://hasdfa.github.io/sandport/images/dashboard/sandboxes-mobile.webp" width="390" height="1081">
    <img src="https://hasdfa.github.io/sandport/images/dashboard/sandboxes.webp" width="1440" height="732" alt="The Sandboxes table lists four running and two stopped sandboxes, with reserved CPU and memory above it.">
  </picture>
</a>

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

Download the [v1.3.0 dashboard](https://github.com/hasdfa/sandport/releases/tag/v1.3.0) for x86-64 or ARM64. Use a separate directory from the server. These commands require curl, GNU sha256sum, tar and gzip.

```bash
release=https://github.com/hasdfa/sandport/releases/download/v1.3.0
archive="sandport-dashboard-v1.3.0-$(uname -m)-unknown-linux-musl.tar.gz"
mkdir -m 700 sandport-dashboard-v1.3.0 &&
cd sandport-dashboard-v1.3.0 &&
curl -fLO "$release/$archive" &&
curl -fLO "$release/SHA256SUMS" &&
sha256sum --check --ignore-missing SHA256SUMS &&
tar -xzf "$archive" &&
./sandport-dashboard --version &&
DASHBOARD_DIST="$PWD/dist" ./sandport-dashboard
```

Keep the included `dist/` directory alongside the executable. The dashboard starts on loopback port 8788. See [Sign in](#sign-in) for private remote access.

### Docker on Linux

This example connects to the host's loopback API using host networking. The dashboard binds to loopback on port 8788. Run the commands from the root of a [source checkout](https://github.com/hasdfa/sandport/tree/v1.3.0).

```bash
docker build -t sandport-dashboard:local dashboard &&
docker run --rm --name sandport-dashboard --network host \
  --read-only --cap-drop ALL --security-opt no-new-privileges \
  -e SANDPORT_URL -e SANDPORT_KEY -e DASHBOARD_PASSWORD \
  sandport-dashboard:local
```

The container runs as UID 65532 and needs no volumes. To stop it, use `docker stop sandport-dashboard`. For a private container network, point `SANDPORT_URL` at the reachable API, set `DASHBOARD_LISTEN=0.0.0.0:8788` and set `DASHBOARD_ORIGIN` to the browser's exact origin. Allow access only through your trusted reverse proxy.

### Build from source

Start at the repository root on Linux with Bun 1.5, Rust 1.99.1 and a C toolchain. Build dependencies stay in `dashboard/`. The runtime needs only the dashboard executable and the built `dist/` directory. The build compiles [Cloudflare Kumo](https://github.com/cloudflare/kumo)’s theme with Tailwind CSS 4 and bundles Phosphor icons, ECharts and xterm.js locally. Kumo provides the dashboard controls, typography and light and dark themes. Tailwind utilities handle layout and responsive sizing. Kumo charts load on demand for live CPU and memory readings, retaining up to five minutes of samples in the open overview. The terminal uses the xterm.js stylesheet. The browser only connects to your dashboard origin.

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

## Create a test sandbox

The [quick start](https://hasdfa.github.io/sandport/quick-start/) deletes its sandbox when it finishes, so an empty **Sandboxes** list is normal. Create a fresh sandbox on a test server with the default Alpine image.

1. Choose **New sandbox**, enter `docs-preview` and leave **Template** on **Server default**.
2. Select **Ephemeral**. On Docker, set **CPU** to `1` and **Memory** to `512` MiB.
3. Set **Delete after** to `15` minutes and choose **Create sandbox**. This gives you a fixed cleanup time. **Auto-stop after idle** stops the sandbox and keeps its files until the [deletion deadline](https://hasdfa.github.io/sandport/lifecycle/#idle-timeout-and-expiration).

### Read the resource charts

The inventory shows how much capacity Sandport has reserved across all sandboxes, including stopped ones. Open **Overview** to see how much a running sandbox is using. Here `docs-preview` has 512 MiB reserved and uses only 2 MiB. The charts update every five seconds while the overview is open.

<a href="https://hasdfa.github.io/sandport/images/dashboard/usage.webp"><img src="https://hasdfa.github.io/sandport/images/dashboard/usage.webp" width="772" height="508" loading="lazy" alt="Overview shows 2 MiB of memory in use out of 512 MiB, plus CPU, writable layer size and recent activity."></a>

If an application fails to start, check **Logs** for output from the container’s entrypoint. For a command started through the background process API, open **Processes** and select the command to see its output and exit status.

## Open a terminal

Select a running sandbox, open **Terminal** and choose **Connect**. Sandport starts an interactive `/bin/sh` in the sandbox’s `/workspace` directory. On a phone, use the on-screen keys for actions such as Ctrl+C.

In the new `docs-preview` sandbox, create a file for the editor. Check that `pwd` prints `/workspace`.

```sh
pwd
printf 'Workspace notes' > hello.txt
exit
```

Choose **Disconnect** or type `exit` to finish. Leaving the Terminal tab, signing out or reaching session expiry ends the shell. **Reconnect** starts a fresh shell. Up to eight dashboard terminals can be open at once, subject to Sandport's process limits. Shell input and output may be visible in process logs. Keep secrets out of commands.

Allow HTTP/1.1 WebSocket upgrades through any reverse proxies between the browser, dashboard and Sandport. Forward the browser's `Origin` and `Sec-WebSocket-Protocol` headers to the dashboard unchanged. The dashboard authenticates the browser using its session cookie and connects to Sandport with the service key.

## Edit a text file

Open **Files** in the same sandbox. Select `hello.txt` under `/workspace` and choose the **Edit file** pencil. Replace the first line with `Ready for preview`, then choose **Save** or press Ctrl+S (Cmd+S on macOS).

<a href="https://hasdfa.github.io/sandport/images/dashboard/editor.webp"><img src="https://hasdfa.github.io/sandport/images/dashboard/editor.webp" width="824" height="594" loading="lazy" alt="The editor shows the full path /workspace/hello.txt, an unsaved draft and the Save button."></a>

Return to **Terminal** and connect again. Run `cat hello.txt` to check the first line. The new shell reads the saved file from the same workspace. You can also run `stty size` to see the terminal’s rows and columns.

<a href="https://hasdfa.github.io/sandport/images/dashboard/terminal.webp"><img src="https://hasdfa.github.io/sandport/images/dashboard/terminal.webp" width="772" height="392" loading="lazy" alt="A new terminal in /workspace prints Ready for preview when the operator runs cat hello.txt."></a>

When you finish, disconnect and delete the test sandbox or let it expire. This also removes `hello.txt` because the example stores it in the container’s writable layer.

### If you can’t save

The editor accepts complete UTF-8 files up to 256 KiB in sandboxes and 64 KiB on live volumes. It preserves a UTF-8 byte order mark and consistent LF or CRLF line endings. Binary files, mixed line endings, partial previews and historical revisions are read-only.

If a file changed since you opened the editor, copy your draft before choosing **Load latest**. Volume saves use Sandport's version checks and create a revision. Sandbox saves compare the current contents and then replace the file atomically. Another program can still write between those two operations. Avoid simultaneous edits to the same file. Replacement can change file ownership or break hard links.

## Keep files across sandboxes

For work that must outlive a sandbox, choose **Volumes** → **New volume** before creating the sandbox. Choose **Private workspace** for a single sandbox or **Shared files** for a project drive. In **New sandbox**, choose **Add volume mount** and enter the volume name and the path guests will use.

For example, mount `project-files` at `/project`. The file `/project/notes.txt` in the guest appears as `notes.txt` at the root of that volume. Deleting the sandbox leaves the file on the volume.

<a href="https://hasdfa.github.io/sandport/images/dashboard/volume.webp"><img src="https://hasdfa.github.io/sandport/images/dashboard/volume.webp" width="764" height="560" loading="lazy" alt="The shared project-files volume shows notes.txt under Files, next to the Mounts and History tabs."></a>

Open **Mounts** to see which sandboxes use the volume. In **History**, choose **Browse files** to inspect a saved revision. Select **Back to live files** before editing.

The dashboard creates a private mount even for a shared volume. To attach the same drive to several sandboxes at once, use the [volume API examples](https://hasdfa.github.io/sandport/volumes/#4-mount-a-workspace-and-two-folders) and set `"share":"node"` on each mount.

## Compatibility

- **Sandport v1.1.0 and later** list attached and detached volumes through [the volume inventory](https://github.com/hasdfa/sandport/blob/v1.3.0/docs/volumes.md#find-a-volume).
- On **Sandport v1.0.0** the Volumes view discovers mounts from up to 1,000 recent sandboxes. Open a detached volume by its exact name.
- Named volumes require Docker, gVisor or Podman. Local mode keeps the sandbox workspace and has no container logs or live usage counters. The backend determines which controls and metrics are available.
- Sandbox search examines up to 2,000 matches for the chosen state. The unfiltered inventory is paginated. Opening sandbox files reads them through the guest and counts as activity.
- File previews render text only, up to 256 KiB from a sandbox or 64 KiB from a volume. Sandbox downloads through the dashboard are capped at 1 MiB. Logs, file contents, process arguments and user-provided metadata can contain secrets. Protect them like the service itself.

## Verify the dashboard

Run these checks in `dashboard/` after building both the dashboard and the [Sandport executable](https://github.com/hasdfa/sandport/blob/v1.3.0/README.md#build-from-source). The browser tests launch both services with random loopback ports, fresh credentials and temporary state. They ignore your usual service URL and key. Set `SANDPORT_BIN` to test another local executable, including the v1.0.0 release.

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
