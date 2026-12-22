---
title: Architecture
description: Learn how one Sandport process serves the API, runs guest commands and manages sandbox state.
---

One Linux process handles the HTTP API, preview proxy, build queue and lifecycle timers. Sandport stores sandbox records in embedded SQLite by default. You can also choose [PostgreSQL](/sandport/storage/#choose-sqlite-or-postgresql). Files remain on the host in both modes.

## One executable for host and guest

When a client such as Kortix or curl sends a command or file request to the API, Sandport forwards it to a guest process. The host server and the guest use the same static Rust executable.

- **Docker** bind-mounts the executable read-only at `/.sandport` inside each container. Keep it at a stable path visible to the Docker daemon.
- **Local mode** starts guest processes in Linux namespaces.

## Data directory

Choose a separate `--data` directory for each [backend](/sandport/backends/). Only one server can use a directory at a time. Make the service user the owner and set the directory mode to `0700`. Use a fresh directory if you ran a prototype.

Run `./sandport --help` for all settings. Single-dash options such as `-backend` also work.
