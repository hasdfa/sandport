# Isolated Kortix agent check

This opt-in Rust test runs the real Kortix agent in two disposable Sandport sandboxes. It sends the HTTP requests a Kortix client would send. It requires no existing Kortix installation, database, API keys or cloud account.

## Inputs

Use a Linux x86-64 test machine with Rust, the musl C toolchain, OpenSSL, curl and a local Docker Engine with BuildKit. Cache `redis:8` in Docker before the run. The test uses its Debian userspace and overrides the image entrypoint, so Redis never starts. Sandport and the test both use the local daemon with an empty Docker client configuration.

The reference client is the [CompanyOS Platinum provider](https://github.com/kortix-ai/CompanyOS/blob/38afee6c84fcf48c0edb2466aa4b27d287a59c30/apps/api/src/platform/providers/platinum.ts) at revision `38afee6c84fcf48c0edb2466aa4b27d287a59c30`. Bring a trusted Linux x86-64 build of the [sandbox agent](https://github.com/kortix-ai/CompanyOS/tree/38afee6c84fcf48c0edb2466aa4b27d287a59c30/apps/kortix-sandbox-agent-server) and the [sandbox entrypoint](https://github.com/kortix-ai/CompanyOS/blob/38afee6c84fcf48c0edb2466aa4b27d287a59c30/apps/sandbox/entrypoint.sh). They keep their upstream licenses and are absent from Sandport release archives.

The inputs used for the integration check had these SHA-256 digests. A separately built executable may differ.

| Input | SHA-256 |
| --- | --- |
| `kortix-agent` | `1f43e71f85938d0722642479d2fa977f8ad82490d6007155a9b9ab635fe7a000` |
| `entrypoint.sh` | `b0c6ab32c26a209b5c7857a732a2df7919915dcc6256c83affa60a79acd9d4cd` |

## Run the deterministic check

From the Sandport repository root, set `COMPANYOS` to your separate checkout containing the built agent. To verify an extracted release, set `SANDPORT_BIN` to the absolute path of its executable. Otherwise the test uses the executable Cargo builds.

```bash
export KORTIX_AGENT_BIN="${COMPANYOS:?}/apps/kortix-sandbox-agent-server/dist/kortix-agent"
export KORTIX_ENTRYPOINT="$COMPANYOS/apps/sandbox/entrypoint.sh"
unset SANDPORT_TEST_MODEL_URL SANDPORT_TEST_MODEL
rustup target add x86_64-unknown-linux-musl
docker pull redis:8
cargo test --locked --release --target x86_64-unknown-linux-musl --test kortix -- --ignored --nocapture
```

The test creates a one-day CA and a server certificate for `sandport.test`. Curl maps that name to a random loopback port and verifies the certificate against the temporary CA. No system trust settings or host DNS entries change.

1. Request a signed upload URL, PUT the compressed build context, register a template and poll the returned ID until ready.
2. Create a sandbox with a private workspace volume. Replay the request with its idempotency key and check that it returns the same sandbox.
3. Check that unauthenticated preview access fails. Use the private preview token, a separate agent bearer and a signed Kortix user context to check `runtimeReady` and open the agent event stream.
4. Send an asynchronous prompt. A deterministic OpenAI-compatible responder requests the agent’s `write` tool. Check the completed tool event, streamed text, transcript, file contents and guest UID 1000.
5. Stop the sandbox, confirm private requests cannot wake it and start it again. Delete it and create a replacement on the same workspace. Recheck the file and transcript after each boot.

## Add a local inference turn

Start a dedicated, unauthenticated OpenAI-compatible model on host loopback. The following example used llama.cpp serving Qwen3-0.6B under alias `qwen3`, reasoning disabled and a 32K context. Point the test only at a server reserved for this check.

```bash
SANDPORT_TEST_MODEL_URL=http://127.0.0.1:39761/v1 \
SANDPORT_TEST_MODEL=qwen3 \
cargo test --locked --release --target x86_64-unknown-linux-musl --test kortix -- --ignored --nocapture
```

The guest connects to a Rust bridge on its own loopback. The bridge reaches the test process through a Unix socket on a separate temporary volume. The test accepts only a host URL of the form `http://127.0.0.1:PORT/v1`. It forwards chat messages without credentials or tool definitions, checks that the model endpoint answered and verifies that the reply streamed through the agent and survived the restart and replacement. The tool call remains deterministic. Answer quality is outside the test’s scope.

## Scope and cleanup

The Docker network is internal. The test generates fresh service keys and uses a private temporary data directory. It removes its sandbox, volumes and template through Sandport and shuts down its server. Docker may retain its build cache.

For the replacement check, `KORTIX_PI_STATE_DIR=/workspace/.pi` places the test transcript on the private workspace volume. The agent normally stores it under its home directory. This check covers persistence with that explicit configuration. It does not exercise CompanyOS session-log recovery, the full API or frontend, login, a desktop, external integrations or a production deployment.
