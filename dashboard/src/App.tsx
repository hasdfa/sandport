import { Badge } from '@cloudflare/kumo/components/badge';
import { Button, LinkButton } from '@cloudflare/kumo/components/button';
import { Link } from '@cloudflare/kumo/components/link';
import { Sidebar, useSidebar } from '@cloudflare/kumo/components/sidebar';
import { Text } from '@cloudflare/kumo/components/text';
import { ToastProvider } from '@cloudflare/kumo/components/toast';
import { CubeIcon, HardDriveIcon, HardDrivesIcon, MoonIcon, SignOutIcon, StackIcon, SunIcon } from '@phosphor-icons/react';
import { lazy, Suspense, useEffect, useState } from 'react';
import { SESSION_EXPIRED, api, isAbort, json, toApiError, type ApiError } from './api';
import { Login } from './Login';
import type { Diagnostics } from './types';
import { go, usePoll, useRoute, useTheme, type Route } from './hooks';
import { ErrorNotice, Mark, Spinner, useToast } from './ui';

const CreateSandbox = lazy(() => import('./CreateSandbox').then((m) => ({ default: m.CreateSandbox })));
const SandboxDetail = lazy(() => import('./SandboxDetail').then((m) => ({ default: m.SandboxDetail })));
const Resources = lazy(() => import('./Resources').then((m) => ({ default: m.Resources })));
const Sandboxes = lazy(() => import('./Sandboxes').then((m) => ({ default: m.Sandboxes })));
const System = lazy(() => import('./System').then((m) => ({ default: m.System })));

type Session = 'checking' | 'in' | 'out' | 'expired' | 'error';

export function App() {
  const { theme, toggle } = useTheme();
  const [session, setSession] = useState<Session>('checking');
  const [sessionError, setSessionError] = useState<ApiError | null>(null);

  const [attempt, setAttempt] = useState(0);

  useEffect(() => {
    const ctrl = new AbortController();
    api<{ authenticated: boolean }>('/session', { signal: ctrl.signal }).then(
      (r) => setSession(r?.authenticated ? 'in' : 'out'),
      (e: unknown) => {
        if (isAbort(e)) return;
        const err = toApiError(e);
        if (err.status === 401) setSession('out');
        else {
          setSessionError(err);
          setSession('error');
        }
      },
    );
    return () => ctrl.abort();
  }, [attempt]);

  useEffect(() => {
    const expire = () => setSession((s) => (s === 'in' ? 'expired' : s));
    window.addEventListener(SESSION_EXPIRED, expire);
    return () => window.removeEventListener(SESSION_EXPIRED, expire);
  }, []);

  if (session === 'checking') {
    return (
      <div className="flex min-h-dvh flex-col items-center justify-center gap-4 p-4" aria-busy="true">
        <Mark size={30} />
        <Spinner label="Checking session" />
      </div>
    );
  }
  if (session === 'error' && sessionError) {
    return (
      <div className="flex min-h-dvh flex-col items-center justify-center gap-4 p-4">
        <Mark size={30} />
        <div className="max-w-md">
          <ErrorNotice
            error={sessionError}
            onRetry={() => {
              setSession('checking');
              setAttempt((n) => n + 1);
            }}
          />
        </div>
      </div>
    );
  }
  if (session !== 'in') {
    return <Login expired={session === 'expired'} onSignedIn={() => setSession('in')} theme={theme} onTheme={toggle} />;
  }
  return (
    <ToastProvider>
      <Sidebar.Provider mobileBreakpoint={1024}>
        <Shell theme={theme} onTheme={toggle} onSignedOut={() => setSession('out')} />
      </Sidebar.Provider>
    </ToastProvider>
  );
}

const NAV = [
  { key: 'sandboxes', href: '#/sandboxes', label: 'Sandboxes', icon: CubeIcon },
  { key: 'templates', href: '#/templates', label: 'Templates', icon: StackIcon },
  { key: 'volumes', href: '#/volumes', label: 'Volumes', icon: HardDriveIcon },
  { key: 'system', href: '#/system', label: 'System', icon: HardDrivesIcon },
] as const;

function section(route: Route): string {
  if (route.name === 'sandbox' || route.name === 'new') return 'sandboxes';
  return route.name;
}

function Shell({ theme, onTheme, onSignedOut }: { theme: 'light' | 'dark'; onTheme: () => void; onSignedOut: () => void }) {
  const route = useRoute();
  const { isMobile, openMobile, setOpenMobile } = useSidebar();
  const diag = usePoll<Diagnostics>('/v1/diagnostics', 15_000);
  const toast = useToast();
  const [leaving, setLeaving] = useState(false);
  const active = section(route);
  const backend = diag.data?.backend ?? '';

  useEffect(() => {
    const titles: Record<string, string> = { sandboxes: 'Sandboxes', templates: 'Templates', volumes: 'Volumes', system: 'System' };
    const page = route.name === 'new' ? 'New sandbox' : route.name === 'sandbox' ? route.id : titles[route.name];
    document.title = `${page} · Sandport`;
  }, [route]);

  const signOut = async () => {
    setLeaving(true);
    try {
      await api('/logout', json('POST'));
      onSignedOut();
    } catch {
      setLeaving(false);
      toast('Sign-out could not be confirmed. Check your connection and try again.', 'bad');
    }
  };

  const closeNav = () => setOpenMobile(false);

  return (
    <>
      <Link
        className="sr-only focus:not-sr-only focus:absolute focus:z-50"
        href="#main"
        onClick={(e) => { e.preventDefault(); document.getElementById('main')?.focus(); }}
      >
        Skip to content
      </Link>
      <div className="lg:sticky lg:top-0 lg:h-dvh">
        <Sidebar>
          <Sidebar.Header>
            <LinkButton variant="ghost" href="#/sandboxes" aria-label="Sandport home" onClick={closeNav} icon={<Mark />}>
              <Text variant="heading">Sandport</Text>
            </LinkButton>
            {isMobile && <Sidebar.Close className="ml-auto" />}
          </Sidebar.Header>
          <Sidebar.Content>
            <nav aria-label="Primary">
              <Sidebar.Menu>
                {NAV.map(({ key, href, label, icon }) => (
                  <Sidebar.MenuButton
                    key={key}
                    icon={icon}
                    href={href}
                    active={active === key}
                    aria-current={active === key ? 'page' : undefined}
                    onClick={closeNav}
                  >
                    {label}
                    {key === 'sandboxes' && diag.data && <Sidebar.MenuBadge>{diag.data.reserved.sandboxes}</Sidebar.MenuBadge>}
                  </Sidebar.MenuButton>
                ))}
              </Sidebar.Menu>
            </nav>
          </Sidebar.Content>
          <Sidebar.Footer>
            <Link
              href="#/system"
              aria-label="Connection status"
              title={diag.error?.message ?? (diag.data && `${diag.data.backend} · ${diag.data.database}`)}
              className="min-w-0"
              variant="plain"
              onClick={closeNav}
            >
              {diag.error ? (
                <Badge variant="error">Unreachable</Badge>
              ) : diag.data ? (
                <Badge variant="success" className="max-w-full">
                  <span className="truncate">{diag.data.backend} · {diag.data.database}</span>
                </Badge>
              ) : <Spinner label="Checking connection" />}
            </Link>
            <div className="ml-auto flex shrink-0 items-center gap-1">
              <Button
                variant="ghost"
                shape="square"
                onClick={onTheme}
                aria-label={theme === 'dark' ? 'Use light theme' : 'Use dark theme'}
                title={theme === 'dark' ? 'Light theme' : 'Dark theme'}
                icon={theme === 'dark' ? SunIcon : MoonIcon}
              />
              <Button
                variant="ghost"
                shape="square"
                icon={SignOutIcon}
                aria-label="Sign out"
                title="Sign out"
                onClick={() => void signOut()}
                disabled={leaving}
              />
            </div>
          </Sidebar.Footer>
        </Sidebar>
      </div>
      <main id="main" className="mx-auto flex min-w-0 max-w-7xl flex-1 flex-col gap-5 p-4 sm:p-6 lg:p-8" tabIndex={-1}>
        {isMobile && (
          <header className="flex items-center gap-2">
            <Sidebar.Trigger aria-label="Open navigation" aria-expanded={openMobile} />
            <Mark />
            <Text variant="heading">Sandport</Text>
          </header>
        )}
        <Suspense key={route.name} fallback={<Spinner />}>
          {route.name === 'sandboxes' && (
            <Sandboxes params={route.params} diagnostics={diag.data} onDiagnostics={diag.reload} />
          )}
          {route.name === 'new' && (
            <CreateSandbox
              backend={backend}
              diagnostics={diag.data}
              onCreated={(id) => {
                diag.reload();
                go(`#/sandboxes/${encodeURIComponent(id)}`);
              }}
            />
          )}
          {route.name === 'sandbox' && (
            <SandboxDetail key={route.id} dark={theme === 'dark'} id={route.id} tab={route.tab} params={route.params} onChanged={diag.reload} />
          )}
          {(route.name === 'templates' || route.name === 'volumes') && (
            <Resources
              section={route.name}
              backend={backend}
              onSandbox={(id) => go(`#/sandboxes/${encodeURIComponent(id)}`)}
            />
          )}
          {route.name === 'system' && <System diag={diag} />}
        </Suspense>
      </main>
    </>
  );
}
