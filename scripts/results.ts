import assert from "node:assert/strict";
import type { Benchmark } from "../tests/bench";
import { binaryOptions } from "../tests/candidates";
import type { Capacity } from "../tests/capacity";

const dir = Bun.argv[2] ?? "dist/matrix";
const builds = Object.keys(binaryOptions) as (keyof typeof binaryOptions)[];
const capacity: Capacity = await Bun.file(dir + "/capacity.json").json();
assert.deepEqual(capacity.runs.map(r => r.implementation), builds);
for (const run of capacity.runs) {
  assert.deepEqual([run.accepted, run.rejected, run.replays, run.refilled], [64, 16, 32, 64]);
  assert(run.clean && run.errors === 0, "Failed capacity check for " + run.implementation);
}

const rows = [
  "backend,implementation,trial,phase,workers,operations,httpRequests,errors,elapsedMs," +
  "okOpsPerSec,p50Ms,p95Ms,p99Ms,serverCpuMs,startupMs,createMs,deleteMs,idleRssKiB,peakRssKiB",
];
let operations = 0, requests = 0;
for (const backend of ["docker", "local"]) {
  const { metadata, runs }: Benchmark = await Bun.file(dir + "/" + backend + ".json").json();
  assert.equal(metadata.backend, backend);
  assert.equal(metadata.repetitions, builds.length);
  assert.equal(runs.length, builds.length ** 2);
  for (const build of builds) {
    assert(metadata[build]);
    assert.deepEqual(metadata[build], capacity.metadata[build], "Binary changed for " + build);
  }
  for (const [i, run] of runs.entries()) {
    const round = Math.floor(i / builds.length);
    assert.equal(run.repetition, round + 1);
    assert.equal(run.implementation, builds[(i + round) % builds.length]);
    assert.equal(run.phases.length, backend === "docker" ? 9 : 10);
    for (const phase of run.phases) {
      const { name, count, concurrency, httpStatuses, errors } = phase;
      const responses = Object.values(httpStatuses).reduce((a, b) => a + b, 0);
      const calls = name === "mixed" ? 1.25 : ["file_roundtrip", "create_delete"].includes(name) ? 2 : 1;
      assert.equal(errors, 0, JSON.stringify(phase.failures));
      assert.equal(responses, count * calls);
      assert.equal((httpStatuses["200"] ?? 0) + (httpStatuses["201"] ?? 0), responses);
      operations += count;
      requests += responses;
      rows.push([
        backend, run.implementation, run.repetition, name, concurrency, count, responses, errors,
        phase.elapsedMs, phase.okOpsPerSec, phase.p50Ms, phase.p95Ms, phase.p99Ms, phase.serverCpuMs,
        run.startupMs, run.createMs, run.deleteMs, run.idleRssKiB, run.peakRssKiB,
      ].join(","));
    }
  }
}
console.error({ operations, requests, phases: rows.length - 1 });
console.log(rows.join("\n"));
