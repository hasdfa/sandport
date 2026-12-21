import { expect, test } from "bun:test";
import { mkdtemp, readdir, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const binary = process.env.SANDPORT_BIN;

function address() {
  const socket = Bun.listen({ hostname: "127.0.0.1", port: 0, socket: { data() {} } });
  const addr = "127.0.0.1:" + socket.port;
  socket.stop(true);
  return addr;
}

test.skipIf(!binary)("local API enforces limits, serializes retries and restores after restart", async () => {
  const dir = await mkdtemp(join(tmpdir(), "sandport-api-"));
  const key = crypto.randomUUID();
  const addr = address();
  const origin = "http://" + addr;
  const base = origin + "/v1/sandboxes";
  const auth = { Authorization: "Bearer " + key };
  const idempotent = { ...auth, "Idempotency-Key": "repeated-create" };
  let server: Bun.Subprocess | undefined;

  function spawn(listener: string, contender = false) {
    return Bun.spawn([resolve(binary!), "-listen", listener, "-backend", "local", "-data", dir], {
      env: { PATH: process.env.PATH, HOME: dir, SANDPORT_KEY: key, HOST_ONLY: "private" },
      stdout: "ignore", stderr: contender ? "ignore" : "inherit",
    });
  }
  async function start() {
    server = spawn(addr);
    for (let i = 0; i < 100 && server.exitCode === null; i++) {
      const ok = await fetch(origin + "/healthz", { signal: AbortSignal.timeout(1000) })
        .then(async r => r.ok && (await r.json() as { backend: string }).backend === "local", () => false);
      if (ok) return;
      await Bun.sleep(25);
    }
    throw Error("Sandport failed to start");
  }
  async function stop() {
    if (!server) return;
    server.kill();
    const force = setTimeout(() => server?.kill("SIGKILL"), 2000);
    await server.exited;
    clearTimeout(force);
    server = undefined;
  }
  async function api(method: string, path: string, status: number | number[], body?: string, headers: Record<string, string> = auth) {
    const response = await fetch(base + path, { method, body, headers, signal: AbortSignal.timeout(5000) });
    const text = await response.text();
    expect(Array.isArray(status) ? status : [status]).toContain(response.status);
    return { status: response.status, text, headers: response.headers };
  }

  try {
    await start();
    // A different listener rules out EADDRINUSE as the reason for the second process to exit.
    const contender = spawn(address(), true);
    try {
      const code = await Promise.race([contender.exited, Bun.sleep(2000).then(() => 0)]);
      expect(code).toBeGreaterThan(0);
    } finally {
      if (contender.exitCode === null) contender.kill("SIGKILL");
      await contender.exited;
    }
    await api("POST", "", 401, "{}", {});
    await api("GET", "", 401, undefined, { Authorization: "Bearer wrong" });
    for (const body of ['{"image":"arbitrary"}', '{"allow_internet_access":true}', '{"backend":"docker"}', '{"name":"bad"}{}']) {
      await api("POST", "", 400, body);
    }
    await api("POST", "", 501, '{"expose":[{"port":8000}]}');

    const body = JSON.stringify({ name: "one", envVars: { KEY: "guest-only-secret" }, auto_stop_minutes: 1, ttl_seconds: 600 });
    const responses = await Promise.all(Array.from({ length: 5 }, () =>
      api("POST", "?wait_for_state=running", [200, 201], body, idempotent)));
    expect(responses.filter(r => r.status === 201)).toHaveLength(1);
    const ids = responses.map(reply => {
      expect(reply.text).not.toContain("guest-only-secret");
      const row = JSON.parse(reply.text) as { id: string; replayed?: boolean };
      if (reply.status === 200) expect(row.replayed).toBeTrue();
      return row.id;
    });
    expect(new Set(ids).size).toBe(1);
    expect(ids[0]).toMatch(/^sbx_[a-f0-9]{32}$/);
    const path = "/" + ids[0];
    await api("POST", "", 409, "{}", idempotent);
    await api("POST", "", 409, body);
    const list = await api("GET", "?state=running&paginated=true&limit=2", 200);
    expect(JSON.parse(list.text)).toMatchObject({ total: 1, has_more: false, rows: [{ id: ids[0] }] });

    const exec = path + "/exec";
    await api("POST", exec, 400, '{"cmd":["echo",4]}');
    await api("POST", exec, 400, '{"cmd":["/proc/self/exe"]}');
    const timeout = await api("POST", exec, 200, '{"cmd":"sleep 30 & wait","timeout_ms":100}');
    expect(JSON.parse(timeout.text)).toMatchObject({ result: { ok: false, timed_out: true, exit_code: 124 } });
    const overflow = await api("POST", exec, 413, '{"cmd":["head","-c","1048577","/dev/zero"]}');
    expect(JSON.parse(overflow.text)).toMatchObject({ code: "output_too_large" });

    await api("PUT", path + "/files/atomic?path=/workspace/a", 200, "abcdef");
    const range = await api("GET", path + "/files?path=/workspace/a&offset=2&limit=2", 200);
    expect(range.text).toBe("cd");
    expect(range.headers.get("X-Total-Bytes")).toBe("6");
    expect(range.headers.get("X-Pt-Eof")).toBe("false");
    await api("PATCH", path, 200, '{"auto_resume":false,"name":"renamed"}');
    await api("POST", path + "/stop", 200);
    await api("POST", exec, 409, '{"cmd":"true"}');
    await api("POST", path + "/start", 200);

    await stop();
    await start();
    expect(JSON.parse((await api("GET", path, 200)).text)).toMatchObject({ name: "renamed", autoResume: false });
    const restored = await api("POST", exec, 200, JSON.stringify({
      cmd: 'printf %s "$KEY$SANDPORT_KEY$HOST_ONLY"; cat /workspace/a',
    }));
    expect(JSON.parse(restored.text)).toMatchObject({ result: { exit_code: 0, stdout: "guest-only-secretabcdef" } });
    await api("POST", path + "/archive", 200);
    await api("POST", exec + "?resume=true", 200, '{"cmd":"true"}');
    await api("DELETE", path, 200);
    await api("GET", path, 404);
    expect(await readdir(join(dir, "boxes"))).toHaveLength(0);
  } finally {
    await stop();
    await rm(dir, { recursive: true, force: true });
  }
}, 30_000);
