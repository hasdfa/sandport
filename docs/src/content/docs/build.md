---
title: Build from source
description: Compile the Sandport executable for Linux x86-64 with Rust and musl.
---

Install rustup, Cargo and a C toolchain with musl on Linux x86-64. Debian and Ubuntu provide the compiler and headers in `build-essential` and `musl-tools`. Sandport was tested with Rust 1.99.1.

## Compile the release binary

Start at the repository root. These commands copy the executable and verification script into `dist/source`.

```bash
rustup target add x86_64-unknown-linux-musl &&
cargo build --locked --release --target x86_64-unknown-linux-musl &&
mkdir -p dist/source &&
cp target/x86_64-unknown-linux-musl/release/sandport docs/examples/quickstart.sh dist/source/ &&
cd dist/source &&
./sandport --version
```

## Verify the version

Check that the selected source prints `sandport 1.2.0` before following the [data and recovery guide](/sandport/storage/).

Continue with [Start Sandport](/sandport/quick-start/#start-sandport) for Docker, or [run without Docker](/sandport/backends/#run-without-docker). Both use the executable and verification script you just copied.
