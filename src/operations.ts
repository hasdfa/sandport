import { normalize } from "node:path";
import { z } from "zod";
import { container, local } from "./backend";
import type { Box } from "./boxes";
import { type Config, fail, readBody, readJSON, unsupported } from "./common";

const command = z.object({
  cmd: z.union([z.string(), z.array(z.string()).min(1)]),
  timeout_ms: z.int().default(0),
});

export async function operation(req: Request, url: URL, action: string) {
  if (action === "exec" && req.method === "POST") {
    const parsed = command.safeParse(await readJSON(req));
    if (!parsed.success) fail(400, "invalid_command", "Expected a command string or argv");
    const { cmd, timeout_ms } = parsed.data;
    const Cmd = typeof cmd === "string" ? ["/bin/sh", "-c", cmd] : cmd;
    if (!Cmd[0] || Cmd.some(arg => arg.includes("\0"))) fail(400, "invalid_command", "Invalid arguments");
    const TimeoutMS = timeout_ms || 30000;
    if (TimeoutMS < 100 || TimeoutMS > 300000) fail(400, "invalid_timeout", "Use 100–300000 ms");
    return { Op: "exec", Cmd, TimeoutMS };
  }

  const q = url.searchParams;
  const Path = q.get("path") ?? "";
  const mode = q.get("mode");
  if (mode !== null && !/^[0-7]{1,4}$/.test(mode)) fail(400, "invalid_mode", "Expected octal permissions");
  function range(key: string) {
    const raw = q.get(key) ?? "0";
    if (!/^\d+$/.test(raw) || !Number.isSafeInteger(Number(raw))) fail(400, "invalid_range", "Invalid file range");
    return Number(raw);
  }
  const options = { Path, Mode: mode === null ? 0 : parseInt(mode, 8) | 0o10000,
    Offset: range("offset"), Limit: range("limit"), Recurse: ["true", "1"].includes(q.get("recurse") ?? "") };
  const ops: Record<string, string> = {
    "GET files": "get", "GET files/list": "list", "GET files/stat": "stat",
    "POST files/mkdir": "mkdir", "PUT files": "put", "PUT files/atomic": "atomic", "DELETE files": "delete",
  };
  const Op = ops[req.method + " " + action];
  if (!Op) unsupported();
  if (Op === "delete" && ["/", ".", "./"].includes(normalize(Path))) {
    fail(400, "invalid_path", "Cannot remove the guest root");
  }
  const Data = req.method === "PUT" ? (await readBody(req, 16 << 20)).toString("base64") : undefined;
  return { Op, ...options, Data };
}

const reply = z.object({
  Status: z.int().min(200).max(599),
  Body: z.unknown(),
  Total: z.int().nonnegative(),
  Data: z.string().nullable(),
});

export async function guest(config: Config, box: Box, request: Awaited<ReturnType<typeof operation>>,
  client: AbortSignal, lifecycle: AbortSignal) {
  const cmd = config.backend === "local" ? local(config, box, false)
    : { cmd: ["docker", "exec", "-i", container(box), "/.sandport", "--guest"] };
  const timeout = Math.max(request.TimeoutMS ?? 0, 30000) + 5000;
  const signal = AbortSignal.any([client, lifecycle, AbortSignal.timeout(timeout)]);
  if (signal.aborted) fail(409, "sandbox_not_running", "Operation canceled");
  const child = Bun.spawn({ ...cmd, stdin: Buffer.from(JSON.stringify(request)), stdout: "pipe",
    stderr: "ignore", signal, killSignal: "SIGKILL" });
  try {
    const chunks: Uint8Array[] = [];
    let length = 0;
    for await (const chunk of child.stdout) {
      length += chunk.byteLength;
      if (length >= 24 << 20) {
        child.kill("SIGKILL");
        break;
      }
      chunks.push(chunk);
    }
    const code = await child.exited;
    if (code !== 0 || signal.aborted) throw Error();
    const result = reply.parse(JSON.parse(Buffer.concat(chunks).toString()));
    if (request.Op === "get" && result.Status === 200) {
      const bytes = Buffer.from(result.Data ?? "", "base64");
      return new Response(bytes, { headers: {
        "Content-Type": "application/octet-stream", "X-Total-Bytes": String(result.Total),
        "X-Pt-Eof": String(("Offset" in request ? request.Offset : 0) + bytes.length >= result.Total),
      } });
    }
    return Response.json(result.Body, { status: result.Status });
  } catch {
    if (signal.aborted) fail(504, "timeout", "Guest operation did not complete");
    fail(502, "guest_failed", "Guest helper failed");
  }
}
