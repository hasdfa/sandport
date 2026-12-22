Sandport v1.0.0 brings interactive development and operations tools to the single Rust executable. Use Docker for a private Kortix deployment or local Linux namespaces for trusted offline development. SQLite is the default, with PostgreSQL available by configuration.

## What changed since v0.6.0

- Open a WebSocket terminal, run background jobs, stream logs and send input or signals.
- Find, search, replace and watch guest files. Update the environment for future commands.
- Patch a ready template with up to four uploaded files and keep the original image available.
- Inspect activity, resource usage and container logs through the API or built-in CLI.
- Try experimental rootless Podman, gVisor or remote Docker over SSH. See the [backend requirements](https://github.com/hasdfa/sandport/blob/v1.0.0/docs/operations.md#choose-one-backend).

## Install or upgrade

Download the static Linux archive for your architecture and `SHA256SUMS`. Follow the [quick start](https://hasdfa.github.io/sandport/#quick-start) to verify and run it.

**Upgrading from v0.6.0** requires a maintenance window. Stop running and paused containers through the API, stop Sandport and take a verified offline backup with the previous executable. Preserve the paths, key, backend and database. Keep the old binary and archive for rollback. See the [upgrade procedure](https://github.com/hasdfa/sandport/blob/v1.0.0/docs/operations.md#upgrade-v060-to-v100).

## Compatibility

The [checklist](https://github.com/hasdfa/sandport/blob/v1.0.0/docs/compatibility.csv) describes 76 supported or partially supported Docker operations and 39 for local Linux. Automated checks use the official Platinum SDK 0.13.7. The [isolated Kortix agent check](https://github.com/hasdfa/sandport/tree/v1.0.0/tests/kortix) covered a scripted tool call, a real local Qwen3 reply, and workspace and transcript recovery.

Keep the API private on a dedicated host for trusted projects. Full CompanyOS UI coverage, hostile multi-tenant isolation, Firecracker and durable VM snapshots remain outside this release.
