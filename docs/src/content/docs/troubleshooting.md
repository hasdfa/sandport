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

## A Kata or gVisor template build fails

Get the template by ID. `build_logs` starts with a reason. In v1.4.0 and later, the end of the build output follows if the build got that far. The template list leaves logs out.

| Reason | What to check |
| --- | --- |
| `Isolated build failed` | Read the output below the reason. A build needs `--internet` to download a base image, and the egress filter blocks private registries and package mirrors. A large build can run out of memory, so raise `--build-memory-mb`. |
| `The build returned an invalid or oversized image` | The uncompressed image must be smaller than `--build-memory-mb`. |
| `Isolated build deadline exceeded` | Builds have 10 minutes, including the base image download. |

A `409 capacity` response means the build does not fit in the unreserved CPU or memory. Wait for another build or delete unused sandboxes.

## 409 or 501 on a template patch

- **409** — Verify that the ready source image still exists on the engine. Reload missing images after an offline restore. With Kata or gVisor, rebuild a source template that an earlier version built with `ONBUILD`.
- **501** — Check that the backend supports builds and the operator enabled `--builds`.

## 502 from the preview proxy

Check that the guest process is listening on its container interface at the exposed port. Confirm the application has finished starting.

## 503 during provisioning

For Docker, gVisor or Kata, check the local daemon, the preloaded image, available Docker bridge subnets and the Sandport executable path. The [custom subnet pool](/sandport/storage/#reserve-docker-capacity) works with all three. In local mode, verify that the user can create unprivileged namespaces and the host has a merged `/usr`.

If the engine stalls or drops the connection during a create, it can still finish the container later. Sandport keeps a `deleting` entry for about two minutes after the engine responds again, so it can remove a late container. The entry has no name and holds no slot, volume, CPU or memory, so you can retry the create right away. Sandport keeps the 64 newest of these entries. If it logs `lost_create_forgotten`, check the host for a container and a network named `sandport-` followed by the logged ID, and remove them.

## Sandport requires Linux 5.6 or later

Sandport uses the `openat2` system call to delete guest files without following links or entering mounts. Check `uname -r` on the host that runs Sandport. On Linux 5.6 or later, the message means that a seccomp filter blocks the call. Update the container engine that runs Sandport, or allow `openat2` in its seccomp profile or in the service's `SystemCallFilter`.

## gVisor or Kata will not start

| Message | What to check |
| --- | --- |
| `gVisor requires the runsc runtime registered with Docker` | Check `docker info --format '{{json .Runtimes}}'` on the same socket Sandport uses. Register `runsc` with a path ending in `runsc`. Keep its `gvisor-bin` sidecars beside that executable. [gVisor setup](/sandport/backends/#install-and-verify-runsc) |
| `Docker has an unverified runtime override for io.containerd.kata.v2` | Remove the override and make `containerd-shim-kata-v2` available on containerd’s `PATH`. Docker 28 and 29 list the override but omit its shim type. Restart Sandport after changing Docker runtimes. |
| `Kata requires a working io.containerd.kata.v2 shim, KVM and a preloaded --image; could not boot and verify the guest kernel` | Check `/dev/kvm`, the shim on containerd’s `PATH`, and that the configured image is preloaded. Try the guest and host kernel check and inspect Docker and containerd logs if the VM fails to boot. Use a static Sandport binary at a Docker-visible path. [Kata setup](/sandport/backends/#install-and-verify-kata) |
| `Container is not configured for runsc` or `Container is not configured for io.containerd.kata.v2` | Sandport refused to start a container whose runtime does not match the backend. Check the daemon and the container’s `HostConfig.Runtime`. Use the original backend for existing state or provision a fresh sandbox with the intended runtime. |
| `Isolated builds need a preloaded builder image` | Run the `docker pull` command in the message on the host Docker that Sandport uses. |
| `An isolated build exceeds --max-cpu or --max-memory-mb` | Raise that limit, or lower `--build-cpu` or `--build-memory-mb`. |
| `Live mounts require --backend docker` or `Warm pools require Docker, the default template and no live mounts` | Remove `--live-mounts` or `--warm-pool` for gVisor or Kata. Supply named volume mounts at sandbox creation. |
| `Kata does not support --disk-quota-gb` | Remove `--disk-quota-gb`. Kata still accepts CPU and memory settings. |

## Outbound IP works but hostnames fail

On gVisor or Kata, check the guest’s `/etc/resolv.conf`. If online creation returns `503 resolver_unavailable`, set `--sandbox-dns IP` to an upstream IPv4 resolver reachable under the host’s egress policy, or correct the host’s resolver configuration. Restart with the updated flags and create a new sandbox. Offline sandboxes remain available. Docker’s `127.0.0.11` embedded resolver cannot serve these guests. [Networking requirements](/sandport/backends/#start-and-verify-gvisor-or-kata)
