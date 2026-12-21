import { resolve } from "node:path";

export const binaryOptions = {
  go: { type: "string" },
  bun: { type: "string" },
  bytecode: { type: "string" },
  aot: { type: "string" },
  trim: { type: "string" },
  rust: { type: "string" },
} as const;
export const binaryUsage = "--go PATH --bun PATH [--bytecode PATH] [--aot PATH] [--trim PATH] [--rust PATH]";
type Implementation = keyof typeof binaryOptions;
export interface Candidate { implementation: Implementation; binary: string }

export function candidates(paths: Partial<Record<Implementation, string>>) {
  const selected: Candidate[] = [];
  for (const implementation of Object.keys(binaryOptions) as Implementation[]) {
    const path = paths[implementation];
    if (path === "") throw Error("Missing binary path for --" + implementation);
    if (path) selected.push({ implementation, binary: resolve(path) });
  }
  return selected;
}

export async function fingerprints(builds: Candidate[]) {
  const result: Partial<Record<Implementation, { bytes: number; sha256: string }>> = {};
  for (const { implementation, binary } of builds) {
    const file = Bun.file(binary);
    const hash = new Bun.CryptoHasher("sha256");
    for await (const chunk of file.stream()) hash.update(chunk);
    result[implementation] = { bytes: file.size, sha256: hash.digest("hex") };
  }
  return result;
}

export function runOrder(builds: Candidate[], round: number) {
  const start = round % builds.length;
  return [...builds.slice(start), ...builds.slice(0, start)];
}

export async function stopServer(server: Bun.Subprocess) {
  if (server.exitCode !== null || server.signalCode !== null) return;
  server.kill();
  const force = setTimeout(() => server.kill("SIGKILL"), 3000);
  const timeout = Promise.withResolvers<never>();
  const deadline = setTimeout(() => {
    server.unref();
    timeout.reject(Error("Server did not exit after SIGKILL"));
  }, 6000);
  try {
    await Promise.race([server.exited, timeout.promise]);
  } finally {
    clearTimeout(force);
    clearTimeout(deadline);
  }
}
