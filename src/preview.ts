import { createHmac } from "node:crypto";
import { z } from "zod";
import type { Box } from "./boxes";
import { type Config, equal, fail, randomID } from "./common";

export const exposure = z.strictObject({
  port: z.int().min(1).max(65535),
  public: z.literal(false).optional(),
  direct: z.literal(false).optional(),
  protocol: z.enum(["", "http"]).optional(),
  ttl_seconds: z.int().min(0).max(31536000).optional(),
});

const now = () => Math.floor(Date.now() / 1000);

function sign(config: Config, box: Box, port: number, expiry: number, nonce: string) {
  const payload = [port, expiry, nonce].join(".");
  const signature = createHmac("sha256", config.key)
    .update(["preview", box.id, box.ports[port], payload].join("/")).digest("hex");
  return payload + "." + signature;
}

export function verify(config: Config, box: Box, token: string) {
  if (!token || token.length > 120) return;
  const [p, timestamp, nonce] = token.split(".");
  const port = Number(p), expiry = Number(timestamp);
  if (!Number.isInteger(port) || !box.ports[port] || !Number.isInteger(expiry) ||
      expiry <= now() || !nonce || box.revoked[nonce] || !equal(token, sign(config, box, port, expiry, nonce))) return;
  return { port, nonce, expiry };
}

export function expose(config: Config, box: Box, request: z.infer<typeof exposure>) {
  const { port, ttl_seconds } = request;
  box.ports[port] ??= randomID();
  const token = sign(config, box, port, now() + (ttl_seconds || 86400), randomID());
  const url = [config.origin, "preview", box.id, port].join("/") + "?t=" + token;
  return { port, url, token, public: false, protocol: "http" };
}

export function revoke(config: Config, box: Box, token: string) {
  const verified = verify(config, box, token);
  if (!verified) fail(400, "invalid_preview_token", "Expected a current preview token for this sandbox");
  for (const [nonce, expiry] of Object.entries(box.revoked)) {
    if (expiry <= now()) delete box.revoked[nonce];
  }
  box.revoked[verified.nonce] = verified.expiry;
}

export type Bridge = { upstream: WebSocket };

export const websocket: Bun.WebSocketHandler<Bridge> = {
  open(socket) {
    const { upstream } = socket.data;
    upstream.onmessage = ({ data }) => {
      if (socket.send(data) === 0) upstream.close();
    };
    upstream.onclose = () => socket.close();
    upstream.onerror = () => socket.close(1011);
  },
  message(socket, message) {
    const { upstream } = socket.data;
    if (upstream.readyState !== WebSocket.OPEN || upstream.bufferedAmount > 16 << 20) {
      socket.close(1011);
      return;
    }
    upstream.send(message);
  },
  close(socket) {
    socket.data.upstream.close();
  },
  backpressureLimit: 16 << 20,
  closeOnBackpressureLimit: true,
};

const upstreamError = () => fail(502, "unavailable", "Preview upstream unreachable");

async function upgrade(req: Request, server: Bun.Server<Bridge>, target: string, headers: Headers) {
  const protocols = headers.get("sec-websocket-protocol")?.split(",").map(s => s.trim());
  for (const name of Array.from(headers.keys()).filter(key => key.startsWith("sec-websocket-"))) headers.delete(name);
  const upstream = new WebSocket("ws://" + target, { headers, protocols });
  upstream.binaryType = "arraybuffer";
  return new Promise<undefined>((resolve, reject) => {
    const timer = setTimeout(failed, 5000);
    function failed() {
      clearTimeout(timer);
      upstream.close();
      reject(Error("WebSocket connection failed"));
    }
    upstream.onerror = failed;
    upstream.onopen = () => {
      clearTimeout(timer);
      const accepted = server.upgrade(req, {
        data: { upstream }, headers: upstream.protocol ? { "Sec-WebSocket-Protocol": upstream.protocol } : {},
      });
      if (accepted) resolve(undefined);
      else failed();
    };
  }).catch(upstreamError);
}

function stripHopByHop(headers: Headers) {
  const connection = headers.get("connection")?.split(",").map(h => h.trim()) ?? [];
  for (const name of ["connection", "keep-alive", "proxy-authenticate", "proxy-authorization", "te",
    "trailer", "transfer-encoding", "upgrade", ...connection]) {
    if (name) headers.delete(name);
  }
}

export async function forward(req: Request, server: Bun.Server<Bridge>, config: Config,
  ip: string, port: number, path: string, query: URLSearchParams) {
  query.delete("t");
  const target = (ip.includes(":") ? "[" + ip + "]" : ip) + ":" + port + (path || "/") +
    (query.size ? "?" + query.toString() : "");
  const headers = new Headers(req.headers);
  stripHopByHop(headers);
  for (const key of ["x-pt-token", "x-pt-preview-token", "referer", "host", "content-length",
    "forwarded", "x-forwarded-host", "x-forwarded-proto", "x-forwarded-for"]) headers.delete(key);
  if (equal(headers.get("authorization") ?? "", "Bearer " + config.key)) headers.delete("authorization");
  if (req.headers.get("upgrade")?.toLowerCase() === "websocket") return upgrade(req, server, target, headers);

  const upstream = await fetch("http://" + target, {
    method: req.method, headers, body: req.body, redirect: "manual", decompress: false,
    signal: req.signal,
  }).catch(upstreamError);
  const response = new Headers(upstream.headers);
  stripHopByHop(response);
  response.set("referrer-policy", "no-referrer");
  response.set("cache-control", "no-store");
  return new Response(upstream.body, { status: upstream.status, headers: response });
}
