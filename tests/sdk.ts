import { Platinum } from "@platinum-dev/sdk";
import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const binary = process.env.SANDPORT_BIN;
if (!binary) throw Error("Set SANDPORT_BIN to a static Sandport binary");

for (const backend of ["local", "docker"]) {
  const dir = await mkdtemp(join(tmpdir(), "sandport-sdk-"));
  const token = crypto.randomUUID();
  const socket = Bun.listen({ hostname: "127.0.0.1", port: 0, socket: { data() {} } });
  const addr = "127.0.0.1:" + socket.port;
  socket.stop(true);
  const url = "http://" + addr;
  const server = Bun.spawn([
    resolve(binary), "-backend", backend, "-image", "caddy:2.10.2-alpine",
    "-listen", addr, "-data", dir,
  ], {
    env: { PATH: process.env.PATH, HOME: dir, SANDPORT_KEY: token },
    stderr: "inherit", stdout: "ignore",
  });
  const client = new Platinum({ url, token, regionalRouting: false });
  try {
    for (let i = 0; ; i++) {
      if (server.exitCode !== null || i === 100) throw Error("Sandport failed to start");
      if (await fetch(url + "/healthz").then(r => r.ok, () => false)) break;
      await Bun.sleep(50);
    }
    assert.equal((await client.regions.list())[0].region, "local");
    assert.equal((await client.templates.list())[0].name,"default");
    const sbx = await client.sandboxes.create(
      { template: "default", env: { MESSAGE: "worked" } }, { waitForRunning: true },
    );
    try {
      assert.equal((await sbx.exec('echo "$MESSAGE"')).stdout, "worked\n");
      assert.equal((await client.sandboxes.list()).rows[0].id, sbx.id);
      const file = "/workspace/d/out";
      await sbx.files.mkdir("/workspace/d");
      await sbx.files.write(file, "hello", { atomic: true });
      assert.equal(new TextDecoder().decode(await sbx.files.read(file)), "hello");
      const range = await sbx.files.readRange(file, { offset: 1, length: 2 });
      assert.equal(new TextDecoder().decode(range.data), "el");
      assert.equal(range.totalBytes, 5);
      assert.equal(range.eof, false);
      assert.equal((await sbx.files.list("/workspace/d"))[0].name, "out");
      await sbx.rename("sdk-test");
      if (backend === "docker") {
        await sbx.pause();
        assert.equal((await client.sandboxes.get(sbx.id)).state, "stopped");
        await sbx.resume();
        assert.equal((await client.sandboxes.get(sbx.id)).state, "running");
      }
      await sbx.stop({ waitForStopped: true, memory: "discard" });
      await sbx.start({ waitForRunning: true });
      assert.equal((await sbx.exec(["cat", file])).stdout, "hello");
      await sbx.files.delete("/workspace/d", { recurse: true });
      assert.equal(await sbx.files.exists(file), false);
    } finally {
      await sbx.delete();
    }
    assert.equal((await client.sandboxes.list()).rows.length, 0);
    console.log("Platinum SDK passed", backend);
  } finally {
    server.kill();
    await server.exited;
    await rm(dir, { recursive: true, force: true });
  }
}
