import { dlopen } from "bun:ffi";
import { mkdirSync, openSync, statSync } from "node:fs";
import { isIP } from "node:net";
import { resolve } from "node:path";
import { parseArgs } from "node:util";
import { installGuest } from "./backend";
import { Boxes } from "./boxes";
import { ApiError, type Config, DockerError, equal, fail, unsupported } from "./common";
import { type Bridge, forward, websocket } from "./preview";

function parse() {
  const { values: flags } = parseArgs({
    args: Bun.argv.slice(2).map(s => s.replace(/^-(?=[a-z])/, "--")),
    options: {
      listen: { type: "string", default: "127.0.0.1:8787" }, origin: { type: "string" },
      backend: { type: "string", default: "docker" }, data: { type: "string", default: "./sandport-data" },
      image: { type: "string", default: "alpine:3.22" }, template: { type: "string", default: "default" },
      builds: { type: "boolean", default: false }, internet: { type: "boolean", default: false },
      "tls-cert": { type: "string" }, "tls-key": { type: "string" }, help: { type: "boolean" },
    },
  });
  if (flags.help) {
    console.log("Sandport (Bun " + Bun.version + ")\n" +
      "Set SANDPORT_KEY in the environment. Defaults are shown below.\n" +
      "  -backend docker|local  -data ./sandport-data  -listen 127.0.0.1:8787\n" +
      "  -origin URL  -image alpine:3.22  -template default  -builds  -internet\n" +
      "  -tls-cert FILE  -tls-key FILE");
    process.exit(0);
  }
  const key = process.env.SANDPORT_KEY ?? "";
  delete process.env.SANDPORT_KEY;
  if (key.length < 24) throw Error("Set SANDPORT_KEY to a random secret of at least 24 characters");
  const { backend, image, template, builds, internet } = flags;
  if (backend !== "docker" && backend !== "local") throw Error("Choose docker or local");
  if (backend === "local" && (builds || internet)) throw Error("Local does not support builds or internet access");
  if (!image || image.startsWith("-") || !template) throw Error("Invalid image or template");
  const cert = flags["tls-cert"], privateKey = flags["tls-key"];
  if (!!cert !== !!privateKey) throw Error("Set both TLS options");
  const tls = cert && privateKey ? { cert: Bun.file(cert), key: Bun.file(privateKey) } : undefined;
  const match = flags.listen.match(/^(?:\[([^\]]+)\]|([^:]*)):(\d+)$/);
  if (!match || Number(match[3]) > 65535 || Number(match[3]) < 1) throw Error("Use host:port for -listen");
  const hostname = match[1] || match[2] || "0.0.0.0";
  if (!flags.origin && !(hostname === "::1" || (isIP(hostname) === 4 && hostname.startsWith("127.")))) {
    throw Error("Specify -origin for non-loopback listeners");
  }
  const origin = (flags.origin || (tls ? "https://" : "http://") + flags.listen).replace(/\/$/, "");
  const u = new URL(origin);
  if (!/^https?:$/.test(u.protocol) || u.username || u.password || u.search || u.hash || u.pathname !== "/") {
    throw Error("Use an absolute HTTP(S) origin with no path");
  }
  const config: Config = { dir: resolve(flags.data), key, backend, origin, image, template, builds, internet };
  return { config, hostname, port: Number(match[3]), tls };
}

function lock(dir: string) {
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  const stat = statSync(dir);
  if (!stat.isDirectory() || (stat.mode & 0o077) || stat.uid !== process.geteuid?.()) {
    throw Error("Data directory must be private and owned by the service user");
  }
  // Match the Go server's Linux flock. The descriptor stays open for the process lifetime.
  const libc = dlopen("libc.so.6", { flock: { args: ["int", "int"], returns: "int" } });
  if (libc.symbols.flock(openSync(dir, "r"), 2 | 4)) throw Error("Data directory is locked");
  libc.close();
}

async function serve() {
  const { config, hostname, port, tls } = parse();
  lock(config.dir);
  installGuest(config);
  const boxes = new Boxes(config);
  await boxes.init();

  async function route(req: Request, server: Bun.Server<Bridge>) {
    const url = new URL(req.url);
    const path = url.pathname;
    const method = req.method;
    if (method === "GET" && path === "/healthz") return Response.json({ status: "ok", backend: config.backend });
    if (config.backend === "docker") {
      if (method === "PUT" && /^\/upload\/[^/]+$/.test(path)) {
        server.timeout(req, 0);
        return boxes.templates.handle(req, url);
      }
      const preview = path.match(/^\/preview\/([^/]+)\/(\d+)(\/.*)?$/);
      if (preview) {
        const token = url.searchParams.get("t") ?? (req.headers.get("x-pt-token") || req.headers.get("x-pt-preview-token") || "");
        const port = Number(preview[2]);
        const ip = await boxes.preview(preview[1], port, token);
        server.timeout(req, 0);
        return forward(req, server, config, ip, port, preview[3], url.searchParams);
      }
    }
    if (!equal(req.headers.get("authorization") ?? "", "Bearer " + config.key)) {
      fail(401, "unauthorized", "A valid bearer token is required");
    }
    if (method === "GET" && path === "/v1/runtimes") return Response.json([config.backend]);
    if (method === "GET" && path === "/v1/regions") {
      return Response.json([{ region: "local", label: "Local", gpuAvailable: false, api_url: config.origin }]);
    }
    if (/^\/v1\/sandboxes(?:\/|$)/.test(path)) {
      if (path.endsWith("/exec")) server.timeout(req, 0);
      return boxes.handle(req, url);
    }
    if (/^\/v1\/templates(?:\/|$)/.test(path)) {
      const handle = () => boxes.templates.handle(req, url);
      return method === "DELETE" ? boxes.serial.run(handle) : handle();
    }
    if (config.backend === "docker" && path.startsWith("/v1/volumes/")) {
      const handle = () => boxes.volumes.handle(req, url);
      return method === "DELETE" ? boxes.serial.run(handle) : handle();
    }
    unsupported();
  }

  Bun.serve<Bridge>({
    hostname, port, tls, websocket, idleTimeout: 120, maxRequestBodySize: 1 << 30, development: false,
    async fetch(req, server) {
      try {
        const response = await route(req, server);
        response?.headers.set("cache-control", "no-store");
        return response;
      } catch (error) {
        const e = error instanceof ApiError ? error :
          error instanceof DockerError ? new ApiError(503, "unavailable", "Docker operation failed") :
            new ApiError(500, "internal_error", "Request failed");
        return Response.json({ code: e.code, error: e.message }, { status: e.status, headers: { "cache-control": "no-store" } });
      }
    },
  });
  setInterval(() => void boxes.sweep(), 10000);
  console.log("Sandport (" + config.backend + ", Bun " + Bun.version + ") listening at " + hostname + ":" + port);
}

serve().catch(error => {
  console.error(error instanceof Error ? error.message : "Server failed to start");
  process.exit(1);
});
