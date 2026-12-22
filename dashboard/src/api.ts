export class ApiError extends Error {
  readonly status: number;
  readonly code: string;
  constructor(status: number, message: string, code = '') {
    super(message);
    this.name = 'ApiError';
    this.status = status;
    this.code = code;
  }
}

export const SESSION_EXPIRED = 'sandport:session-expired';

const AUTH_PATHS = new Set(['/login', '/session', '/logout']);

function readable(status: number): string {
  if (status === 401) return 'Your session has expired. Sign in again.';
  if (status === 403) return 'Access denied.';
  if (status === 404) return 'Not found.';
  if (status === 409) return 'The request conflicts with the current state.';
  if (status === 429) return 'Too many requests. Wait a moment and try again.';
  if (status === 501) return 'This operation is unavailable on this backend.';
  if (status === 502 || status === 503 || status === 504) return 'The Sandport server is unavailable.';
  return `Request failed (${status}).`;
}

/** Fetch `/api{path}` with the dashboard header. Rejects with ApiError on HTTP and network failures. */
export async function raw(path: string, init: RequestInit = {}): Promise<Response> {
  const headers = new Headers(init.headers);
  headers.set('X-Sandport-Dashboard', '1');
  if (typeof init.body === 'string' && !headers.has('Content-Type')) {
    headers.set('Content-Type', 'application/json');
  }
  let res: Response;
  try {
    res = await fetch(`/api${path}`, { ...init, headers, credentials: 'same-origin' });
  } catch (e) {
    if (isAbort(e)) throw e;
    throw new ApiError(0, 'Cannot reach the dashboard server. Check your connection.', 'network');
  }
  if (res.ok) return res;
  let message = '';
  let code = '';
  try {
    const body: unknown = await res.json();
    if (body && typeof body === 'object') {
      const b = body as Record<string, unknown>;
      if (typeof b.error === 'string') message = b.error;
      else if (typeof b.message === 'string') message = b.message;
      if (typeof b.code === 'string') code = b.code;
    }
  } catch {
    // Non-JSON error bodies fall back to a status message.
  }
  if (res.status === 401 && !AUTH_PATHS.has(path)) {
    window.dispatchEvent(new Event(SESSION_EXPIRED));
  }
  throw new ApiError(res.status, message || readable(res.status), code);
}

export async function api<T>(path: string, init?: RequestInit): Promise<T> {
  const res = await raw(path, init);
  const text = await res.text();
  if (!text) return undefined as T;
  try {
    return JSON.parse(text) as T;
  } catch {
    throw new ApiError(res.status, 'The server returned an unreadable response.', 'invalid_json');
  }
}

export function json(method: string, body?: unknown, headers?: HeadersInit): RequestInit {
  return { method, headers, body: body === undefined ? undefined : JSON.stringify(body) };
}

export function isAbort(e: unknown): boolean {
  return e instanceof DOMException && e.name === 'AbortError';
}

export function toApiError(e: unknown): ApiError {
  if (e instanceof ApiError) return e;
  return new ApiError(0, e instanceof Error ? e.message : 'Unexpected error');
}

export const enc = encodeURIComponent;
