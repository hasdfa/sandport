import { afterEach, expect, test } from "bun:test";
import { mkdtempSync, readdirSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { ApiError, type Config, docker, randomID, saveJSON } from "../src/common";
import { Templates } from "../src/templates";

const origin = "https://builder.example";
const base = "/v1/templates";
const build = base + "/from-build";
const dockerfile = ".kortix-snapshot.Dockerfile";
const dirs: string[] = [];

afterEach(() => {
  for (const dir of dirs.splice(0)) rmSync(dir, { force: true, recursive: true });
});

async function fixture(options: Partial<Config> = {}) {
  const dir = options.dir ?? mkdtempSync(join(tmpdir(), "sandport-templates-"));
  if (!options.dir) dirs.push(dir);
  const store = new Templates({
    backend: "docker", dir, origin, image: "", template: "default",
    builds: true, internet: false, key: randomID(), ...options,
  });
  await store.init();

  async function api(method: string, path: string, body?: RequestInit["body"], status = 200, headers?: Record<string, string>) {
    const url = new URL(path, origin);
    const req = new Request(url.href, { method, body, headers });
    const response = await store.handle(req, url).catch(error => {
      if (!(error instanceof ApiError)) throw error;
      return Response.json({ code: error.code }, { status: error.status });
    });
    expect(response.status).toBe(status);
    return response;
  }
  async function presign() {
    const data = await (await api("POST", build + "/presign")).json() as { upload_url: string; context_s3_key: string };
    expect(data.upload_url).toStartWith(origin + "/upload/" + data.context_s3_key + "?signature=");
    return data;
  }
  return { dir, store, api, presign };
}

test("local only exposes the preloaded template and Docker builds require opt-in", async () => {
  const local = await fixture({ backend: "local", builds: false });
  expect(await (await local.api("GET", base + "/default")).json()).toMatchObject({ state: "ready" });
  await local.api("POST", build + "/presign", undefined, 501);
  await local.api("DELETE", base + "/default", undefined, 501);
  const disabled = await fixture({ builds: false });
  await disabled.api("POST", build + "/presign", undefined, 501);
  await disabled.api("POST", build, "{}", 501);
});

test("signed uploads have a single use, size and slot limits, and patch fallback", async () => {
  const { api, presign } = await fixture();
  const { upload_url } = await presign();
  await api("PUT", upload_url.split("?")[0], undefined, 403);
  await api("PUT", upload_url, "plain text", 400);
  await api("PUT", upload_url, undefined, 403);
  const large = await presign();
  await api("PUT", large.upload_url, undefined, 413, { "Content-Length": String(1024 ** 3 + 1) });
  await api("PUT", large.upload_url, undefined, 403);
  const patch = await presign();
  await api("PUT", patch.upload_url, Bun.gzipSync("patch"));
  await api("POST", base + "/from-patch", JSON.stringify({ files: [{ s3_key: patch.context_s3_key }] }), 501);
  await api("POST", build, JSON.stringify({ name: "demo", context_s3_key: patch.context_s3_key }), 400);
  await Promise.all(Array.from({ length: 4 }, presign));
  await api("POST", build + "/presign", "{}", 429);
  await api("POST", base + "/from-patch", undefined, 501);
});

test("an interrupted template build is marked failed on startup", async () => {
  const { dir } = await fixture();
  const id = "tpl_" + randomID();
  saveJSON(join(dir, "templates", id + ".json"), { id, name: "demo", state: "building", created_at: new Date().toISOString() });
  const { api } = await fixture({ dir });
  expect(await (await api("GET", base + "/" + id)).json()).toMatchObject({ state: "failed" });
});

test("a second PUT cannot reuse the signature while a patch upload is in flight", async () => {
  const { api, presign } = await fixture();
  const { context_s3_key, upload_url } = await presign();
  let cancelled = false;
  const body = new ReadableStream<Uint8Array>({
    start(controller) { controller.enqueue(Bun.gzipSync("partial")); },
    cancel() { cancelled = true; },
  });
  const pending = api("PUT", upload_url, body, 403);
  await api("PUT", upload_url, undefined, 403);
  await api("POST", base + "/from-patch", JSON.stringify({ files: [{ s3_key: context_s3_key }] }), 501);
  await pending;
  expect(cancelled).toBeTrue();
});

async function lifecycle(real: boolean) {
  const { dir, store, api, presign } = await fixture();
  const { upload_url, context_s3_key } = await presign();
  const files: Record<string, string> = {
    ["./" + dockerfile]: "FROM scratch\nCOPY file /test\n", file: randomID(),
  };
  if (!real) files["../invalid"] = "reject";
  await api("PUT", upload_url, await new Bun.Archive(files, { compress: "gzip" }).bytes());
  await api("PUT", upload_url, undefined, 403);
  const request = { name: "demo", context_s3_key, dockerfile, entrypoint: "/usr/local/bin/kortix-entrypoint", default_cpu: 1 };
  await api("POST", build, JSON.stringify({ ...request, dockerfile: "../Dockerfile" }), 400);
  await api("POST", build, JSON.stringify({ ...request, default_cpu: 9 }), 400);
  const data = (await (await api("POST", build, JSON.stringify(request))).json()) as { id: string; state: string };
  const { id } = data;
  const detail = base + "/" + id;
  const image = "sandport-template:" + id.slice(4);
  let removed = false;
  try {
    expect(data.state).toBe("building");
    await api("POST", build, JSON.stringify(request), 400);
    let row: { state: string; build_logs?: string } = data;
    const until = Date.now() + 45_000;
    while (row.state === "building" && Date.now() < until) {
      await Bun.sleep(25);
      row = await (await api("GET", detail)).json() as typeof row;
    }
    if (real) {
      expect(row.state).toBe("ready");
      expect(store.resolve("demo")).toMatchObject({ image, entrypoint: request.entrypoint, default_cpu: 1 });
      await api("POST", detail + "/prepare", '{"region":"elsewhere"}', 400);
      const prepared = await api("POST", detail + "/prepare", '{"region":"local"}');
      expect(await prepared.json()).toMatchObject({ status: "ready" });
      const cid = await docker(["create", "--pull=never", "--network=none", image, "/test"]);
      try {
        expect(await (await api("DELETE", detail, undefined, 409)).json()).toMatchObject({ in_use: 1 });
      } finally {
        await docker(["rm", cid]);
      }
    } else {
      expect(row.state).toBe("failed");
      expect(row.build_logs).toContain("[build failed] invalid");
    }
    const again = await fixture({ dir });
    expect(Boolean(again.store.resolve(id))).toBe(real);
    const list = await (await again.api("GET", base + "?name=demo&limit=1&offset=0")).text();
    expect(list).toContain(id);
    expect(list).not.toContain("build_logs");
    for (const q of ["offset=1", "name=other"]) {
      expect(await (await again.api("GET", base + "?" + q)).json()).toEqual([]);
    }
    await again.api("DELETE", detail);
    removed = true;
    await again.api("GET", detail, undefined, 404);
    expect(readdirSync(join(dir, "templates"))).toEqual([]);
  } finally {
    if (real && !removed) await docker(["image", "rm", "--no-prune", image]).catch(() => {});
  }
}

test("Docker context rejects traversal without extracting files", () => lifecycle(false));
test.skipIf(process.env.SANDBOX_DOCKER_TEST !== "1")("Docker template lifecycle", () => lifecycle(true), 60_000);
