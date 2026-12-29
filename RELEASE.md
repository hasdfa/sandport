Sandport v1.5.1 deletes files that root guests wrote to a volume, even if Sandport itself does not run as root. Until now that data stayed on the host. **Upgrade if you run Sandport as an ordinary user with named volumes.** Kata and gVisor support is experimental.

## Before you upgrade

No settings change from v1.5.0. **Keep the `--image` image loaded**, `alpine:3.22` by default, because Sandport now uses it to delete these files.

Stop sandboxes through the API and make a verified offline backup with the old executable. Then follow the [upgrade and rollback guide](https://github.com/hasdfa/sandport/blob/v1.5.1/docs/operations.md#upgrade-to-v151). From v1.4.0 or earlier, also read the [v1.5.0 notes](https://github.com/hasdfa/sandport/releases/tag/v1.5.0): they cover the required kernel, proxy settings and new limits.

## Fixed

- **Volumes.** Deleting a volume with folders of a root guest returned 500 and kept the data. A restore kept the previous files. Sandport now deletes both.
- **Sandboxes with rootless Podman.** A guest that ran as another user could make its sandbox impossible to delete.
- **Old leftovers.** At startup, Sandport deletes the `.tmp*` folders that v1.5.0 and earlier could not remove.
- **Backups.** An archive no longer includes deleted data that still waits for its removal, and unreadable leftovers no longer stop the backup.

## How deletion works now

If Sandport lacks the rights to delete a folder, it starts a short-lived container that runs only the Sandport executable. The container has no network and sees only that folder. `DELETE` returns 204 once the volume's name is free, and the files can stay on disk for a while. If the container cannot start, Sandport logs `cleanup_failed`, keeps the files and tries again. [Details](https://hasdfa.github.io/sandport/volumes/#guests-that-run-as-another-user)

## Limits

- The API still cannot edit files inside folders of a root guest, and files that Sandport cannot read stop commits on that volume. Run Sandport as root, or guests as Sandport's user, to avoid this.
- Two folders are cleaned at a time, so many very large deletions can wait for each other.
- With gVisor and Kata, the helper container uses Docker's `runc`. It runs no guest code.
- Kata and gVisor are tested in CI on x86-64 with Docker Engine 28. ARM64 is unverified for both.
- Sandport has not had an external security audit.
- One service key controls every sandbox. Keep the API private behind a service that authenticates your users.

## Install

Download the archive for your Linux architecture and verify it against [SHA256SUMS](https://github.com/hasdfa/sandport/releases/download/v1.5.1/SHA256SUMS). Extract each component in its own directory.

| Component | Linux x86-64 | Linux ARM64 |
| --- | --- | --- |
| [Server quick start](https://hasdfa.github.io/sandport/quick-start/) | [Server archive](https://github.com/hasdfa/sandport/releases/download/v1.5.1/sandport-v1.5.1-x86_64-unknown-linux-musl.tar.gz) | [Server archive](https://github.com/hasdfa/sandport/releases/download/v1.5.1/sandport-v1.5.1-aarch64-unknown-linux-musl.tar.gz) |
| [Optional dashboard](https://github.com/hasdfa/sandport/blob/v1.5.1/dashboard/README.md#prebuilt-linux-archive) | [Dashboard archive](https://github.com/hasdfa/sandport/releases/download/v1.5.1/sandport-dashboard-v1.5.1-x86_64-unknown-linux-musl.tar.gz) | [Dashboard archive](https://github.com/hasdfa/sandport/releases/download/v1.5.1/sandport-dashboard-v1.5.1-aarch64-unknown-linux-musl.tar.gz) |

The [server image](https://hasdfa.github.io/sandport/container/) is `ghcr.io/hasdfa/sandport:1.5.1`.
