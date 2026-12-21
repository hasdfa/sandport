import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { parseArgs } from "node:util";
import { binaryOptions, binaryUsage, type Candidate, candidates, fingerprints, stopServer } from "./candidates";

const { values } = parseArgs({
  args: Bun.argv.slice(2),
  options: binaryOptions,
});
if (!values.go || !values.bun) throw Error("Usage: bun tests/capacity.ts " + binaryUsage);
const builds = candidates(values);

const interruption = new AbortController();
for (const signal of ["SIGINT", "SIGTERM"] as const) {
  process.once(signal, () => interruption.abort());
}
process.env.NO_PROXY = "127.0.0.1";

type Counts = Record<string, number>;
interface Box { id: string; name: string; state: string; runtime: string }
interface Reply extends Box { replayed?: boolean; code?: string }
interface Page { rows: Box[]; offset: number; limit: number; total: number; has_more: boolean }
interface Phase {
  name: string; count: number; concurrency: number; elapsedMs: number;
  httpStatuses: Counts; errors: number; failures: Counts;
}

async function trial({ implementation, binary }: Candidate) {
  const socket = Bun.listen({ hostname: "127.0.0.1", port: 0, socket: { data() {} } });
  const addr = "127.0.0.1:" + socket.port;
  socket.stop(true);
  const origin = "http://" + addr;
  const dir = await mkdtemp(join(tmpdir(), "sandport-capacity-"));
  const key = crypto.randomUUID();
  const phases: Phase[] = [];
  const failures: string[] = [];
  const result = {
    implementation, phases, accepted: 0, rejected: 0, replays: 0, refilled: 0,
    clean: false, peakRssKiB: 0, failures, errors: 0,
  };
  let server: Bun.Subprocess | undefined;
  let statuses: Counts = {};

  async function phase(name: string, count: number, concurrency: number,
    task: (index: number) => Promise<string | undefined>) {
    statuses = {};
    let next = 0;
    const run: Phase = { name, count, concurrency, elapsedMs: 0, httpStatuses: statuses, errors: 0, failures: {} };
    const start = performance.now();
    async function worker() {
      while (next < count && !interruption.signal.aborted) {
        const problem = await task(next++).catch(() => "transport or invalid response");
        if (problem) {
          run.errors++;
          run.failures[problem] = (run.failures[problem] ?? 0) + 1;
        }
      }
    }
    await Promise.all(Array.from({ length: concurrency }, worker));
    run.elapsedMs = performance.now() - start;
    phases.push(run);
    interruption.signal.throwIfAborted();
  }

  async function api<T = Reply>(method: string, path: string, slot?: number) {
    const headers = new Headers({ Authorization: "Bearer " + key });
    if (slot !== undefined) {
      headers.set("Content-Type", "application/json");
      headers.set("Idempotency-Key", "capacity-" + slot);
    }
    const response = await fetch(origin + "/v1/sandboxes" + path, {
      method, headers, redirect: "error", signal: AbortSignal.timeout(15_000),
      body: slot === undefined ? undefined : JSON.stringify({ name: "slot-" + slot, template: "default" }),
    });
    const status = response.status;
    statuses[status] = (statuses[status] ?? 0) + 1;
    return { status, body: await response.json() as T };
  }

  const live = new Map<string, number>();
  const all = new Set<string>();
  function matches(box: Box, slot: number) {
    return box.name === "slot-" + slot && box.runtime === "local" && box.state === "running";
  }
  async function fill(refill: boolean) {
    await phase(refill ? "refill" : "fill", refill ? 64 : 80, 16, async slot => {
      const { status, body } = await api("POST", "", slot);
      if (!refill && status === 409 && body.code === "capacity") {
        result.rejected++;
        return;
      }
      if (status !== 201 || body.replayed || !matches(body, slot) || !/^sbx_[a-f0-9]{32}$/.test(body.id)) {
        return "unexpected create response";
      }
      if (all.has(body.id)) return "reused sandbox ID";
      all.add(body.id);
      live.set(body.id, slot);
    });
    if (live.size !== 64) failures.push(refill ? "refill count" : "accepted count");
  }
  async function verifyList(name: string, total: number) {
    const seen = new Set<string>();
    const limit = 16;
    await phase(name, Math.max(1, total / limit), 1, async index => {
      const offset = index * limit;
      const { status, body } = await api<Page>("GET", "?paginated=true&limit=" + limit + "&offset=" + offset);
      if (status !== 200 || body.total !== total || body.limit !== limit || body.offset !== offset ||
        body.has_more !== (offset + limit < total) || body.rows.length !== Math.min(limit, total)) {
        return "pagination mismatch";
      }
      for (const box of body.rows) {
        const slot = live.get(box.id);
        if (slot === undefined || !matches(box, slot) || seen.has(box.id)) return "unknown or repeated sandbox";
        seen.add(box.id);
      }
    });
    if (seen.size !== total || live.size !== total) failures.push(name + " count");
  }
  async function drain(name: string) {
    const ids = [...live.keys()];
    await phase(name, ids.length, 16, async index => {
      const id = ids[index]!;
      const { status, body } = await api("DELETE", "/" + id);
      if (status !== 200 || body.id !== id || body.state !== "deleted") return "delete mismatch";
      live.delete(id);
    });
    await verifyList(name + "_empty", 0);
  }

  try {
    server = Bun.spawn([binary, "-backend", "local", "-listen", addr, "-data", dir], {
      env: { PATH: process.env.PATH, HOME: dir, SANDPORT_KEY: key },
      stdout: "ignore", stderr: "inherit", detached: true,
    });
    const deadline = performance.now() + 10_000;
    for (;;) {
      interruption.signal.throwIfAborted();
      if (server.exitCode !== null || performance.now() >= deadline) throw Error("startup");
      const ready = await fetch(origin + "/healthz", { redirect: "error", signal: AbortSignal.timeout(500) })
        .then(async r => r.ok && (await r.json() as { backend: string }).backend === "local", () => false);
      if (ready) break;
      await Bun.sleep(20);
    }

    await fill(false);
    result.accepted = live.size;
    if (result.rejected !== 16) failures.push("capacity rejection count");
    await verifyList("full", 64);
    const first = live.entries().next().value;
    if (first) {
      const [id, slot] = first;
      await phase("retry_full", 32, 32, async () => {
        const { status, body } = await api("POST", "", slot);
        if (status !== 200 || body.id !== id || body.replayed !== true || !matches(body, slot)) return "replay mismatch";
        result.replays++;
      });
    }
    if (result.replays !== 32) failures.push("replay count");
    await verifyList("after_retries", 64);
    await drain("delete");
    // Reusing the names and keys must allocate entirely new IDs after deletion.
    await fill(true);
    result.refilled = all.size - result.accepted;
    if (result.refilled !== 64) failures.push("new sandbox count");
    await verifyList("refilled", 64);
    await drain("cleanup");
    const ids = [...all];
    await phase("deleted_ids", ids.length, 16, async index => {
      const { status, body } = await api("GET", "/" + ids[index]);
      if (status !== 404 || body.code !== "sandbox_not_found") return "expected deleted ID to be absent";
    });
    result.clean = live.size === 0 && phases.slice(-3).every(p => p.errors === 0);
    const status = await Bun.file("/proc/" + server.pid + "/status").text();
    result.peakRssKiB = Number(status.match(/^VmHWM:\s+(\d+) kB/m)?.[1] ?? 0);
    if (!result.peakRssKiB) failures.push("missing process memory reading");
  } catch {
    failures.push(interruption.signal.aborted ? "interrupted" : "server startup or trial failure");
  } finally {
    if (server) await stopServer(server);
    await rm(dir, { recursive: true, force: true });
  }
  result.errors = failures.length + phases.reduce((n, p) => n + p.errors, 0);
  return result;
}

const metadata = {
  startedAt: new Date().toISOString(), backend: "local", clientBun: Bun.version, capacity: 64,
  ...await fingerprints(builds),
};
const runs = [];
for (const build of builds) {
  if (interruption.signal.aborted) break;
  runs.push(await trial(build));
}
console.log(JSON.stringify({ metadata, runs }, null, 2));
export type Capacity = { metadata: typeof metadata; runs: typeof runs };
if (interruption.signal.aborted || runs.some(run => run.errors)) process.exitCode = 1;
