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

For Docker, check the local daemon, preloaded image, [bridge capacity](/sandport/storage/#reserve-docker-capacity) and Sandport executable path. In local mode, verify that the user can create unprivileged namespaces and the host has a merged `/usr`.
