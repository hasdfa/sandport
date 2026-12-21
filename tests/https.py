"""Opt-in local HTTPS test. Set SANDPORT_BIN and install requests and OpenSSL."""

import os
import secrets
import socket
import subprocess
import tempfile
import time
from pathlib import Path

import requests


def smoke(root, binary):
    cert, key = root / "cert.pem", root / "key.pem"
    subprocess.run([
        "openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
        "-keyout", key, "-out", cert, "-subj", "/CN=127.0.0.1",
        "-addext", "subjectAltName=IP:127.0.0.1",
    ], check=True, stderr=subprocess.PIPE, timeout=30)
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        addr = f"127.0.0.1:{sock.getsockname()[1]}"
    origin = "https://" + addr
    token = secrets.token_hex(32)
    env = {"HOME": str(root), "PATH": os.environ["PATH"], "SANDPORT_KEY": token}
    args = [binary, "-listen", addr, "-backend", "local", "-data", root / "data",
            "-tls-cert", cert, "-tls-key", key]
    with requests.Session() as http, subprocess.Popen(args, cwd=root, env=env) as server:
        http.trust_env = False
        http.verify = str(cert)

        def request(method, path, expected=200, **kwargs):
            res = http.request(method, origin + path, allow_redirects=False, **kwargs)
            if res.status_code != expected:
                raise AssertionError(f"{method} {path} returned {res.status_code}, expected {expected}")
            return res

        try:
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:
                if server.poll() is not None:
                    raise RuntimeError(f"Sandport exited during startup with {server.returncode}")
                try:
                    health = request("GET", "/healthz", timeout=1).json()
                    break
                except requests.exceptions.SSLError:
                    raise
                except requests.ConnectionError:
                    time.sleep(0.05)
            else:
                raise TimeoutError("Sandport HTTPS listener did not become ready")
            if health.get("backend") != "local":
                raise AssertionError("Expected the local backend")

            base = "/v1/sandboxes"
            request("GET", base, 401, timeout=5)
            http.headers["Authorization"] = "Bearer " + token
            box = base + "/" + request("POST", base, 201, json={}, timeout=10).json()["id"]
            try:
                data = bytes(range(256)) * 65536
                query = "?path=/workspace/large"
                write = request("PUT", box + "/files/atomic" + query, data=data, timeout=30).json()
                if not write.get("ok") or write.get("bytes") != len(data):
                    raise AssertionError("Atomic write did not acknowledge all 16 MiB")
                if request("GET", box + "/files" + query, timeout=30).content != data:
                    raise AssertionError("16 MiB HTTPS read did not match the written bytes")
            finally:
                request("DELETE", box, timeout=10)
            request("GET", box, 404, timeout=5)
            print(f"{binary.name} passed verified TLS, authentication, 16 MiB transfer and deletion")
        finally:
            server.terminate()
            try:
                server.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server.kill()


if __name__ == "__main__":
    if not os.getenv("SANDPORT_BIN"):
        raise SystemExit("Set SANDPORT_BIN to a Sandport executable")
    with tempfile.TemporaryDirectory(prefix="sandport-https-") as directory:
        smoke(Path(directory), Path(os.environ["SANDPORT_BIN"]).resolve(strict=True))
