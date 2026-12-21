import { expect, setSystemTime, test } from "bun:test";
import type { Box } from "../src/boxes";
import { ApiError, type Config, randomID } from "../src/common";
import { type Bridge, expose, forward, revoke, verify, websocket } from "../src/preview";

const config: Config = {
  backend: "docker", origin: "https://preview.example", key: randomID(),
  dir: "", image: "", template: "default", builds: false, internet: false,
};

test("preview tokens bind sandbox, port, expiration and exposure lifetime", () => {
  const box = { id: "sbx_" + randomID(), ports: {}, revoked: {} } as Box;
  const first = expose(config, box, { port: 8000, ttl_seconds: 30 });
  const second = expose(config, box, { port: 8000 });
  expect(first.url).toBe(config.origin + "/preview/" + box.id + "/8000?t=" + first.token);
  expect(verify(config, box, first.token)?.port).toBe(8000);
  expect(verify(config, box, first.token + "x")).toBeUndefined();
  expect(verify(config, { ...box, id: "sbx_" + randomID() }, first.token)).toBeUndefined();
  const other = expose(config, box, { port: 8080 });
  expect(verify(config, box, first.token.replace(/^8000/, "8080"))).toBeUndefined();
  revoke(config, box, first.token);
  expect(verify(config, box, first.token)).toBeUndefined();
  expect(() => revoke(config, box, first.token)).toThrow(ApiError);
  expect(verify(config, box, second.token)?.port).toBe(8000);
  delete box.ports[8000];
  const fresh = expose(config, box, { port: 8000, ttl_seconds: 30 });
  expect(verify(config, box, second.token)).toBeUndefined();
  try {
    setSystemTime(new Date(Date.now() + 31_000));
    expect(verify(config, box, fresh.token)).toBeUndefined();
    expect(verify(config, box, other.token)?.port).toBe(8080);
  } finally {
    setSystemTime();
  }
});

const host = { hostname: "127.0.0.1", port: 0 };
const clientHeaders = {
  Authorization: "Bearer agent", "X-Pt-Token": "primary", "X-Pt-Preview-Token": "secondary",
  Referer: "https://example.test/preview?t=secret", "X-Forwarded-For": "192.0.2.1",
};

function proxy(port: number) {
  return Bun.serve<Bridge>({
    ...host, websocket,
    fetch(req, server) {
      const url = new URL(req.url);
      return forward(req, server, config, host.hostname, port, url.pathname, url.searchParams);
    },
  });
}

function checkUpstream(request: Request, path: string, auth: string | null) {
  const url = new URL(request.url);
  expect(url.pathname + url.search).toBe(path + "?z=3");
  expect(request.headers.get("authorization")).toBe(auth);
  for (const header of ["x-pt-token", "x-pt-preview-token", "referer", "x-forwarded-for"]) {
    expect(request.headers.has(header)).toBeFalse();
  }
}

test("preview HTTP preserves encoded paths, request bodies and only the agent bearer", async () => {
  const requests: Request[] = [];
  const guest = Bun.serve({
    ...host,
    async fetch(req) {
      requests.push(req);
      return new Response(await req.text(), { status: 201 });
    },
  });
  const edge = proxy(guest.port!);
  try {
    const url = new URL("/agent/a%2Fb?t=secret&z=3&t=extra", edge.url);
    for (const authorization of ["Bearer agent", "Bearer " + config.key]) {
      const res = await fetch(url, {
        method: "POST", headers: { ...clientHeaders, Authorization: authorization }, body: "payload",
      });
      expect(res.status).toBe(201);
      expect(res.headers.get("cache-control")).toBe("no-store");
      expect(res.headers.get("referrer-policy")).toBe("no-referrer");
      expect(await res.text()).toBe("payload");
    }
    checkUpstream(requests[0]!, "/agent/a%2Fb", "Bearer agent");
    checkUpstream(requests[1]!, "/agent/a%2Fb", null);
  } finally {
    await edge.stop(true);
    await guest.stop(true);
  }
});

test("preview streams an SSE event while upstream is still open", async () => {
  const gate = Promise.withResolvers<void>();
  const guest = Bun.serve({
    ...host,
    fetch() {
      const stream = new ReadableStream<Uint8Array>({
        start(controller) {
          controller.enqueue(Buffer.from("data: first\n\n"));
          gate.promise.then(() => controller.close());
        },
      });
      return new Response(stream, { headers: { "Content-Type": "text/event-stream" } });
    },
  });
  const edge = proxy(guest.port!);
  try {
    const res = await fetch(new URL("/events", edge.url), { signal: AbortSignal.timeout(2500) });
    expect(res.headers.get("content-type")).toContain("text/event-stream");
    const reader = res.body!.getReader();
    expect(new TextDecoder().decode((await reader.read()).value)).toBe("data: first\n\n");
    gate.resolve();
    expect((await reader.read()).done).toBeTrue();
  } finally {
    gate.resolve();
    await edge.stop(true);
    await guest.stop(true);
  }
});

test.each(["", "echo"])("WebSocket preview forwards authenticated text and binary frames (protocol '%s')", async protocol => {
  const requests: Request[] = [];
  const guest = Bun.serve({
    ...host,
    fetch(req, server) {
      requests.push(req);
      if (req.headers.get("authorization") !== "Bearer agent") return new Response(null, { status: 401 });
      if (server.upgrade(req, { headers: protocol ? { "Sec-WebSocket-Protocol": protocol } : {} })) return;
      return new Response(null, { status: 400 });
    },
    websocket: { message(socket, message) { socket.send(message); } },
  });
  const edge = proxy(guest.port!);
  const ws = new WebSocket("ws://127.0.0.1:" + edge.port + "/socket?t=private&z=3", {
    headers: clientHeaders, protocols: protocol ? [protocol] : undefined,
  });
  ws.binaryType = "arraybuffer";
  const echo = Promise.withResolvers<void>();
  const timer = setTimeout(() => echo.reject(Error("WebSocket echo timed out")), 3000);
  try {
    const messages: unknown[] = [];
    ws.onopen = () => {
      ws.send("hello");
      ws.send(new Uint8Array([0, 1, 255]));
    };
    ws.onmessage = ({ data }) => {
      messages.push(data);
      if (messages.length === 2) echo.resolve();
    };
    ws.onerror = () => echo.reject(Error("WebSocket upgrade failed"));
    ws.onclose = () => echo.reject(Error("WebSocket closed before echo"));
    await echo.promise;
    expect(ws.protocol).toBe(protocol);
    expect(messages[0]).toBe("hello");
    expect(messages[1]).toEqual(new Uint8Array([0, 1, 255]).buffer);
    checkUpstream(requests[0]!, "/socket", "Bearer agent");
  } finally {
    clearTimeout(timer);
    ws.close();
    await edge.stop(true);
    await guest.stop(true);
  }
});
