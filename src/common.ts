import { randomBytes, timingSafeEqual } from "node:crypto";
import { renameSync, rmSync, writeFileSync } from "node:fs";

export interface Config {
  backend: "docker" | "local";
  dir: string;
  origin: string;
  key: string;
  image: string;
  template: string;
  builds: boolean;
  internet: boolean;
}

export class ApiError extends Error {
  constructor(public status: number, public code: string, message: string) {
    super(message);
  }
}

export function fail(status: number, code: string, message: string): never {
  throw new ApiError(status, code, message);
}

export function unsupported(): never {
  fail(501, "unsupported", "This operation is unavailable on this backend");
}

export const randomID = () => randomBytes(16).toString("hex");

export function equal(a: string, b: string): boolean {
  const x = Buffer.from(a), y = Buffer.from(b);
  return x.length === y.length && timingSafeEqual(x, y);
}

export async function readBody(req: Request, limit: number): Promise<Buffer> {
  const tooLarge = () => fail(413, "payload_too_large", `Maximum body size is ${limit} bytes`);
  if (Number(req.headers.get("content-length")) > limit) tooLarge();
  let length = 0;
  const chunks: Uint8Array[] = [];
  if (req.body) {
    for await (const chunk of req.body) {
      length += chunk.byteLength;
      if (length > limit) tooLarge();
      chunks.push(chunk);
    }
  }
  return Buffer.concat(chunks, length);
}

export async function readJSON<T = unknown>(req: Request, optional = false): Promise<T> {
  const bytes = await readBody(req, 2 << 20);
  if (optional && !bytes.length) return {} as T;
  try {
    return JSON.parse(bytes.toString("utf8"));
  } catch {
    fail(400, "invalid_request", "Expected a single JSON body up to 2 MiB");
  }
}

export function saveJSON(path: string, data: unknown): void {
  const tmp = path + "." + randomID();
  try {
    writeFileSync(tmp, JSON.stringify(data), { mode: 0o600, flag: "wx" });
    renameSync(tmp, path);
  } catch {
    rmSync(tmp, { force: true });
    fail(500, "storage_error", "Could not persist state");
  }
}

export class DockerError extends Error {
  constructor(readonly detail: string) {
    super("Docker operation failed");
  }
}

export async function docker(args: string[], input = ""): Promise<string> {
  const child = Bun.spawn(["docker", ...args], {
    stdin: Buffer.from(input), stdout: "pipe", stderr: "pipe", timeout: 20_000, killSignal: "SIGKILL",
  });
  const [code, out, err] = await Promise.all([child.exited, Bun.readableStreamToText(child.stdout), Bun.readableStreamToText(child.stderr)]);
  if (code !== 0) throw new DockerError(err);
  return out.trim();
}

// Keep lifecycle and mount decisions atomic across asynchronous Docker calls.
export class Serial {
  private tail = Promise.resolve();
  async run<T>(action: () => T | Promise<T>): Promise<T> {
    const previous = this.tail;
    const { promise, resolve } = Promise.withResolvers<void>();
    this.tail = promise;
    await previous;
    try {
      return await action();
    } finally {
      resolve();
    }
  }
}
