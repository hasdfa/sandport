import * as fs from "node:fs";
import { basename, dirname, join, resolve } from "node:path";
import { pipeline } from "node:stream/promises";
import { z } from "zod";
import { ApiError, type Config, docker, fail, randomID, readJSON, unsupported } from "./common";

const mountLimit = 32;
const fileLimit = 64 << 20;
const volumeName = /^[A-Za-z0-9][A-Za-z0-9._-]{0,62}$/;
const directoryFlags = fs.constants.O_DIRECTORY | fs.constants.O_NOFOLLOW;
const oPath = 0x200000; // Linux O_PATH lets us inspect a guest-created inode without opening a device.

export const mountRequest = z.strictObject({
  volume: z.string(),
  subdir: z.string().optional(),
  share: z.enum(["private", "node", ""]).optional(),
  read_only: z.boolean().optional(),
  required: z.boolean().optional(),
  ref: z.string().optional(),
});
export type MountRequest = z.infer<typeof mountRequest>;
export type Mount = {
  sandbox_id?: string;
  volume_id: string;
  volume_name: string;
  mount_path: string;
  subdir: string;
  read_only: boolean;
  share: string;
  state: "mounted";
};

function validName(name: string) {
  return volumeName.test(name) && name !== "limits";
}

export function mountFieldSafe(value: string) {
  return !/[,\0\r\n"]/.test(value) && value.trim() === value;
}

function parts(path: string) {
  if (typeof path !== "string" || path.includes("\0")) return;
  if (path === "/") return [];
  const segments = path.replace(/^\//, "").split("/");
  if (segments.every(s => s && s !== "." && s !== "..")) return segments;
}

const descriptor = (fd: number) => `/proc/self/fd/${fd}`;

// Keep each parent pinned until the next open. A guest may rename a directory or replace it with a link.
function withDirectory<T>(root: string, segments: string[], create: boolean, use: (fd: number) => T): T {
  let fd = fs.openSync(root, directoryFlags);
  try {
    for (const segment of segments) {
      const path = join(descriptor(fd), segment);
      if (create) {
        try {
          fs.mkdirSync(path);
        } catch (error) {
          if ((error as NodeJS.ErrnoException).code !== "EEXIST") throw error;
        }
      }
      const next = fs.openSync(path, directoryFlags);
      fs.closeSync(fd);
      fd = next;
    }
    return use(fd);
  } finally {
    fs.closeSync(fd);
  }
}

function removeFile(path: string, recursive: boolean) {
  if (!fs.lstatSync(path).isDirectory()) return fs.unlinkSync(path);
  if (recursive) {
    withDirectory(path, [], false, fd => {
      for (const name of fs.readdirSync(descriptor(fd))) removeFile(join(descriptor(fd), name), true);
    });
  }
  fs.rmdirSync(path);
}

function entry(path: string, info: fs.Stats) {
  const type = info.isDirectory() ? "dir" : info.isFile() ? "file" : info.isSymbolicLink() ? "symlink" : "other";
  return { path, type, mtime: Math.trunc(info.mtimeMs), size: info.size, mode: info.mode & 0o777 };
}

function list(root: string, segments: string[], query: URLSearchParams) {
  const count = Number(query.get("limit"));
  const limit = Number.isInteger(count) && count > 0 && count <= 10000 ? count : 10000;
  const recursive = query.get("recursive") === "true";
  let cursor = query.get("cursor");
  const entries: ReturnType<typeof entry>[] = [];
  function walk(fd: number, prefix: string): boolean {
    for (const name of fs.readdirSync(descriptor(fd)).sort()) {
      const child = join(descriptor(fd), name);
      const info = fs.lstatSync(child);
      const path = join(prefix, name);
      if (!cursor) {
        if (entries.length === limit) return true;
        entries.push(entry(path, info));
      } else if (cursor === path) {
        cursor = null;
      }
      if (recursive && info.isDirectory() && withDirectory(child, [], false, childFd => walk(childFd, path))) {
        return true;
      }
    }
    return false;
  }
  const more = withDirectory(root, segments, false, fd => walk(fd, join("/", ...segments)));
  return Response.json({ entries, next_cursor: more ? entries[entries.length - 1].path : null });
}

function content(path: string, range: string | null) {
  const fd = fs.openSync(path, oPath | fs.constants.O_NOFOLLOW);
  try {
    const info = fs.fstatSync(fd);
    if (!info.isFile()) fail(400, "invalid_file", "Expected a regular file");
    const headers = new Headers({
      "content-type": "application/octet-stream",
      "accept-ranges": "bytes",
      "last-modified": info.mtime.toUTCString(),
    });
    let start = 0;
    let end = info.size - 1;
    if (range) {
      const match = /^bytes=(\d*)-(\d*)$/.exec(range);
      if (match) {
        start = match[1] ? Number(match[1]) : Math.max(info.size - Number(match[2]), 0);
        if (match[1] && match[2]) end = Math.min(end, Number(match[2]));
      }
      if (!match || start > end) {
        headers.set("content-range", `bytes */${info.size}`);
        return new Response(null, { status: 416, headers });
      }
      headers.set("content-range", `bytes ${start}-${end}/${info.size}`);
    }
    headers.set("content-length", String(end - start + 1));
    if (!info.size) return new Response(null, { headers });
    const reader = fs.openSync(descriptor(fd), "r");
    const stream = fs.createReadStream("", { fd: reader, start, end });
    return new Response(stream, { status: range ? 206 : 200, headers });
  } finally {
    fs.closeSync(fd);
  }
}

async function put(root: string, segments: string[], req: Request, overwrite: boolean) {
  const tooLarge = () => fail(413, "payload_too_large", "Maximum file size is 64 MiB");
  if (Number(req.headers.get("content-length")) > fileLimit) tooLarge();
  // Stage outside the guest-writable directory and publish into the pinned parent atomically.
  const temp = join(dirname(root), ".upload-" + randomID());
  const fd = fs.openSync(temp, "wx", 0o600);
  try {
    let size = 0;
    if (req.body) {
      await pipeline(req.body, async function* (stream: AsyncIterable<Uint8Array>) {
        for await (const chunk of stream) {
          size += chunk.length;
          if (size > fileLimit) tooLarge();
          yield chunk;
        }
      }, fs.createWriteStream(descriptor(fd)), { signal: req.signal });
    }
    fs.fchmodSync(fd, 0o666);
    withDirectory(root, segments.slice(0, -1), true, parent => {
      const path = join(descriptor(parent), segments[segments.length - 1]);
      if (overwrite) fs.renameSync(temp, path);
      else fs.linkSync(temp, path);
    });
    return size;
  } finally {
    fs.closeSync(fd);
    fs.rmSync(temp, { force: true });
  }
}

export class Volumes {
  private readonly dir: string;
  private readonly deleting = new Set<string>();

  constructor(config: Config, private readonly busy: (name: string) => boolean) {
    this.dir = resolve(config.dir, "volumes");
    if (!mountFieldSafe(this.dir)) throw Error("Invalid Docker volume directory");
    fs.mkdirSync(this.dir, { recursive: true, mode: 0o700 });
  }

  private lookup(name: string) {
    if (this.deleting.has(name)) fail(409, "volume_busy", "Volume is being removed");
    const parent = join(this.dir, name);
    if (!fs.existsSync(join(parent, "id"))) return;
    const id = fs.readFileSync(join(parent, "id"), "utf8");
    if (!/^vol_[0-9a-f]{32}$/.test(id)) fail(500, "volume_storage_error", "Invalid volume storage");
    return join(parent, id);
  }

  private create(name: string) {
    const parent = join(this.dir, name);
    const root = join(parent, "vol_" + randomID());
    fs.mkdirSync(parent, 0o700);
    try {
      fs.mkdirSync(root);
      fs.chmodSync(root, 0o777); // The guest UID can differ from the service UID.
      fs.writeFileSync(join(parent, "id"), basename(root), { mode: 0o600 });
      return root;
    } catch (error) {
      fs.rmSync(parent, { recursive: true, force: true });
      throw error;
    }
  }

  async mounts(req: Record<string, MountRequest>) {
    if (Object.keys(req).length > mountLimit) fail(400, "invalid_volume", "Too many volume mounts");
    const args: string[] = [];
    const mounts: Mount[] = [];
    const failures: Record<string, unknown>[] = [];
    for (const [target, mount] of Object.entries(req)) {
      const { volume, read_only = false, required = true, share = "" } = mount;
      const subdir = mount.subdir || "/";
      const segments = parts(subdir);
      if (!validName(volume) || !target.startsWith("/") || !parts(target)?.length || !mountFieldSafe(target) ||
          !segments || !mountFieldSafe(segments.join("/")) || mount.ref || !["", "private", "node"].includes(share)) {
        fail(400, "invalid_volume", "Invalid volume mount or unsupported volume reference");
      }
      const root = this.lookup(volume);
      let failed = !root;
      if (root && segments.length) {
        try {
          withDirectory(root, segments, true, fd => {
            if (!read_only && fs.fstatSync(fd).uid === process.geteuid?.()) fs.fchmodSync(fd, 0o777);
          });
        } catch {
          failed = true;
        }
      }
      if (!root || failed) {
        const code = root ? "not_a_directory" : "volume_not_found";
        if (required) fail(400, "invalid_volume", `${code}: cannot mount volume ${volume}`);
        failures.push({ mount_path: target, volume_name: volume, state: "failed", code });
        continue;
      }
      const id = basename(root);
      let arg = `type=bind,src=${root},target=${target}`;
      if (segments.length) {
        // Docker resolves volume-subpath beneath the volume. The host source never contains guest input.
        fs.writeFileSync(join(dirname(root), ".docker"), "", { mode: 0o600 });
        arg = `type=volume,source=sandport-${id},volume-driver=local,volume-nocopy,volume-opt=type=none,` +
          `volume-opt=o=bind,volume-opt=device=${root},target=${target},volume-subpath=${segments.join("/")}`;
      }
      args.push("--mount", read_only ? arg + ",readonly" : arg);
      mounts.push({ volume_id: id, volume_name: volume, mount_path: target, subdir, read_only, share, state: "mounted" });
    }
    return { args, mounts, failures };
  }

  private async remove(name: string, root: string) {
    if (this.busy(name)) fail(409, "volume_busy", "Volume is mounted");
    this.deleting.add(name);
    try {
      const parent = dirname(root);
      if (fs.existsSync(join(parent, ".docker"))) {
        try {
          await docker(["volume", "rm", "-f", "sandport-" + basename(root)]);
        } catch {
          fail(503, "volume_storage_error", "Unable to detach Docker volume");
        }
      }
      removeFile(parent, true);
      return new Response(null, { status: 204 });
    } finally {
      this.deleting.delete(name);
    }
  }

  private async files(req: Request, query: URLSearchParams, name: string, action: string) {
    if (query.has("at") || req.headers.has("if-match") || query.has("mode") || query.has("mtime_ms")) unsupported();
    const raw = action === "POST files/folder" ? (await readJSON<{ path: string }>(req))?.path
      : query.get("path") || (action === "GET files" ? "/" : "");
    const segments = parts(raw);
    if (!segments || (!segments.length && req.method !== "GET")) fail(400, "invalid_path", "Invalid volume path");
    const root = this.lookup(name);
    if (!root) fail(404, "volume_not_found", "Volume not found");
    const path = "/" + segments.join("/");
    try {
      if (action === "GET files") return list(root, segments, query);
      if (action === "PUT files/content") {
        const size = await put(root, segments, req, query.get("overwrite") === "true");
        return Response.json({ path, size }, { status: 201 });
      }
      if (action === "POST files/folder") {
        return withDirectory(root, segments, true, () => Response.json({ path, outcome: "created" }, { status: 201 }));
      }
      const file = segments.pop();
      return withDirectory(root, segments, false, fd => {
        const target = file ? join(descriptor(fd), file) : descriptor(fd);
        if (action === "GET files/stat") {
          return Response.json(entry(path, file ? fs.lstatSync(target) : fs.fstatSync(fd)));
        }
        if (action === "DELETE files") {
          removeFile(target, query.get("recursive") === "true");
          return Response.json({ path, outcome: "removed" });
        }
        return content(target, req.headers.get("range"));
      });
    } catch (error) {
      if (error instanceof ApiError) throw error;
      const code = (error as NodeJS.ErrnoException).code;
      if (code === "ENOENT") fail(404, "file_not_found", "File not found");
      if (code === "EEXIST") fail(409, "path_exists", "File already exists");
      if (code === "EACCES") fail(403, "permission_denied", "Permission denied");
      fail(400, "file_error", "Unable to access volume path");
    }
  }

  async handle(req: Request, url: URL): Promise<Response> {
    if (req.method === "GET" && url.pathname === "/v1/volumes/limits") {
      return Response.json({ node_share: true, max_total_mounts_per_sandbox: mountLimit, max_mounts_per_sandbox: mountLimit });
    }
    const [, , , name, ...rest] = url.pathname.split("/");
    if (!name) unsupported();
    if (!validName(name)) fail(400, "invalid_name", "Invalid volume name");
    const action = req.method + " " + rest.join("/");
    if (["GET files", "GET files/stat", "GET files/content", "PUT files/content", "DELETE files", "POST files/folder"].includes(action)) {
      return this.files(req, url.searchParams, name, action);
    }
    if (rest.length ? action !== "GET health" : !["GET", "PUT", "DELETE"].includes(req.method)) unsupported();
    if (req.method === "PUT") {
      const body = await readJSON<Record<string, unknown>>(req, true);
      if (!body || typeof body !== "object" || Array.isArray(body) ||
          Object.entries(body).some(([k, v]) => k !== "sync_mode" && !(k === "type" && v === "sharedfs"))) {
        fail(422, "unsupported_volume_option", "Only live shared filesystems are supported");
      }
    }
    const existing = this.lookup(name);
    if (!existing && req.method !== "PUT") {
      if (req.method === "DELETE" && url.searchParams.get("missing_ok") === "true") return new Response(null, { status: 204 });
      fail(404, "volume_not_found", "Volume not found");
    }
    const root = existing ?? this.create(name);
    if (req.method === "DELETE") return this.remove(name, root);
    const info = fs.statSync(root);
    const id = basename(root);
    if (action === "GET health") return Response.json({ volume_id: id, status: "ok", reason: null });
    const storage = fs.statfsSync(root);
    return Response.json({
      id, name, kind: "volume", type: "sharedfs", temporary: false, size_limit_bytes: storage.blocks * storage.bsize,
      head_commit_id: null, last_commit_at: null, updated_at: info.mtime, created_at: fs.statSync(join(dirname(root), "id")).mtime,
    }, { status: existing ? 200 : 201 });
  }
}
