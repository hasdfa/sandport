import assert from "node:assert/strict"
import { execFileSync } from "node:child_process"
import { copyFile, mkdtemp, rename, rm } from "node:fs/promises"
import { tmpdir } from "node:os"
import { join, resolve } from "node:path"
import { Platinum } from "@platinum-dev/sdk"

const binary = resolve(process.env.SANDPORT_BIN || "target/x86_64-unknown-linux-musl/release/sandport")
const previous = process.env.SANDPORT_PREVIOUS_BIN
const backend = process.argv[2] || "docker"
assert.ok(["local", "docker"].includes(backend))
const root = await mkdtemp(join(tmpdir(), "sandport-sdk-"))
const key = crypto.randomUUID()
const env = { PATH: process.env.PATH, HOME: root, SANDPORT_KEY: key }

async function server(bin, dir, check) {
  const reserve = Bun.listen({ hostname: "127.0.0.1", port: 0, socket: { data() {} } })
  const addr = "127.0.0.1:" + reserve.port
  reserve.stop(true)
  const url = "http://" + addr
  const args = ["--backend", backend, "--listen", addr, "--data", dir]
  const child = Bun.spawn([bin, ...(bin === binary ? ["serve"] : []), ...args], { env, stderr: "inherit" })
  const client = new Platinum({ url, token: key, regionalRouting: false })
  try {
    for (let i = 0; i <= 200; i++) {
      if (child.exitCode != null || i === 200) throw new Error("Sandport failed to start")
      if (await fetch(url + "/healthz").then(r => r.ok).catch(() => false)) break
      await Bun.sleep(50)
    }
    await check(client)
  } finally {
    child.kill()
    await child.exited
  }
}

async function conformance(client) {
  if (backend === "docker") {
    await client.volumes.create("workspace", { type: "block" })
    await client.volumes.create("assets", { type: "sharedfs" })
    const listed = []
    for await (const volume of client.volumes.list({ limit: 1 })) {
      listed.push([volume.name, volume.type])
    }
    assert.deepEqual(listed, [["assets", "sharedfs"], ["workspace", "block"]])
    await client.volumes.delete("assets")
    await client.volumes.delete("workspace")
  }
  const sbx = await client.sandboxes.create({
    template: "default", env: { COLOR: "blue", REMOVE: "old" }, ttl_seconds: 300,
  }, { waitForRunning: true })
  try {
    assert.equal((await client.sandboxes.list()).rows[0].id, sbx.id)
    assert.equal((await sbx.exec('echo "$COLOR"')).stdout, "blue\n")
    const updated = await sbx.setEnv({ COLOR: "green", REMOVE: null })
    assert.deepEqual(updated.env_var_keys, ["COLOR"])
    assert.ok(!JSON.stringify(updated).includes("green"))
    assert.equal((await sbx.exec('echo "$COLOR$REMOVE"')).stdout, "green\n")
    const dir = "/workspace/example", file = dir + "/sample.txt"
    await sbx.files.mkdir(dir)
    await sbx.files.write(file, "hello", { atomic: true })
    assert.deepEqual(await sbx.files.find(dir, "*.txt"), [file])
    assert.deepEqual(await sbx.files.grep(dir, "hello"), [file + ":1:hello"])
    let changed = false
    for await (const event of sbx.files.watch(dir, { intervalMs: 200, maxSeconds: 10 })) {
      if (event.event === "ready") await sbx.files.replace(dir, "hello", "world", { glob: "*.txt" })
      if (event.event === "change" && event.data.path === file) {
        changed = true
        break
      }
    }
    assert.ok(changed)
    assert.equal(new TextDecoder().decode(await sbx.files.read(file)), "world")
    const proc = await sbx.process.start('cat && echo "$COLOR$REMOVE"', { cwd: dir })
    await proc.stdin("test\n", { close: true })
    assert.equal((await proc.wait({ timeoutMs: 10000 })).exit_code, 0)
    assert.equal((await proc.logs()).stdout_text, "test\ngreen\n")
    let streamed = "", exited = false
    for await (const event of proc.stream({ reconnect: false, maxSeconds: 5 })) {
      if (event.type === "stdout") streamed += event.text
      if (event.type === "exit") exited = event.exit_code === 0
    }
    assert.equal(streamed, "test\ngreen\n")
    assert.ok(exited)
    const metrics = await sbx.metrics()
    assert.equal(metrics.state, "running")
    if (backend === "docker") {
      assert.equal(typeof metrics.mem_used_mb, "number")
      assert.equal(typeof metrics.cpu_pct, "number")
    }
    await sbx.rename("sdk-test")
    await sbx.stop({ waitForStopped: true, memory: "discard" })
    await sbx.start({ waitForRunning: true })
    assert.equal((await sbx.exec(["cat", file])).stdout, "world")
    assert.equal((await sbx.exec('echo "$COLOR$REMOVE"')).stdout, "green\n")
    await sbx.files.delete(dir, { recurse: true })
    assert.equal(await sbx.files.exists(file), false)
  } finally {
    await sbx.delete()
  }
  assert.equal((await client.sandboxes.list()).rows.length, 0)
  console.log("Platinum SDK conformance passed on", backend)
}

async function upgrade(old) {
  const data = join(root, "upgrade"), rollback = join(root, "rollback"), archive = join(root, "prior.tar")
  let id
  await server(old, data, async client => {
    const sbx = await client.sandboxes.create({ template: "default" }, { waitForRunning: true })
    id = sbx.id
    await sbx.files.write("/workspace/before", "saved")
    await sbx.stop({ waitForStopped: true, memory: "discard" })
  })
  execFileSync(old, ["--data", data, "--backup", archive], { env })
  async function check(client) {
    const sbx = await client.sandboxes.connect(id)
    await sbx.start({ waitForRunning: true })
    assert.equal((await sbx.exec("cat /workspace/before")).stdout, "saved")
    await sbx.delete()
  }
  await server(binary, data, check)
  execFileSync(binary, ["verify-backup", archive], { env })
  execFileSync(old, ["--data", rollback, "--restore", archive], { env })
  await server(old, rollback, check)
  console.log("Previous release upgrade and restore into the old version passed")
}

async function dockerUpgrade(old) {
  const legacy = execFileSync(old, ["--version"], { encoding: "utf8" }).trim() === "sandport 0.6.0"
  const data = join(root, "upgrade"), live = join(root, "sandport")
  await copyFile(old, live)
  let id
  await server(live, data, async client => {
    const sbx = await client.sandboxes.create({
      template: "default", env: { KEEP: "first", REMOVE: "second" }, ttl_seconds: 300,
    }, { waitForRunning: true })
    id = sbx.id
  })
  await copyFile(binary, live + ".new")
  await rename(live + ".new", live)
  await server(live, data, async client => {
    const sbx = await client.sandboxes.connect(id)
    try {
      const updated = await sbx.setEnv({ REMOVE: null, ADD: "third" })
      assert.ok(updated.env_var_keys.includes("KEEP") && updated.env_var_keys.includes("ADD"))
      assert.ok(!updated.env_var_keys.includes("REMOVE"))
      // The still-running container has the old helper mounted until the next stop/start.
      if (legacy) {
        await assert.rejects(sbx.exec("touch /workspace/wrong-helper"))
      } else {
        assert.equal((await sbx.exec('echo "$KEEP-$REMOVE-$ADD"')).stdout, "first--third\n")
      }
      await sbx.stop({ waitForStopped: true, memory: "discard" })
      await sbx.start({ waitForRunning: true })
      assert.equal(await sbx.files.exists("/workspace/wrong-helper"), false)
      assert.equal((await sbx.exec('echo "$KEEP-$REMOVE-$ADD"')).stdout, "first--third\n")
    } finally {
      await sbx.delete()
    }
  })
  console.log("Docker helper upgrade and environment checks passed")
}

try {
  await server(binary, join(root, "data"), conformance)
  if (previous && backend === "local") await upgrade(resolve(previous))
  if (previous && backend === "docker") await dockerUpgrade(resolve(previous))
} finally {
  await rm(root, { recursive: true, force: true })
}
