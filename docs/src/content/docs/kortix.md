---
title: Private Kortix setup
description: Configure the Platinum provider on an isolated Kortix instance and verify a sandbox session.
---

:::caution[Use a separate Kortix test instance with empty storage]
Changing the provider URL does not migrate IDs, templates, files or volumes. Recovery jobs on a populated instance could treat existing sandboxes as missing.
:::

Kortix uses its Platinum provider to ask Sandport for a sandbox. Sandport builds the template and starts a container. The Kortix agent inside that container handles the session. The [quick start](/sandport/quick-start/) checks that Sandport can run commands. The steps below also check that the agent can start and respond.

## Prepare a private Docker host

Use a private DNS name reachable by every Kortix API replica and worker. Terminate HTTPS with a matching certificate they trust. Production uploads reject plaintext, localhost and private IP literals. Configure any proxy to allow signed `PUT` requests up to 1 GiB.

Before starting Sandport, configure the network and credentials.

- With the Docker backend, enable `--builds` only for trusted Dockerfiles. They build on the host kernel and use the builder’s network. For untrusted Dockerfiles, use [Kata or gVisor](/sandport/isolation/#build-untrusted-dockerfiles).
- Enable `--internet` only after filtering access to cloud metadata and unrelated private services. Allow guests to reach Kortix, model endpoints, repositories and package sources.
- Set `SANDPORT_KEY` to a dedicated random secret and keep it for restarts.
- Set `PRIVATE_IP` to the private listen address, `TLS_CERT` to the certificate chain file and `TLS_KEY` to the private key file. Replace `sandport.example.org` in both configurations.

```bash
./sandport --backend docker --builds --internet \
  --data ./sandport-data-kortix --listen "${PRIVATE_IP:?}:8787" \
  --origin https://sandport.example.org:8787 \
  --tls-cert "${TLS_CERT:?}" --tls-key "${TLS_KEY:?}"
```

The two addresses serve different purposes. `--listen` binds the server to an interface on the host. Sandport uses `--origin` to construct the signed upload URL it sends back to Kortix. If the API responds but uploads fail, check that the worker can reach that hostname and trusts its certificate.

## Configure the Platinum provider

Apply these settings to every API replica and worker. Supply `PLATINUM_API_KEY` privately with the same value as `SANDPORT_KEY`. Keep hosted Platinum settings separate.

```bash
ALLOWED_SANDBOX_PROVIDERS=platinum
PLATINUM_TARGET=prod
PLATINUM_API_URL=https://sandport.example.org:8787
KORTIX_PLATINUM_UPLOAD_HOST_ALLOWLIST=sandport.example.org
```

`PLATINUM_TARGET=prod` selects the standard URL and key variables. The `local` target selects `PLATINUM_API_URL_LOCAL` and `PLATINUM_API_KEY_LOCAL`. The Sandport backend stays fixed.

Leave region and residential proxy options disabled. Set `PLATINUM_TEMPLATE` only for a registered fallback image that runs the Kortix agent. The default Alpine image alone cannot run a session.

## Verify a session

Kortix uploads the compressed context, registers a build and polls for readiness. Builds allow 1 GiB compressed, 4 GiB expanded and 10 minutes. With a ready Sandport build, `POST /v1/templates/from-patch` layers up to four signed gzip file uploads on a new image.

Proxy the agent’s private port 8000 through Kortix. Forward WebSocket upgrades and event streams. Keep signed URLs out of logs and privileged cookies off the shared preview origin.

1. Confirm `runtimeReady` on the agent’s `/kortix/health` endpoint. The sandbox’s `agent_ready` field only means the sandbox is running.
2. Run a real model turn and save a workspace file.
3. Stop and reopen the session. Verify both the file and the conversation.

If the file survives a sandbox replacement but the conversation disappears, check where the agent writes its transcript. In the isolated test, `KORTIX_PI_STATE_DIR=/workspace/.pi` places it on the same [private volume](/sandport/storage/#keep-a-workspace-across-replacements) as the workspace. A file in the old container’s writable layer disappears when you delete that container.

The [isolated agent check](/sandport/kortix-test/) uses an operator-supplied Kortix agent and entrypoint. The v1.0.0 check used the CompanyOS 1.4.4-slim agent revision `38afee6`, a scripted tool call and a separate local Qwen3 model turn. It stores the test transcript on a workspace volume. The complete CompanyOS UI and desktop flow still require separate testing.

To roll back, stop provisioning on the test instance, delete only its disposable sandboxes and restore the prior provider settings.
