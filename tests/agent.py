"""Opt-in test with SANDPORT_BIN, KORTIX_AGENT_BIN and KORTIX_ENTRYPOINT paths.

Requires Python requests and a local Docker daemon with redis:8 already cached.
The image supplies Debian userspace only. The test starts no Redis server.
"""

import io
import os
import secrets
import socket
import subprocess
import tarfile
import tempfile
import time
from contextlib import ExitStack
from pathlib import Path

import requests


DOCKERFILE = b"""FROM redis:8
USER root
RUN groupadd -g 1000 kortix && useradd --create-home -u 1000 -g kortix kortix && mkdir -p /workspace /opt/kortix && chown kortix:kortix /workspace /opt/kortix
COPY --chmod=755 kortix-agent /usr/local/bin/kortix-agent
COPY --chmod=755 entrypoint.sh /usr/local/bin/kortix-entrypoint
WORKDIR /workspace
USER kortix
ENV HOME=/home/kortix
ENTRYPOINT ["/usr/local/bin/kortix-entrypoint"]
"""


def build_context(path, agent, entrypoint):
    with tarfile.open(path, "w:gz", compresslevel=1) as archive:
        definition = tarfile.TarInfo(".kortix-snapshot.Dockerfile")
        definition.size = len(DOCKERFILE)
        archive.addfile(definition, io.BytesIO(DOCKERFILE))
        archive.add(agent, arcname="kortix-agent")
        archive.add(entrypoint, arcname="entrypoint.sh")


def wait_for(label, ready, seconds=45):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        try:
            if ready():
                return
        except (requests.ConnectionError, requests.Timeout):
            pass
        time.sleep(0.25)
    raise TimeoutError(f"{label} never became ready")


def smoke(root, binary, agent, entrypoint):
    archive = root / "context.tar.gz"
    build_context(archive, agent, entrypoint)
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        addr = f"127.0.0.1:{sock.getsockname()[1]}"
    origin = "http://" + addr
    key = secrets.token_hex(32)
    env = {"HOME": str(root), "PATH": os.environ["PATH"], "SANDPORT_KEY": key}
    args = [binary, "-listen", addr, "-backend", "docker", "-builds", "-data", root / "data"]

    with subprocess.Popen(args, env=env) as server, requests.Session() as http, ExitStack() as cleanup:
        cleanup.callback(server.terminate)
        http.trust_env = False

        def api(method, path, **kwargs):
            reply = http.request(method, origin + "/v1" + path, timeout=60,
                                 headers={"Authorization": "Bearer " + key}, **kwargs)
            reply.raise_for_status()
            return reply.json() if reply.content else None

        def healthy():
            if server.poll() is not None:
                raise RuntimeError("Sandport exited during startup")
            return http.get(origin + "/healthz", timeout=1).status_code == 200

        wait_for("Sandport", healthy, 10)
        upload = api("POST", "/templates/from-build/presign", json={})
        with archive.open("rb") as context:
            response = http.put(upload["upload_url"], data=context, timeout=60, allow_redirects=False)
            assert response.status_code == 200, "Build context upload failed"
        template = api("POST", "/templates/from-build", json={
            "name": "agent-smoke", "context_s3_key": upload["context_s3_key"],
            "dockerfile": ".kortix-snapshot.Dockerfile",
            "entrypoint": "/usr/local/bin/kortix-entrypoint",
            "default_cpu": 2, "default_ram_mb": 4096, "default_disk_gb": 20,
        })
        template_path = "/templates/" + template["id"]
        cleanup.callback(api, "DELETE", template_path)

        def built():
            state = api("GET", template_path)["state"]
            if state == "failed":
                raise RuntimeError("Agent image build failed")
            return state == "ready"

        wait_for("Agent image", built, 620)
        service_key = secrets.token_hex(32)
        api("PUT", "/volumes/test-workspace", json={"sync_mode": "git"})
        cleanup.callback(api, "DELETE", "/volumes/test-workspace")
        box = api("POST", "/sandboxes?wait_for_state=running&wait_timeout_ms=60000", json={
            "template": template["id"], "name": "agent-smoke", "auto_resume": False,
            "expose": [{"port": 8000, "public": False}],
            "volumes": {"/workspace": {"volume": "test-workspace", "share": "private"}},
            "envVars": {
                "KORTIX_TOKEN": service_key, "KORTIX_MODEL": "kortix/test-model",
                "KORTIX_API_URL": "http://127.0.0.1:8008/v1",
                "KORTIX_LLM_BASE_URL": "http://127.0.0.1:8009/v1",
                "KORTIX_WORKSPACE_VOLUME": "1",
            },
        })
        path = "/sandboxes/" + box["id"]
        cleanup.callback(api, "DELETE", path)
        link = box["exposed"][0]
        health = link["url"].split("?")[0] + "/kortix/health"
        headers = {"x-pt-preview-token": link["token"], "Authorization": "Bearer " + service_key}

        def ready():
            res = http.get(health, headers=headers, timeout=3, allow_redirects=False)
            return res.status_code == 200 and res.json().get("runtimeReady") is True

        def run(*cmd):
            result = api("POST", path + "/exec", json={"cmd": cmd})["result"]
            assert result["exit_code"] == 0, f"Guest command {cmd[0]} failed"
            return result["stdout"].strip()

        for stage in ("initial", "restart"):
            if stage == "restart":
                api("POST", path + "/stop")
                assert api("GET", path)["state"] == "stopped"
                api("POST", path + "/start")
            assert http.get(health, timeout=3, allow_redirects=False).status_code == 403
            wait_for(f"Agent ({stage})", ready)
            assert run("id", "-u") == "1000"
            if stage == "initial":
                run("sh", "-ec", "echo persistent > /workspace/probe")
            assert run("cat", "/workspace/probe") == "persistent"
            print(f"{stage} passed with runtimeReady, private ingress, UID 1000 and workspace data")


if __name__ == "__main__":
    inputs = ["SANDPORT_BIN", "KORTIX_AGENT_BIN", "KORTIX_ENTRYPOINT"]
    if not all(os.getenv(name) for name in inputs):
        raise SystemExit("Set all three paths to run this test: " + ", ".join(inputs))
    paths = [Path(os.environ[name]).resolve(strict=True) for name in inputs]
    if not all(path.is_file() for path in paths):
        raise SystemExit("All three paths must point to regular files")
    with tempfile.TemporaryDirectory(prefix="sandport-agent-") as directory:
        smoke(Path(directory), *paths)
