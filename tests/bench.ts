import { mkdtemp, rm } from "node:fs/promises";
import { availableParallelism, cpus, release, tmpdir } from "node:os";
import { join } from "node:path";
import { parseArgs } from "node:util";
import { binaryOptions, binaryUsage, type Candidate, candidates, fingerprints, runOrder, stopServer } from "./candidates";

const { values } = parseArgs({
  args: Bun.argv.slice(2),
  options: {
    ...binaryOptions,
    backend: { type: "string", default: "local" },
    repetitions: { type: "string" },
  },
});
const { backend } = values;
const builds = candidates(values);
const repetitions = Number(values.repetitions ?? builds.length);
if (!values.go || !values.bun || (backend !== "local" && backend !== "docker") ||
    !Number.isInteger(repetitions) || repetitions < 1 || repetitions > 10) {
  throw Error("Usage: bun tests/bench.ts " + binaryUsage + " [--backend local|docker] [--repetitions 1..10]");
}

const docker = backend === "docker";
const image = "caddy:2.10.2-alpine";
const ticksPerSecond = Number(Bun.spawnSync(["getconf", "CLK_TCK"]).stdout.toString());
if (!(ticksPerSecond > 0)) throw Error("Cannot read system clock frequency");
process.env.NO_PROXY = "127.0.0.1";
const payload = Buffer.alloc(65536);
for (let i = 0; i < payload.length; i++) payload[i] = i % 256;
const interruption = new AbortController();
for (const signal of ["SIGINT", "SIGTERM"] as const) {
  process.once(signal, () => interruption.abort());
}

function check(ok: unknown, label: string): asserts ok {
  if (!ok) throw Error(label);
}

type Operation = (index: number) => Promise<void>;
type Counts = Record<string, number>;

async function measure(name: string, count: number, concurrency: number, op: Operation, httpStatuses: Counts) {
  const latencies: number[] = [];
  const failures: Counts = {};
  const start = performance.now();
  let next = 0;
  async function worker() {
    while (next < count && !interruption.signal.aborted) {
      const index = next++;
      const begin = performance.now();
      try {
        await op(index);
        latencies.push(performance.now() - begin);
      } catch (error) {
        const reason = error instanceof Error ? error.message : "unknown";
        failures[reason] = (failures[reason] ?? 0) + 1;
      }
    }
  }
  await Promise.all(Array.from({ length: concurrency }, worker));
  const elapsedMs = performance.now() - start;
  interruption.signal.throwIfAborted();
  latencies.sort((a, b) => a - b);
  const percentile = (q: number) => latencies[Math.ceil(latencies.length * q) - 1] ?? null;
  return {
    name, count, concurrency, elapsedMs, httpStatuses,
    errors: count - latencies.length, failures,
    okOpsPerSec: latencies.length * 1000 / elapsedMs,
    p50Ms: percentile(0.5), p95Ms: percentile(0.95), p99Ms: percentile(0.99),
  };
}

interface Box { id: string; state: string; runtime: string }
interface ExecReply { result: { ok: boolean; exit_code: number; stdout: string; stderr: string } }
interface WriteReply { ok: boolean; bytes: number }

async function trial({ implementation, binary }: Candidate, repetition: number) {
  const listener = Bun.listen({ hostname: "127.0.0.1", port: 0, socket: { data() {} } });
  const addr = "127.0.0.1:" + listener.port;
  listener.stop(true);
  const origin = "http://" + addr;
  const dir = await mkdtemp(join(tmpdir(), "sandport-bench-"));
  const key = crypto.randomUUID();
  const headers = { Authorization: "Bearer " + key };
  const start = performance.now();
  const server = Bun.spawn([
    binary, "-backend", backend, "-image", image, "-listen", addr, "-data", dir,
  ], {
    env: { PATH: process.env.PATH, HOME: dir, SANDPORT_KEY: key },
    stderr: "inherit", stdout: "ignore", detached: true,
  });
  const base = origin + "/v1/sandboxes";
  let statuses: Counts = {};

  async function request(method: string, path: string, body?: string | Buffer<ArrayBuffer>, expected = 200) {
    const response = await fetch(base + path, {
      method, body, redirect: "error", signal: AbortSignal.timeout(30_000),
      headers: typeof body === "string" ? { ...headers, "Content-Type": "application/json" } : headers,
    });
    const status = response.status;
    statuses[status] = (statuses[status] ?? 0) + 1;
    const bytes = Buffer.from(await response.arrayBuffer());
    check(status === expected, method + " HTTP " + status);
    return bytes;
  }

  async function json<T>(method: string, path: string, body?: string | Buffer<ArrayBuffer>, expected = 200): Promise<T> {
    return JSON.parse((await request(method, path, body, expected)).toString()) as T;
  }

  async function create() {
    const box = await json<Box>("POST", "", '{"template":"default"}', 201);
    check(/^sbx_[a-f0-9]{32}$/.test(box.id) && box.state === "running" && box.runtime === backend, "create mismatch");
    return box.id;
  }
  async function remove(id: string) {
    const reply = await json<Box>("DELETE", "/" + id);
    check(reply.id === id && reply.state === "deleted", "delete mismatch");
  }

  let ready = false;
  let clean = false;
  try {
    while (!ready) {
      interruption.signal.throwIfAborted();
      check(server.exitCode === null && performance.now() - start < 15_000, "Sandport failed to start");
      try {
        const res = await fetch(origin + "/healthz", { redirect: "error", signal: AbortSignal.timeout(500) });
        const health = await res.json() as { status: string; backend: string };
        ready = res.ok && health.status === "ok" && health.backend === backend;
      } catch {
        // A refused connection is expected while the listener starts.
      }
      if (!ready) await Bun.sleep(2);
    }
    const startupMs = performance.now() - start;
    const rss = async (field: "VmRSS" | "VmHWM") => {
      const status = await Bun.file("/proc/" + server.pid + "/status").text();
      const kb = status.match(new RegExp("^" + field + ":\\s+(\\d+) kB", "m"))?.[1];
      check(kb, "Cannot read Linux process memory");
      return Number(kb);
    };
    const idleRssKiB = await rss("VmRSS");
    const cpuMs = async () => {
      const stat = await Bun.file("/proc/" + server.pid + "/stat").text();
      const fields = stat.slice(stat.lastIndexOf(")") + 2).split(" ");
      return (Number(fields[11]) + Number(fields[12])) * 1000 / ticksPerSecond;
    };
    const creating = performance.now();
    const id = await create();
    const createMs = performance.now() - creating;
    const path = "/" + id;
    function verify(box: Box) {
      check(box.id === id && box.runtime === backend && box.state === "running", "sandbox state mismatch");
    }
    async function list() {
      const boxes = await json<Box[]>("GET", "");
      check(boxes.length === 1, "unexpected sandbox count");
      verify(boxes[0]!);
    }
    async function detail() {
      verify(await json<Box>("GET", path));
    }
    async function exec() {
      const { result } = await json<ExecReply>("POST", path + "/exec", '{"cmd":["sh","-c","printf ok"]}');
      check(result.ok && result.exit_code === 0 && result.stdout === "ok" && result.stderr === "", "exec mismatch");
    }
    async function files(index: number) {
      const query = "?path=/workspace/bench-" + index;
      const write = await json<WriteReply>("PUT", path + "/files/atomic" + query, payload);
      check(write.ok && write.bytes === payload.length, "write mismatch");
      const data = await request("GET", path + "/files" + query);
      check(data.equals(payload), "binary data mismatch");
    }

    // Warm up the HTTP pool and guest commands before starting measured phases.
    for (let i = 0; i < 8; i++) await Promise.all(Array.from({ length: 16 }, list));
    await detail();
    await exec();
    await files(-1);
    const phases: (Awaited<ReturnType<typeof measure>> & { serverCpuMs: number })[] = [];
    async function run(name: string, count: number, concurrency: number, op: Operation) {
      statuses = {};
      const before = await cpuMs();
      const result = await measure(name, count, concurrency, op, statuses);
      phases.push({ ...result, serverCpuMs: await cpuMs() - before });
    }
    await run("list", 2000, 1, list);
    await run("list", 10000, 16, list);
    await run("list", 25000, 64, list);
    await run("detail", docker ? 24 : 2000, 1, detail);
    await run("detail", docker ? 48 : 10000, 16, detail);
    await run("exec", docker ? 32 : 64, 1, exec);
    await run("exec", docker ? 64 : 160, 4, exec);
    await run("file_roundtrip", docker ? 24 : 32, 1, files);
    const mixed: Operation[] = [list, detail, exec, files];
    await run("mixed", docker ? 80 : 240, 4, i => mixed[i % mixed.length]!(i + 100));
    if (!docker) await run("create_delete", 24, 4, async () => remove(await create()));

    statuses = {};
    const deleting = performance.now();
    await remove(id);
    const deleteMs = performance.now() - deleting;
    const peakRssKiB = await rss("VmHWM");
    return { implementation, repetition, startupMs, idleRssKiB, createMs, deleteMs, peakRssKiB, phases };
  } finally {
    try {
      if (ready) {
        for (const box of await json<Box[]>("GET", "")) await remove(box.id);
        check((await json<Box[]>("GET", "")).length === 0, "Sandport cleanup failed");
      }
      clean = true;
    } finally {
      await stopServer(server);
      if (clean || !docker) await rm(dir, { recursive: true, force: true });
      else console.error("Docker cleanup needs inspection, retained data in", dir);
    }
  }
}

const metadata = {
  startedAt: new Date().toISOString(), backend, repetitions, image: docker ? image : undefined,
  clientBun: Bun.version, platform: process.platform, arch: process.arch, kernel: release(),
  cpu: cpus()[0]?.model, availableCPUs: availableParallelism(), fileBytes: payload.length,
  ...await fingerprints(builds),
};
const runs = [];
for (let i = 0; i < repetitions; i++) {
  for (const build of runOrder(builds, i)) {
    interruption.signal.throwIfAborted();
    console.error(backend, i + 1, build.implementation);
    runs.push(await trial(build, i + 1));
  }
}
console.log(JSON.stringify({ metadata, runs }, null, 2));
export type Benchmark = { metadata: typeof metadata; runs: typeof runs };
if (runs.some(run => run.phases.some(phase => phase.errors))) process.exitCode = 1;
