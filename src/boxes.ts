import { createHash } from "node:crypto";
import { mkdirSync, readdirSync, readFileSync, rmSync } from "node:fs";
import { join } from "node:path";
import { z } from "zod";
import { boot, cleanup, container, inspect, startContainer } from "./backend";
import { type Config, docker, fail, randomID, readJSON, saveJSON, Serial, unsupported } from "./common";
import { guest, operation } from "./operations";
import { expose, exposure, revoke, verify } from "./preview";
import { Templates } from "./templates";
import { type Mount, mountRequest, Volumes } from "./volumes";

const name = z.union([z.literal(""), z.string().regex(/^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$/)]);
const ttl = z.int().min(60).max(86400);
const patchSchema = z.strictObject({
  name: name.nullable().optional(),
  auto_stop_minutes: z.int().min(0).max(43200).optional(),
  auto_resume: z.boolean().optional(),
  ttl_seconds: ttl.optional(),
});
const vars = z.record(z.string().regex(/^[A-Za-z_][A-Za-z_0-9]*$/), z.string().refine(v => !v.includes("\0")));
const createSchema = patchSchema.extend({
  name: name.default(""),
  template: z.string().default(""),
  type: z.enum(["ephemeral", "persistent"]).default("ephemeral"),
  cpu: z.int().min(0).max(8).default(0),
  ram_mb: z.int().min(0).max(16384).default(0),
  disk_gb: z.int().nonnegative().default(0),
  ttl_seconds: z.union([ttl, z.literal(0)]).default(0),
  region: z.enum(["", "local"]).optional(),
  backup_interval_min: z.literal(0).optional(),
  allow_internet_access: z.boolean().optional(),
  env: vars.optional(),
  envVars: vars.optional(),
  metadata: z.record(z.string(), z.unknown()).default({}),
  expose: z.array(exposure).default([]),
  volumes: z.record(z.string(), mountRequest).default({}),
});

export interface Box {
  id: string;
  backend: Config["backend"];
  name: string;
  template: string;
  type: "ephemeral" | "persistent";
  state: "provisioning" | "running" | "stopped" | "archived" | "lost" | "deleting";
  key: string;
  hash: string;
  cpu: number;
  ram: number;
  disk: number;
  autoStop: number;
  resume: boolean;
  paused: boolean;
  created: number;
  started: number;
  last: number;
  expires: number;
  env: Record<string, string>;
  metadata: Record<string, unknown>;
  ports: Record<number, string>;
  revoked: Record<string, number>;
  mounts: Mount[];
  failures: Record<string, unknown>[];
  ip: string;
  lifecycle: AbortController;
}

function digest(value: unknown) {
  const serialized = JSON.stringify(value, (_, v) => {
    if (v === null || typeof v !== "object" || Array.isArray(v)) return v;
    return Object.fromEntries(Object.keys(v).sort().map(key => [key, v[key]]));
  });
  return createHash("sha256").update(serialized).digest("hex");
}

function running(box: Box) {
  box.lifecycle.abort();
  box.lifecycle = new AbortController();
  box.state = "running";
  box.last = box.started = Date.now();
}

async function start(box: Box) {
  if (box.state === "running") return;
  if (box.state !== "stopped" && box.state !== "archived") fail(503, "unavailable", "Cannot start sandbox");
  if (box.backend === "docker") await startContainer(box);
  running(box);
}

async function stop(box: Box) {
  if (box.paused) await start(box);
  if (box.state !== "running") return;
  if (box.backend === "docker") await docker(["stop", "-t", "5", container(box)]);
  box.lifecycle.abort();
  box.state = "stopped";
  box.ip = "";
}

function ready(box: Box) {
  if (box.state !== "running") fail(409, "sandbox_not_running", "Sandbox not running");
}

export class Boxes {
  readonly serial = new Serial();
  readonly templates: Templates;
  readonly volumes: Volumes;
  private readonly rows = new Map<string, Box>();
  private readonly dir: string;

  constructor(private readonly config: Config) {
    this.dir = join(config.dir, "boxes");
    this.templates = new Templates(config);
    this.volumes = new Volumes(config, name => this.busy(name, false));
  }

  private path(id: string) { return join(this.dir, id, "bun-state.json"); }

  private save(box: Box) {
    const { lifecycle: _lifecycle, ...record } = box;
    saveJSON(this.path(box.id), record);
  }

  async init() {
    mkdirSync(this.dir, { recursive: true, mode: 0o700 });
    for (const id of readdirSync(this.dir)) {
      if (!/^sbx_[a-f0-9]{32}$/.test(id)) throw Error("Unexpected sandbox directory");
      const box: Box = JSON.parse(readFileSync(this.path(id), "utf8"));
      if (box.id !== id || box.backend !== this.config.backend || !box.ports || !Array.isArray(box.mounts)) {
        throw Error("Invalid sandbox state or wrong backend. Use a separate data directory.");
      }
      box.lifecycle = new AbortController();
      if (box.state === "provisioning" || box.state === "deleting") {
        await this.remove(box);
        continue;
      }
      if (box.backend === "docker") await inspect(box);
      this.rows.set(id, box);
    }
    await this.templates.init();
  }

  private busy(name: string, shared: boolean) {
    for (const box of this.rows.values()) {
      if (box.mounts.some(m => m.volume_name === name && (!shared || m.share !== "node"))) return true;
    }
    return false;
  }

  private unique(name: string, except?: Box) {
    if (!name) return;
    for (const other of this.rows.values()) {
      if (other !== except && other.name === name) fail(409, "name_taken", "Sandbox name in use");
    }
  }

  private view(b: Box) {
    const ports = Object.keys(b.ports).map(Number);
    const exposures = Object.fromEntries(ports.map(port => [port, { public: false }]));
    const created = new Date(b.created).toISOString();
    return {
      id: b.id, name: b.name, state: b.state, templateId: b.template, type: b.type,
      runtime: b.backend, via: b.backend, api_url: this.config.origin, region: "local",
      metadata: { ...b.metadata, exposures }, exposedPorts: ports, createdAt: created, created_at: created,
      autoResume: b.resume, auto_stop_minutes: b.autoStop, memory_saved: b.paused, cpu: b.cpu,
      ramMb: b.ram, diskGb: b.disk, agent_ready: b.state === "running",
      volume_mounts: b.mounts, volume_mount_failures: b.failures,
      startedAt: b.started ? new Date(b.started).toISOString() : undefined,
      expires_at: b.expires ? new Date(b.expires).toISOString() : undefined,
    };
  }

  private async create(req: Request) {
    const parsed = createSchema.safeParse(await readJSON(req));
    const key = req.headers.get("idempotency-key") ?? "";
    if (!parsed.success || (key && (key.length < 8 || key.length > 255))) {
      fail(400, "invalid_request", "Invalid or unsupported sandbox settings");
    }
    const input = parsed.data;
    const c = this.config;
    const local = c.backend === "local";
    input.template ||= c.template;
    if (input.allow_internet_access && !c.internet) fail(400, "unsupported", "Internet access is disabled");
    if (local && (input.expose.length || Object.keys(input.volumes).length || input.template !== c.template ||
        input.cpu || input.ram_mb || input.disk_gb)) unsupported();
    const env = { ...input.env, ...input.envVars };
    if (!local && Object.values(env).some(v => /[\r\n]/.test(v))) fail(400, "invalid_env", "Invalid environment");
    if (Buffer.byteLength(JSON.stringify(env)) > 96 << 10) fail(413, "invalid_env", "Environment too large");
    const hash = digest(input);
    return this.serial.run(async () => {
      if (key) {
        for (const other of this.rows.values()) {
          if (other.key !== key) continue;
          if (other.hash !== hash) fail(409, "idempotency_conflict", "Same key used with a different request");
          return Response.json({ ...this.view(other), replayed: true });
        }
      }
      this.unique(input.name);
      if (this.rows.size >= 64) fail(409, "capacity", "Sandbox limit reached");
      const tpl = input.template === c.template ? undefined : this.templates.resolve(input.template);
      if (!tpl && input.template !== c.template) fail(404, "template_not_found", "No ready template with this ID or name");
      for (const m of Object.values(input.volumes)) {
        if (this.busy(m.volume, m.share === "node")) fail(409, "volume_busy", "Volume already mounted");
      }
      const { mounts, failures, args } = await this.volumes.mounts(input.volumes);
      const id = "sbx_" + randomID();
      const created = Date.now();
      const box: Box = {
        id, backend: c.backend, name: input.name, template: tpl?.id ?? c.template,
        type: input.type, state: "provisioning", key, hash,
        cpu: input.cpu || tpl?.default_cpu || (local ? 0 : 2),
        ram: input.ram_mb || tpl?.default_ram_mb || (local ? 0 : 4096),
        disk: input.disk_gb || tpl?.default_disk_gb || 0,
        autoStop: input.auto_stop_minutes ?? (input.type === "persistent" ? 0 : 60),
        resume: input.auto_resume ?? true, paused: false, created, started: 0, last: 0,
        expires: input.ttl_seconds ? created + input.ttl_seconds * 1000 : 0,
        env: local ? env : {}, metadata: input.metadata, ports: {}, revoked: {},
        mounts: mounts.map(m => ({ ...m, sandbox_id: id })), failures, ip: "", lifecycle: new AbortController(),
      };
      mkdirSync(join(this.dir, id, "workspace"), { recursive: true, mode: 0o700 });
      this.save(box);
      this.rows.set(id, box);
      try {
        await boot(c, box, tpl?.image ?? c.image, tpl?.entrypoint ?? "", env, args, c.internet && input.allow_internet_access !== false);
        running(box);
        const exposed = input.expose.map(p => expose(c, box, p));
        this.save(box);
        return Response.json({ ...this.view(box), exposed }, { status: 201 });
      } catch {
        await this.remove(box).catch(() => { /* sweep retries interrupted cleanup */ });
        fail(503, "provision_failed", "Check the configured image or namespace permissions");
      }
    });
  }

  private list(q: URLSearchParams) {
    const limit = Number(q.get("limit") ?? 50), offset = Number(q.get("offset") ?? 0);
    if (!Number.isSafeInteger(limit) || !Number.isSafeInteger(offset) || limit < 1 || limit > 200 || offset < 0) {
      fail(400, "invalid_pagination", "Invalid page");
    }
    const state = q.get("state"), runtime = q.get("runtime"), name = q.get("name");
    const all = [...this.rows.values()].filter(b => (!state || b.state === state) &&
      (!runtime || b.backend === runtime) && (!name || b.name === name)).sort((a, b) => b.created - a.created);
    const rows = all.slice(offset, offset + limit).map(b => this.view(b));
    return Response.json(q.get("paginated") === "true"
      ? { rows, limit, offset, total: all.length, has_more: offset + limit < all.length } : rows);
  }

  private async remove(box: Box) {
    box.lifecycle.abort();
    box.state = "deleting";
    this.save(box);
    if (box.backend === "docker") await cleanup(box);
    rmSync(join(this.dir, box.id), { recursive: true, force: true });
    this.rows.delete(box.id);
  }

  async sweep(now = Date.now()) {
    await this.serial.run(async () => {
      for (const box of this.rows.values()) {
        try {
          if (box.state === "deleting" || (box.expires && box.expires <= now)) {
            await this.remove(box);
          } else if (box.state === "running" && box.autoStop && now - box.last >= box.autoStop * 60_000) {
            await stop(box);
            this.save(box);
          }
        } catch {
          console.warn("Lifecycle cleanup pending for", box.id);
        }
      }
    });
  }

  private find(id: string) {
    const box = this.rows.get(id);
    if (!box) fail(404, "sandbox_not_found", "No such sandbox");
    return box;
  }

  private async access(box: Box, resume: boolean) {
    if (resume && box.state !== "running") {
      await start(box);
      this.save(box);
    }
    ready(box);
    box.last = Date.now();
    return { box, signal: box.lifecycle.signal };
  }

  preview(id: string, port: number, token: string) {
    return this.serial.run(async () => {
      const box = this.rows.get(id);
      if (!box || verify(this.config, box, token)?.port !== port) fail(403, "invalid_preview_token", "Preview access denied");
      await this.access(box, box.resume);
      return box.ip;
    });
  }

  async handle(req: Request, url: URL) {
    const [, , , id, ...rest] = url.pathname.split("/");
    const action = rest.join("/");
    const verb = req.method + " " + action;
    if (!id) {
      if (req.method === "GET") return this.serial.run(() => this.list(url.searchParams));
      if (req.method === "POST") return this.create(req);
      unsupported();
    }
    if (action === "exec" || rest[0] === "files") {
      const spec = await operation(req, url, action);
      const resume = action === "exec" && url.searchParams.get("resume") === "true";
      const { box, signal } = await this.serial.run(() => this.access(this.find(id), resume));
      return guest(this.config, box, spec, req.signal, signal);
    }
    const body = ["PATCH ", "POST expose", "POST expose/revoke"].includes(verb) ? await readJSON(req) : undefined;
    return this.serial.run(async () => {
      const box = this.find(id);
      let result: unknown;
      switch (verb) {
        case "GET ":
        case "GET volumes":
          if (box.backend === "docker" && box.state !== "deleting") await inspect(box);
          return Response.json(action ? { mounts: box.mounts } : this.view(box));
        case "DELETE ":
          await this.remove(box);
          return Response.json({ id, state: "deleted" });
        case "PATCH ": {
          const patch = patchSchema.safeParse(body);
          if (!patch.success) fail(400, "invalid_request", "Invalid sandbox update");
          const p = patch.data;
          if (p.name !== undefined) {
            this.unique(p.name ?? "", box);
            box.name = p.name ?? "";
          }
          box.resume = p.auto_resume ?? box.resume;
          box.autoStop = p.auto_stop_minutes ?? box.autoStop;
          if (p.ttl_seconds) box.expires = Date.now() + p.ttl_seconds * 1000;
          break;
        }
        case "POST pause":
          if (box.backend !== "docker") unsupported();
          if (!box.paused) {
            ready(box);
            await docker(["pause", container(box)]);
            box.lifecycle.abort();
            box.paused = true;
            box.ip = "";
            box.state = "stopped";
          }
          break;
        case "POST stop":
        case "POST archive":
          await stop(box);
          if (action === "archive" && box.state === "stopped") box.state = "archived";
          break;
        case "POST start":
        case "POST resume": {
          const paused = box.paused;
          const restore = box.state === "running" ? "running" : paused ? "memory" : "disk_only";
          await start(box);
          result = { ...this.view(box), restore, ram_restored: paused };
          break;
        }
        case "POST restart":
          await stop(box);
          await start(box);
          break;
        case "POST expose": {
          const port = exposure.safeParse(body);
          if (box.backend !== "docker" || !port.success) unsupported();
          ready(box);
          result = expose(this.config, box, port.data);
          break;
        }
        case "POST expose/revoke": {
          const parsed = z.object({ token: z.string() }).safeParse(body);
          if (!parsed.success) fail(400, "invalid_preview_token", "Missing token");
          revoke(this.config, box, parsed.data.token);
          result = { ok: true };
          break;
        }
        default: {
          if (!/^DELETE expose\/\d+$/.test(verb)) unsupported();
          const port = Number(rest[1]);
          if (!box.ports[port]) fail(404, "not_exposed", "No such port");
          delete box.ports[port];
          result = { ok: true };
        }
      }
      this.save(box);
      return Response.json(result ?? this.view(box));
    });
  }
}
