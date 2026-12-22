---
title: Troubleshooting
description: Diagnose data directory, authentication, template, preview and sandbox provisioning errors.
---

Start with `GET /healthz` to confirm the backend. For [API](/sandport/api/) failures, inspect the response’s `code` and `error` fields.

## Data directory locked or inaccessible

Check that the `--data` directory has mode `0700`. The service user must own it and have access to its parent directories. Reopen state with the same backend. Check for an active server before trying again.

## 401 on the API or 403 on a preview

For API requests, check that the client and server use the same service key. For a preview, request a fresh token for that sandbox and port. Forward the `x-pt-preview-token` header through the proxy.

## 409 when creating or running a command

| Error code | Action |
| --- | --- |
| `capacity` | Delete unused sandboxes. Stopped and archived entries still count toward the limit. |
| `idempotency_conflict` | Check the original request body and retry with the same body and key. |
| `sandbox_not_running` | Start the sandbox before retrying. |

## 409 or 501 on a template patch

- **409** — Verify that the ready source image still exists on the engine. Reload missing images after an offline restore.
- **501** — Check that the backend supports builds and the operator enabled `--builds`.

## 502 from the preview proxy

Check that the guest process is listening on its container interface at the exposed port. Confirm the application has finished starting.

## 503 during provisioning

For Docker, gVisor or Kata, check the local daemon, the preloaded image, available Docker bridge subnets and the Sandport executable path. The [custom subnet pool](/sandport/storage/#reserve-docker-capacity) requires `--backend docker`. In local mode, verify that the user can create unprivileged namespaces and the host has a merged `/usr`.

## gVisor or Kata will not start

| Message | What to check |
| --- | --- |
| `gVisor requires the runsc runtime registered with Docker` | Check `docker info --format '{{json .Runtimes}}'` on the same socket Sandport uses. Register `runsc` with a path ending in `runsc`. Keep its `gvisor-bin` sidecars beside that executable. [gVisor setup](/sandport/backends/#install-and-verify-runsc) |
| `Kata requires a working io.containerd.kata.v2 shim, KVM and a preloaded --image; could not boot and verify the guest kernel` | Check `/dev/kvm`, the shim on containerd’s `PATH`, and that the configured image is preloaded. Try the guest and host kernel check and inspect Docker and containerd logs if the VM fails to boot. Use a static Sandport binary at a Docker-visible path. [Kata setup](/sandport/backends/#install-and-verify-kata) |
| `Container is not configured for runsc` or `Container is not configured for io.containerd.kata.v2` | Sandport refused to start a container whose runtime does not match the backend. Check the daemon and the container’s `HostConfig.Runtime`. Use the original backend for existing state or provision a fresh sandbox with the intended runtime. |
| `Kata does not support --builds: Docker builds run outside the Kata guest VM` | Remove `--builds` and preload a trusted image on Docker. Build API requests with Kata return `501 builds_disabled`. |
| `Live mounts require --backend docker` or `Warm pools require Docker, the default template and no live mounts` | Remove `--live-mounts` or `--warm-pool` for gVisor or Kata. Supply named volume mounts at sandbox creation. |
| `Kata does not support --disk-quota-gb` | Remove `--disk-quota-gb`. Kata still accepts CPU and memory settings. |

## Outbound IP works but hostnames fail

On gVisor or Kata, check the guest’s `/etc/resolv.conf`. Sandport copies non-loopback IPv4 nameservers from the service host’s resolver file, or systemd-resolved’s upstream file, at sandbox creation. If Sandport reports `gVisor and Kata with --internet require a reachable non-loopback IPv4 resolver in /etc/resolv.conf or /run/systemd/resolve/resolv.conf` or returns `503 resolver_unavailable`, make a reachable IPv4 resolver visible to the controller and create a new sandbox. Use the same fix if the nameservers are present but unreachable from the guest. Docker’s `127.0.0.11` embedded resolver cannot serve these guests. [Networking requirements](/sandport/backends/#start-and-verify-gvisor-or-kata)
