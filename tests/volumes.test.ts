import { afterEach, expect, test } from "bun:test";
import { existsSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { ApiError, type Config, docker } from "../src/common";
import { Volumes } from "../src/volumes";

const temp: string[] = [];

afterEach(() => {
  for (const dir of temp.splice(0)) rmSync(dir, { recursive: true, force: true });
});

function fixture(busy = (_name: string) => false) {
  const dir = mkdtempSync(join(tmpdir(), "sandport-volumes-"));
  temp.push(dir);
  const config: Config = {
    dir, backend: "docker", origin: "http://127.0.0.1", key: crypto.randomUUID(),
    image: "alpine:3.22", template: "default", builds: false, internet: false,
  };
  let volumes = new Volumes(config, busy);
  async function api(method: string, route: string, status: number, body?: string, headers?: Record<string, string>) {
    const url = new URL("/v1/volumes/" + route, config.origin);
    const req = new Request(url.href, { method, body, headers });
    const res = await volumes.handle(req, url).catch(error => {
      if (!(error instanceof ApiError)) throw error;
      return Response.json({ code: error.code }, { status: error.status });
    });
    expect(res.status, method + " " + route).toBe(status);
    return res.text();
  }
  return { dir, api, volumes, restart() { volumes = new Volumes(config, busy); } };
}

test("volume lifecycle, restart, duplicate writes, range reads and cursor pagination", async () => {
  let busy = true;
  const { api, restart } = fixture(name => name === "files" && busy);
  expect(JSON.parse(await api("GET", "limits", 200)).max_mounts_per_sandbox).toBe(32);
  await api("GET", "files", 404);
  const id = JSON.parse(await api("PUT", "files", 201, '{"sync_mode":"drive"}')).id;
  expect(id).toMatch(/^vol_[0-9a-f]{32}$/);
  restart();
  expect(JSON.parse(await api("PUT", "files", 200, "{}")).id).toBe(id);
  expect(JSON.parse(await api("GET", "files/health?probe=false", 200)).volume_id).toBe(id);
  await api("POST", "files/files/folder", 201, '{"path":"/docs"}');
  const uri = "files/files/content?path=/docs/note";
  await api("PUT", uri, 201, "hello");
  await api("PUT", uri, 409, "new");
  expect(await api("GET", uri, 200)).toBe("hello");
  await api("PUT", uri + "&overwrite=true", 201, "bye");
  expect(await api("GET", uri, 200)).toBe("bye");
  expect(await api("GET", uri, 206, undefined, { range: "bytes=1-2" })).toBe("ye");
  expect(await api("GET", uri, 206, undefined, { range: "bytes=-1" })).toBe("e");
  await api("GET", uri, 416, undefined, { range: "bytes=3-" });
  await api("GET", uri + "&at=old", 501);
  expect(JSON.parse(await api("GET", "files/files/stat?path=/docs/note", 200)).size).toBe(3);
  const list = "files/files?recursive=true&limit=1";
  expect(JSON.parse(await api("GET", list, 200)).next_cursor).toBe("/docs");
  const next = JSON.parse(await api("GET", list + "&cursor=/docs", 200));
  expect(next.entries[0].path).toBe("/docs/note");
  expect(next.next_cursor).toBeNull();
  await api("DELETE", "files", 409);
  await api("DELETE", "files/files?path=/docs&recursive=true", 200);
  await api("GET", uri, 404);
  busy = false;
  await api("DELETE", "files", 204);
  await api("DELETE", "files?missing_ok=true", 204);
  await api("GET", "files", 404);
});

test("over-limit and empty streams leave the correct file on disk", async () => {
  const { api, volumes } = fixture();
  await api("PUT", "drive", 201);
  const path = "drive/files/content?path=/data";
  await api("PUT", path, 201, "original");
  const url = new URL("http://127.0.0.1/v1/volumes/" + path + "&overwrite=true");
  const chunk = new Uint8Array(1 << 20);
  async function* upload() {
    for (let i = 0; i < 65; i++) yield chunk;
  }
  const request = new Request(url.href, { method: "PUT", body: upload() });
  await expect(volumes.handle(request, url)).rejects.toMatchObject({ status: 413 });
  expect(await api("GET", path, 200)).toBe("original");
  await api("PUT", path + "&overwrite=true", 201);
  expect(await api("GET", path, 200)).toBe("");
});

test("guest links, traversal and Docker mount option injection are confined", async () => {
  const { api, dir, volumes } = fixture();
  const { id } = JSON.parse(await api("PUT", "files", 201, "{}"));
  const root = join(dir, "volumes", "files", id);
  const outside = join(dir, "outside");
  writeFileSync(outside, "private");
  symlinkSync(dir, join(root, "external"));
  symlinkSync(outside, join(root, "link"));
  await api("PUT", "files/files/content?path=/../escape", 400, "bad");
  await api("PUT", "files/files/content?path=/external/escape", 400, "bad");
  expect(existsSync(join(dir, "escape"))).toBeFalse();
  await api("GET", "files/files/content?path=/external/outside", 400);
  await api("GET", "files/files/content?path=/link", 400);
  await api("PUT", "files/files/content?path=/link&overwrite=true", 201, "safe");
  expect(readFileSync(outside, "utf8")).toBe("private");
  await api("DELETE", "files/files?path=/&recursive=true", 400);
  await api("PUT", "a%2fb", 400, "{}");
  for (const subdir of ["../secret", "/external", "/external/sub", "/bad,volume-opt=device=/home"]) {
    await expect(volumes.mounts({ "/test": { volume: "files", subdir } })).rejects.toBeInstanceOf(ApiError);
  }
  await expect(volumes.mounts({ "/bad,volume-opt=device=/home": { volume: "files" } })).rejects.toBeInstanceOf(ApiError);
  await expect(volumes.mounts({ "/workspace": { volume: "missing" } })).rejects.toBeInstanceOf(ApiError);
  const { args, mounts, failures } = await volumes.mounts({
    "/drives/me": { volume: "files", subdir: "/private/user", read_only: true, share: "node" },
    "/other": { volume: "missing", required: false },
  });
  expect(mounts).toHaveLength(1);
  expect(failures[0].code).toBe("volume_not_found");
  expect(args).toHaveLength(2);
  expect(args[1]).toContain("volume-subpath=private/user,readonly");
  expect(args[1]).toContain("device=" + root + ",");
  await api("DELETE", "files/files?path=/external&recursive=true", 200);
  expect(readFileSync(outside, "utf8")).toBe("private");
});

test.skipIf(process.env.SANDBOX_DOCKER_TEST !== "1")("Docker mounts expose only the requested subfolder", async () => {
  const { api, volumes } = fixture();
  const image = process.env.SANDBOX_TEST_IMAGE || "alpine:3.22";
  await api("PUT", "files", 201);
  try {
    await api("PUT", "files/files/content?path=/private/note", 201, "hello");
    await api("PUT", "files/files/content?path=/other", 201, "unrelated");
    const mount = { volume: "files", subdir: "/private", share: "node" } as const;
    for (const read_only of [false, true]) {
      const { args } = await volumes.mounts({ "/drives/me": { ...mount, read_only } });
      await docker(["run", "--rm", "--network=none", "--user=1000:1000", "--pull=never", "--entrypoint", "sh",
        ...args, image, "-ec", 'test ! -e /drives/me/other && test "$(cat /drives/me/note)" = hello && ' +
        (read_only ? "! echo bad > /drives/me/answer" : "echo ok > /drives/me/answer")]);
    }
    expect(await api("GET", "files/files/content?path=/private/answer", 200)).toBe("ok\n");
  } finally {
    const removal = api("DELETE", "files", 204);
    await expect(volumes.mounts({ "/workspace": { volume: "files" } })).rejects.toBeInstanceOf(ApiError);
    await removal;
  }
}, 60_000);
