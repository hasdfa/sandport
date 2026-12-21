import {
  closeSync, createReadStream, createWriteStream, mkdirSync, mkdtempSync, openSync,
  readdirSync, readFileSync, readSync, rmdirSync, unlinkSync,
} from "node:fs";
import { join, normalize } from "node:path";
import { Readable } from "node:stream";
import { pipeline } from "node:stream/promises";
import { createGunzip } from "node:zlib";
import { Parser } from "tar";
import { z } from "zod";
import { ApiError, type Config, docker, equal, fail, randomID, readJSON, saveJSON, unsupported } from "./common";

const maxUpload = 1024 ** 3;
const maxExpanded = 4 * maxUpload;
const deadline = 10 * 60_000;
const base = "/v1/templates";
const region = z.enum(["", "local"]).optional();
const buildRequest = z.object({
  name: z.string().regex(/^[a-z0-9][a-z0-9._-]{0,127}$/),
  context_s3_key: z.string(),
  dockerfile: z.string().transform(name => name || "Dockerfile")
    .refine(name => /^[a-zA-Z0-9_.][a-zA-Z0-9_.-]{0,254}$/.test(name) && name !== "." && name !== "..")
    .default("Dockerfile"),
  entrypoint: z.string().max(4096).refine(s => !s.includes("\0")).optional(),
  default_cpu: z.int().min(0).max(8).optional(),
  default_ram_mb: z.int().min(0).max(16384).optional(),
  default_disk_gb: z.int().nonnegative().optional(),
  region,
});

type Template = Omit<z.infer<typeof buildRequest>, "region" | "context_s3_key" | "dockerfile"> & {
  id: string;
  state: "building" | "ready" | "failed" | "deleting";
  created_at: string;
  build_logs?: string;
};

interface Upload {
  signature: string;
  timer: ReturnType<typeof setTimeout>;
  controller?: AbortController;
  fd?: number;
}

async function available(image: string) {
  return docker(["image", "inspect", "--format", "{{.Id}}", "--", image]).then(() => true, () => false);
}

// Inspect the tar stream without extracting any client files on the host.
async function checkContext(path: string, dockerfile: string, signal: AbortSignal) {
  let found = false;
  let ended = false;
  let size = 0;
  const parser = new Parser({
    strict: true, zstd: false,
    onReadEntry(entry) {
      const name = normalize(entry.path);
      if (name.startsWith("/") || name === ".." || name.startsWith("../") || entry.size > maxExpanded) {
        throw Error("Invalid build context entry");
      }
      if (name === dockerfile) found = entry.type === "File" || entry.type === "OldFile";
      entry.resume();
    },
  });
  parser.on("eof", () => { ended = true; });
  await pipeline(createReadStream(path), createGunzip(), async (stream: AsyncIterable<Buffer>) => {
    for await (const chunk of stream) {
      // Prevent the tar parser's gzip autodetection from expanding a nested archive.
      if (!size && chunk[0] === 0x1f) throw Error("Unexpected archive");
      size += chunk.length;
      if (size > maxExpanded) throw Error("Oversized build context");
      if (!ended) parser.write(chunk);
    }
    parser.end();
    if (!found) throw Error("Missing Dockerfile");
  }, { signal });
}

export class Templates {
  private readonly dir: string;
  private readonly rows = new Map<string, Template>();
  private readonly uploads = new Map<string, Upload>();
  private building = 0;

  constructor(private readonly config: Config) {
    this.dir = join(config.dir, "templates");
  }

  async init() {
    mkdirSync(this.dir, { recursive: true, mode: 0o700 });
    const { backend, template, image } = this.config;
    if (backend === "docker") {
      for (const file of readdirSync(this.dir)) {
        if (!/^tpl_[0-9a-f]{32}\.json$/.test(file)) continue;
        const row: Template = JSON.parse(readFileSync(join(this.dir, file), "utf8"));
        if (row.id + ".json" !== file) throw Error("Invalid template record");
        if (row.state === "building") {
          row.state = "failed";
          row.build_logs = "[build failed] server restarted during build";
          this.save(row);
        }
        this.rows.set(row.id, row);
      }
      if (!image || !(await available(image))) return;
    }
    this.rows.set(template, { id: template, name: template, state: "ready", created_at: new Date().toISOString() });
  }

  private save(row: Template) {
    saveJSON(join(this.dir, row.id + ".json"), row);
  }

  private image(row: Template) {
    return row.id === this.config.template ? this.config.image : "sandport-template:" + row.id.slice(4);
  }

  resolve(ref: string) {
    let found = this.rows.get(ref);
    if (found?.state !== "ready") {
      found = undefined;
      for (const row of this.rows.values()) {
        if (row.state === "ready" && row.name === ref && (!found || row.created_at >= found.created_at)) found = row;
      }
    }
    if (found) return { ...found, image: this.image(found) };
  }

  async handle(req: Request, url: URL): Promise<Response> {
    const { pathname, searchParams } = url;
    const { method } = req;
    if (method === "GET" && pathname === base) {
      const limit = Number(searchParams.get("limit"));
      const start = Math.max(0, Number(searchParams.get("offset")) || 0);
      const name = searchParams.get("name");
      const rows = [...this.rows.values()].filter(row => !name || row.name === name)
        .sort((a, b) => b.created_at.localeCompare(a.created_at))
        .slice(start, start + (limit > 0 ? Math.min(limit, 200) : 50));
      return Response.json(rows.map(row => ({ ...row, build_logs: undefined })));
    }
    const match = /^\/v1\/templates\/([^/]+)(\/prepare)?$/.exec(pathname);
    const row = match && this.rows.get(match[1]);
    if (method === "GET" && match && !match[2]) {
      if (!row) fail(404, "template_not_found", "Template not found");
      return Response.json(row);
    }
    if (this.config.backend !== "docker") unsupported();
    if (method === "PUT" && /^\/upload\/[^/]+$/.test(pathname)) {
      return this.upload(req, pathname.slice(8), searchParams.get("signature") ?? "");
    }
    if (method === "POST") {
      if (pathname === base + "/from-patch") {
        const patch = z.object({ files: z.array(z.object({ s3_key: z.string() })).optional() })
          .safeParse(await readJSON(req, true));
        if (!patch.success) fail(400, "invalid_request", "Expected a list of patch files");
        for (const file of patch.data.files ?? []) this.discard(file.s3_key);
        fail(501, "not_supported", "Template patching is unavailable. Use a full build.");
      }
      if (pathname === base + "/from-build/presign" || pathname === base + "/from-build") {
        if (!this.config.builds) fail(501, "builds_disabled", "Docker template builds are disabled");
        return pathname.endsWith("/presign") ? this.presign(req) : this.fromBuild(req);
      }
      if (match?.[2]) {
        if (!row) fail(404, "template_not_found", "Template not found");
        if ((await readJSON<{ region?: string }>(req))?.region !== "local") {
          fail(400, "invalid_region", "Only the local region is available");
        }
        if (row.state !== "ready" || !await available(this.image(row))) {
          fail(409, "template_not_ready", "Template is not available on this host");
        }
        return Response.json({ template_id: row.id, region: "local", state: "ready", status: "ready" });
      }
    }
    if (method === "DELETE" && match && !match[2]) {
      if (!row) fail(404, "template_not_found", "Template not found");
      return this.remove(row);
    }
    unsupported();
  }

  private async remove(row: Template) {
    const { id, state } = row;
    if (id === this.config.template) fail(409, "template_in_use", "The configured template belongs to the operator");
    if (state !== "failed" && state !== "ready") fail(409, "build_in_progress", "Template is busy");
    row.state = "deleting";
    try {
      if (state === "ready") {
        const image = this.image(row);
        const out = await docker(["ps", "-aq", "--filter", "ancestor=" + image])
          .catch(() => fail(502, "docker_error", "Cannot check template usage"));
        const inUse = out.match(/\S+/g)?.length;
        if (inUse) {
          return Response.json({ error: "Template in use", code: "template_in_use", in_use: inUse }, { status: 409 });
        }
        await docker(["image", "rm", "--no-prune", image])
          .catch(() => fail(502, "docker_error", "Cannot remove template image"));
      }
      unlinkSync(join(this.dir, id + ".json"));
      this.rows.delete(id);
      return Response.json({ id, ok: true });
    } finally {
      row.state = state;
    }
  }

  private discard(key: string) {
    const upload = this.uploads.get(key);
    if (!upload) return;
    this.uploads.delete(key);
    clearTimeout(upload.timer);
    upload.controller?.abort();
    if (upload.fd !== undefined) closeSync(upload.fd);
  }

  private async presign(req: Request) {
    if (!z.object({ region }).safeParse(await readJSON(req, true)).success) {
      fail(400, "invalid_region", "Only the local region is available");
    }
    if (this.uploads.size >= 4) fail(429, "rate_limited", "Too many pending uploads");
    const key = randomID();
    const signature = randomID();
    const timer = setTimeout(() => this.discard(key), 15 * 60_000).unref();
    this.uploads.set(key, { signature, timer });
    return Response.json({
      upload_url: this.config.origin + "/upload/" + key + "?signature=" + signature,
      context_s3_key: key,
    }, { headers: { "Cache-Control": "no-store" } });
  }

  private async upload(req: Request, key: string, signature: string) {
    const upload = this.uploads.get(key);
    if (!upload?.signature || !equal(upload.signature, signature)) {
      fail(403, "invalid_upload", "Missing, expired or consumed upload signature");
    }
    upload.signature = "";
    let fd: number | undefined;
    try {
      if (Number(req.headers.get("content-length")) > maxUpload) fail(413, "upload_too_large", "Maximum upload size is 1 GiB");
      if (!req.body) fail(400, "invalid_context", "Expected a gzip upload");
      const path = join(this.dir, ".context-" + key);
      fd = openSync(path, "wx+", 0o600);
      unlinkSync(path);
      upload.controller = new AbortController();
      const signal = AbortSignal.any([AbortSignal.timeout(deadline), upload.controller.signal]);
      let bytes = 0;
      await pipeline(Readable.fromWeb(req.body), async function* (stream: AsyncIterable<Uint8Array>) {
        for await (const chunk of stream) {
          bytes += chunk.length;
          if (bytes > maxUpload) fail(413, "upload_too_large", "Maximum upload size is 1 GiB");
          yield chunk;
        }
      }, createWriteStream("/proc/self/fd/" + fd), { signal }).catch(error => {
        if (error instanceof ApiError) throw error;
        if (!this.uploads.has(key)) fail(403, "invalid_upload", "Upload expired");
        fail(400, "upload_error", "Could not read upload");
      });
      upload.controller = undefined;
      const magic = Buffer.alloc(2);
      readSync(fd, magic, 0, 2, 0);
      if (magic.readUInt16BE() !== 0x1f8b) fail(400, "invalid_context", "Expected a gzip upload");
      if (!this.uploads.has(key)) fail(403, "invalid_upload", "Upload expired");
      upload.fd = fd;
      return new Response(null);
    } finally {
      if (upload.fd === undefined) {
        if (fd !== undefined) closeSync(fd);
        this.discard(key);
      }
    }
  }

  private async fromBuild(req: Request) {
    const parsed = buildRequest.safeParse(await readJSON(req));
    if (!parsed.success) {
      const field = String(parsed.error.issues[0]?.path[0]);
      if (field === "region") fail(400, "invalid_region", "Only the local region is available");
      if (field.startsWith("default_")) fail(400, "invalid_resources", "Unsupported template resources");
    }
    if (!parsed.success || parsed.data.name === this.config.template) {
      fail(400, "invalid_template", "Invalid template name, Dockerfile basename or entrypoint");
    }
    const { context_s3_key: key, dockerfile, region: _region, ...data } = parsed.data;
    if (this.building >= 2) fail(429, "rate_limited", "Too many concurrent builds");
    const upload = this.uploads.get(key);
    if (upload?.fd === undefined) fail(400, "invalid_context", "Upload a fresh build context first");
    const row: Template = { ...data, id: "tpl_" + randomID(), state: "building", created_at: new Date().toISOString() };
    this.save(row);
    this.rows.set(row.id, row);
    clearTimeout(upload.timer);
    this.uploads.delete(key);
    this.building++;
    void this.build(row, upload.fd, dockerfile);
    return Response.json(row);
  }

  private async build(row: Template, fd: number, dockerfile: string) {
    const signal = AbortSignal.timeout(deadline);
    const path = "/proc/self/fd/" + fd;
    let reason = "invalid or oversized tar.gz context, or missing Dockerfile";
    try {
      await checkContext(path, dockerfile, signal);
      reason = "Docker build failed. Check the Dockerfile and Docker daemon.";
      const cwd = mkdtempSync(join(this.dir, ".build-"));
      try {
        // Keep relative lookups isolated and never capture Docker logs containing expanded secrets.
        const proc = Bun.spawn(["docker", "build", "--load", "--tag", this.image(row),
          "--label", "sandport.template=" + row.id, "--file", dockerfile, "-"], {
          cwd, signal, killSignal: "SIGKILL", stdin: Bun.file(path), stdout: "ignore", stderr: "ignore",
        });
        if (await proc.exited !== 0) throw Error("Docker build failed");
        row.state = "ready";
      } finally {
        rmdirSync(cwd);
      }
    } catch {
      row.state = "failed";
      row.build_logs = "[build failed] " + (signal.aborted ? "Docker build deadline exceeded" : reason);
    } finally {
      this.building--;
      closeSync(fd);
      try {
        this.save(row);
      } catch {
        row.state = "failed";
        row.build_logs = "[build failed] cannot persist template";
      }
    }
  }
}
