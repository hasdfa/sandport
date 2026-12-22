import { useCallback, useEffect, useState, useSyncExternalStore } from 'react';
import { ApiError, api, isAbort, toApiError } from './api';

interface PollState<T> {
  key: string | null;
  data?: T;
  error?: ApiError;
  loading: boolean;
  at?: number;
}

/** GET a JSON resource, cancel on change or unmount, and optionally refresh while the tab is visible. */
export function usePoll<T>(path: string | null, intervalMs = 0) {
  const [state, setState] = useState<PollState<T>>({ key: path, loading: path !== null });
  const [tick, setTick] = useState(0);

  useEffect(() => {
    if (path === null) return;
    let alive = true;
    let ctrl: AbortController | undefined;
    let timer: number | undefined;
    const schedule = () => {
      if (alive && intervalMs > 0) timer = window.setTimeout(tickOnce, intervalMs);
    };
    const run = async () => {
      ctrl?.abort();
      ctrl = new AbortController();
      setState((s) => (s.key === path ? { ...s, loading: true } : { key: path, loading: true }));
      try {
        const data = await api<T>(path, { signal: ctrl.signal });
        if (alive) setState({ key: path, data, loading: false, at: Date.now() });
      } catch (e) {
        if (!alive || isAbort(e)) return;
        setState((s) => ({ key: path, data: s.key === path ? s.data : undefined, at: s.at, error: toApiError(e), loading: false }));
      }
      schedule();
    };
    const tickOnce = () => {
      if (document.hidden) schedule();
      else void run();
    };
    const onVisible = () => {
      if (!document.hidden && intervalMs > 0) {
        window.clearTimeout(timer);
        void run();
      }
    };
    document.addEventListener('visibilitychange', onVisible);
    void run();
    return () => {
      alive = false;
      ctrl?.abort();
      window.clearTimeout(timer);
      document.removeEventListener('visibilitychange', onVisible);
    };
  }, [path, intervalMs, tick]);

  const reload = useCallback(() => setTick((t) => t + 1), []);
  const current = state.key === path;
  return {
    data: current ? state.data : undefined,
    error: current ? state.error : undefined,
    loading: current ? state.loading : path !== null,
    at: current ? state.at : undefined,
    reload,
  };
}

export type Tab = 'overview' | 'logs' | 'processes' | 'files' | 'terminal';
export type Route =
  | { name: 'sandboxes'; params: URLSearchParams }
  | { name: 'new' }
  | { name: 'sandbox'; id: string; tab: Tab; params: URLSearchParams }
  | { name: 'templates' }
  | { name: 'volumes' }
  | { name: 'system' };

const TABS: Tab[] = ['overview', 'logs', 'processes', 'files', 'terminal'];

function parse(hash: string): Route {
  const raw = hash.replace(/^#\/?/, '');
  const [pathPart, query = ''] = raw.split('?', 2);
  const params = new URLSearchParams(query);
  const parts = pathPart.split('/').filter(Boolean).map((p) => {
    try {
      return decodeURIComponent(p);
    } catch {
      return p;
    }
  });
  const [head, id, tab] = parts;
  if (head === 'new') return { name: 'new' };
  if (head === 'templates') return { name: 'templates' };
  if (head === 'volumes') return { name: 'volumes' };
  if (head === 'system') return { name: 'system' };
  if (head === 'sandboxes' && id) {
    const t = TABS.find((x) => x === tab) ?? 'overview';
    return { name: 'sandbox', id, tab: t, params };
  }
  return { name: 'sandboxes', params };
}

const subscribe = (cb: () => void) => {
  window.addEventListener('hashchange', cb);
  return () => window.removeEventListener('hashchange', cb);
};

export function useRoute(): Route {
  const hash = useSyncExternalStore(subscribe, () => window.location.hash);
  // URLSearchParams is mutable, so parse per hash value rather than caching across renders.
  return parse(hash);
}

export function go(hash: string, replace = false) {
  const target = hash.startsWith('#') ? hash : `#${hash}`;
  if (target === window.location.hash) return;
  if (replace) {
    history.replaceState(null, '', target);
    window.dispatchEvent(new HashChangeEvent('hashchange'));
  } else {
    window.location.hash = target;
  }
}

export function sandboxHref(id: string, tab: Tab = 'overview', query = ''): string {
  return `#/sandboxes/${encodeURIComponent(id)}${tab === 'overview' ? '' : `/${tab}`}${query ? `?${query}` : ''}`;
}

export type Theme = 'light' | 'dark';
const THEME_KEY = 'sandport-theme';

export function initialTheme(): Theme {
  try {
    const t = localStorage.getItem(THEME_KEY);
    if (t === 'light' || t === 'dark') return t;
  } catch {
    // Storage can be unavailable in private windows.
  }
  return window.matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light';
}

export function useTheme() {
  const [theme, setTheme] = useState<Theme>(initialTheme);
  useEffect(() => {
    document.documentElement.dataset.mode = theme;
  }, [theme]);
  const toggle = useCallback(() => {
    setTheme((t) => {
      const next = t === 'dark' ? 'light' : 'dark';
      try {
        localStorage.setItem(THEME_KEY, next);
      } catch {
        // Keep the in-memory choice.
      }
      return next;
    });
  }, []);
  return { theme, toggle };
}

/** Re-render periodically so relative timestamps stay current. */
export function useNow(ms = 30_000): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const t = window.setInterval(() => setNow(Date.now()), ms);
    return () => window.clearInterval(t);
  }, [ms]);
  return now;
}
