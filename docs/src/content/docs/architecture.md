---
title: Architecture
description: Follow a request from the Sandport API to a guest process and see where sandbox records and workspace files live.
---

The **host** is the Linux machine running Sandport. The **guest** is the environment where a sandbox command runs. Kortix, the CLI and curl all send requests to the same [HTTP API](/sandport/api/), which listens on `127.0.0.1:8787` by default. The server also proxies private previews, queues template builds and checks when sandboxes should stop or expire.

The optional [dashboard](/sandport/dashboard/) runs as a separate service on `127.0.0.1:8788` by default. Your browser signs in to the dashboard. The dashboard uses its server-side `SANDPORT_KEY` to call the API, so it needs no direct access to Docker or the database. You can restart the dashboard while sandboxes keep running.

## One executable for host and guest

The same static Rust executable runs as the server on the host and as a helper inside each sandbox. The helper executes commands and reads or writes files in the guest filesystem.

- **Docker** bind-mounts the executable read-only at `/.sandport` inside each container. Keep it at a stable path visible to the Docker daemon.
- **Local mode** starts each command in fresh Linux namespaces and mounts the sandbox’s workspace at `/workspace`.

## Follow a request through Sandport

With the default Docker setup, the [quick start script](/sandport/examples/quickstart.sh) makes four API calls to write and verify a file in a disposable sandbox.

1. **Create a sandbox** with `POST /v1/sandboxes`. Sandport checks the bearer token, reserves capacity and starts a container from the preloaded Alpine image. The response includes the sandbox ID.
2. **Run a command** with `POST /v1/sandboxes/{id}/exec`. The guest shell runs `echo Hello from Sandport > /workspace/hello.txt`. It redirects the output into the file, so an empty `stdout` is expected. The script checks that `result.exit_code` is zero.
3. **Read the file** with `GET /v1/sandboxes/{id}/files?path=/workspace/hello.txt`. The script compares the response with the expected line, including its final newline.
4. **Clean up** with `DELETE /v1/sandboxes/{id}` when the script exits. The temporary container and its file disappear. The Sandport server stays available for the next request.

Try the [restart example](/sandport/examples/#keep-a-file-across-a-restart) to see how stopping and starting the same sandbox preserves its files.

## Container creation

Server builds with `--allow-setuid` support apply the same guest privilege policy through the Docker Engine API and the container CLI. The built-in `default` template starts the idle helper with no capabilities. Image templates get a limited capability set for root operations. Both use no-new-privileges by default. Docker uses its default seccomp and AppArmor profiles where supported. [Sandbox container privileges](/sandport/operations/#sandbox-container-privileges)

Sandport sets the profile at creation and reuses the container across restarts. The restrictions reduce attack surface. Docker still shares the host kernel and provides no boundary for hostile tenants. [Replace an existing sandbox](/sandport/lifecycle/#replace-a-sandbox-to-apply-a-new-profile)

## Data directory

Sandport stores sandbox IDs, settings and lifecycle state in embedded SQLite by default. Switching to [PostgreSQL](/sandport/storage/#choose-sqlite-or-postgresql) moves those records to the database server. Template files, named volumes and local workspaces stay on the Sandport host.

In the Docker example, `hello.txt` lives in the container’s writable layer. [Sandport backups](/sandport/storage/#verify-a-backup-before-restore) exclude this layer. To keep files when you replace the container, mount a [named volume](/sandport/storage/#keep-a-workspace-across-replacements) at `/workspace` when you create the sandbox.

Choose a separate `--data` directory for each [backend](/sandport/backends/). Only one server can use a directory at a time. Make the service user the owner and set the directory mode to `0700`. Use a fresh directory if you ran a prototype.

Run `./sandport --help` for all settings. Single-dash options such as `-backend` also work.
