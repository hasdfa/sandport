import { expect, test } from "bun:test";
import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { installGuest } from "../src/backend";
import { Boxes } from "../src/boxes";
import { type Config, randomID } from "../src/common";

test("local commands stay isolated and the idle and TTL sweeps survive a restart", async () => {
  const dir = mkdtempSync(join(tmpdir(), "sandport-sweep-"));
  const c: Config = { dir, key: randomID(), backend: "local", origin: "http://127.0.0.1",
    builds: false, internet: false, template: "default", image: "" };
  try {
    installGuest(c);
    let boxes = new Boxes(c);
    await boxes.init();
    async function call(path: string, method: string, data?: unknown) {
      const url = new URL("/v1/sandboxes" + path, c.origin);
      return boxes.handle(new Request(url.href, { method, body: JSON.stringify(data) }), url);
    }
    const created = await call("", "POST", { name: "test", ttl_seconds: 600, auto_stop_minutes: 1 });
    expect(created.status).toBe(201);
    const { id } = await created.json() as { id: string };
    const path = "/" + id;
    const run = (cmd: string) => call(path + "/exec", "POST", { cmd });
    const isolated = await run(`set -e
      test ! -e /home
      test ! -e /etc/passwd
      test "$(hostname)" = sandbox
      grep -Eq '^CapEff:[[:space:]]+0+$' /proc/self/status
      grep -Eq '^NoNewPrivs:[[:space:]]+1$' /proc/self/status
      test "$(wc -l < /proc/self/net/dev)" = 3
      echo ok > /workspace/saved
      echo temp > /tmp/ephemeral`);
    expect(await isolated.json()).toMatchObject({ result: { exit_code: 0 } });
    const pending = run("touch started; (sleep 0.6; touch survived) & wait");
    const workspace = join(dir, "boxes", id, "workspace");
    for (let i = 0; i < 100 && !existsSync(join(workspace, "started")); i++) await Bun.sleep(10);
    expect(existsSync(join(workspace, "started"))).toBeTrue();
    await boxes.sweep(Date.now() + 120000);
    await expect(pending).rejects.toMatchObject({ status: 504 });
    await Bun.sleep(700);
    expect(existsSync(join(workspace, "survived"))).toBeFalse();
    boxes = new Boxes(c);
    await boxes.init();
    expect(await (await call(path, "GET")).json()).toMatchObject({ state: "stopped" });
    await expect(run("true")).rejects.toMatchObject({ status: 409 });
    await call(path + "/start", "POST");
    expect(await (await run("test ! -e /tmp/ephemeral && cat saved")).json())
      .toMatchObject({ result: { exit_code: 0, stdout: "ok\n" } });
    await boxes.sweep(Date.now() + 660000);
    await expect(call(path, "GET")).rejects.toMatchObject({ status: 404 });
    expect(existsSync(workspace)).toBeFalse();
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}, 10000);
