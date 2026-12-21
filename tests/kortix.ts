import { expect, mock, test } from "bun:test";
import { mkdtemp, readdir, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const source = process.env.KORTIX_API_SRC;
const binary = process.env.SANDPORT_BIN;

test.skipIf(!source || !binary)("Kortix PlatinumProvider talks to Sandport over HTTP", async () => {
  const src = resolve(source!);
  const key = crypto.randomUUID();
  const owner = crypto.randomUUID();
  const socket = Bun.listen({
    hostname: "127.0.0.1",
    port: 0,
    socket: { data() {} },
  });
  const addr = `127.0.0.1:${socket.port}`;
  const origin = `http://${addr}`;
  socket.stop();
  const data = await mkdtemp(join(tmpdir(), "sandport-kortix-"));
  let server: Bun.Subprocess | undefined;
  try {
    server = Bun.spawn([
      resolve(binary!), "-listen", addr, "-data", data, "-backend", "docker",
      "-image", "caddy:2.10.2-alpine", "-builds",
    ], {
      env: { PATH: process.env.PATH, HOME: data, SANDPORT_KEY: key },
      stderr: "inherit",
      stdout: "ignore",
    });
    for (let n = 0; ; n++) {
      if (server.exitCode !== null || n === 100) throw Error("Sandport failed to start");
      if (await fetch(origin + "/healthz", { signal: AbortSignal.timeout(1000) }).then(r => r.ok, () => false)) break;
      await Bun.sleep(50);
    }

    // Replace Kortix's deployment settings, telemetry and two database lookups only.
    mock.module(join(src, "config.ts"), () => ({
      SANDBOX_VERSION: "test",
      config: {
        PLATINUM_API_URL: origin, PLATINUM_API_KEY: key, PLATINUM_TEMPLATE: "default",
        KORTIX_URL: origin, FRONTEND_URL: origin, INTERNAL_KORTIX_ENV: "dev",
        KORTIX_INSTANCE_ID: owner,
      },
    }));
    mock.module(join(src, "lib/logger.ts"), () => ({ logger: { warn() {}, info() {}, error() {} } }));
    mock.module(join(src, "platform/service-key.ts"), () => ({ serviceKeyForExternalId: async () => undefined }));
    mock.module(join(src, "platform/sandbox-ownership.ts"), () => ({ sandboxOwnershipMarker: async () => owner }));
    const { PlatinumProvider } = await import(join(src, "platform/providers/platinum.ts"));
    const { platinumJson } = await import(join(src, "shared/platinum.ts"));
    const { uploadWithRetry } = await import(join(src, "snapshots/providers/platinum-upload.ts"));
    const templates = await import(join(src, "snapshots/providers/platinum-templates.ts"));
    const provider = new PlatinumProvider();
    const opts = {
      sandboxId: crypto.randomUUID(), accountId: "test", userId: "test", name: "test",
      envVars: { KORTIX_TOKEN: crypto.randomUUID(), MESSAGE: "sandport" },
    };
    const { externalId: id } = await provider.create(opts);
    try {
      expect(await provider.getStatus(id)).toBe("running");
      expect((await provider.create(opts)).externalId).toBe(id);
      const managed = await provider.listManagedRunningSandboxes();
      expect(managed).toHaveLength(1);
      expect(managed[0].externalId).toBe(id);
      expect(managed[0].createdAt).toBeInstanceOf(Date);
      const run = (script: string) => provider.exec(id, ["sh", "-ec", script], { timeoutMs: 15000 });
      expect(await run('printf "%s" "$MESSAGE" > /tmp/probe; cat /tmp/probe; printf warning >&2; exit 7'))
        .toEqual({ stdout: "sandport", stderr: "warning", exitCode: 7 });

      const ingress = await provider.resolveIngress(id, { port: 8000, transport: "http" });
      expect(new URL(ingress.url).origin).toBe(origin);
      expect(new URL(ingress.url).search).toBe("");
      expect(Boolean(ingress.headers["x-pt-preview-token"])).toBeTrue();
      const url = ingress.url + "/probe";
      expect((await fetch(url)).status).toBe(403);
      // The image binary requests a low-port capability that the default sandbox drops.
      const serving = run("cp /usr/bin/caddy /tmp/web; echo $$ > /tmp/serving; exec /tmp/web file-server --listen :8000 --root /tmp");
      try {
        for (let n = 0; ; n++) {
          const response = await fetch(url, { headers: ingress.headers, signal: AbortSignal.timeout(2000) });
          if (response.status !== 502 || n === 50) {
            expect(response.status).toBe(200);
            expect(await response.text()).toBe("sandport");
            break;
          }
          await Bun.sleep(50);
        }
      } finally {
        await run('kill "$(cat /tmp/serving)"');
        await serving;
      }
      await provider.stop(id);
      expect(await provider.getStatus(id)).toBe("stopped");
      expect(await provider.listManagedRunningSandboxes()).toHaveLength(0);
      expect((await fetch(url, { headers: ingress.headers })).status).toBe(409);
      await provider.start(id);
      expect(await provider.getStatus(id)).toBe("running");
      expect((await run("cat /tmp/probe")).stdout).toBe("sandport");
    } finally {
      await provider.remove(id);
    }
    expect(await provider.getStatus(id)).toBe("removed");
    expect(await readdir(join(data, "boxes"))).toHaveLength(0);

    const tarPath = join(data, "context.tar.gz");
    const archive = new Bun.Archive({
      Dockerfile: "FROM scratch\nCOPY hello /hello\n", hello: "world",
    }, { compress: "gzip" });
    await Bun.write(tarPath, await archive.bytes());
    const base = "/v1/templates";
    const context_s3_key = await uploadWithRetry(
      () => platinumJson(base + "/from-build/presign", { method: "POST", body: "{}" }),
      tarPath, { allowLocal: true, allowedHosts: ["127.0.0.1"] },
    );
    const name = "test-" + crypto.randomUUID();
    const template = await platinumJson(base + "/from-build", {
      method: "POST", body: JSON.stringify({ context_s3_key, name, dockerfile: "Dockerfile" }),
    });
    try {
      const deadline = AbortSignal.timeout(35_000);
      await templates.waitForActive(name, {
        heartbeat: async () => deadline.throwIfAborted(),
      }, template.id);
      expect((await templates.findTemplateByName(name)).id).toBe(template.id);
      expect(await templates.preparePlatinumTemplateRegion(name, "local")).toEqual({
        templateId: template.id, region: "local",
      });
    } finally {
      await platinumJson(base + "/" + template.id, { method: "DELETE" });
    }
    expect(await templates.findTemplateById(template.id)).toBeNull();
    expect(await readdir(join(data, "templates"))).toHaveLength(0);
  } finally {
    server?.kill();
    await server?.exited;
    await rm(data, { force: true, recursive: true });
  }
}, 90_000);
