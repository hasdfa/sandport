import { TerminalWindowIcon } from '@phosphor-icons/react';
import { useEffect, useLayoutEffect, useRef, useState } from 'react';
import { Badge } from '@cloudflare/kumo/components/badge';
import { Button } from '@cloudflare/kumo/components/button';
import { LayerCard } from '@cloudflare/kumo/components/layer-card';
import { Table } from '@cloudflare/kumo/components/table';
import { Tabs } from '@cloudflare/kumo/components/tabs';
import { Text } from '@cloudflare/kumo/components/text';
import { api, enc, isAbort, toApiError, type ApiError } from './api';
import { absolute, bytes, relative } from './format';
import { usePoll } from './hooks';
import type { Proc, ProcLogs, Sandbox } from './types';
import { Empty, ErrorNotice, Loading, Notice } from './ui';

const CHUNK = 256 * 1024;
const KEEP = 1024 * 1024;

function status(p: { running: boolean; exit_code: number | null; timed_out?: boolean; signal?: number }) {
  if (p.running) return { text: 'Running', tone: 'success' } as const;
  if (p.timed_out) return { text: 'Timed out', tone: 'warning' } as const;
  if (p.signal) return { text: `Signal ${p.signal}`, tone: 'warning' } as const;
  if (p.exit_code === 0) return { text: 'Exited 0', tone: 'neutral' } as const;
  if (p.exit_code === null) return { text: 'Exited', tone: 'neutral' } as const;
  return { text: `Exited ${p.exit_code}`, tone: 'error' } as const;
}

export function Processes({ b }: { b: Sandbox }) {
  const running = b.state === 'running';
  const list = usePoll<{ procs: Proc[] }>(running ? `/v1/sandboxes/${enc(b.id)}/processes` : null, 3000);
  const [selected, setSelected] = useState<string | null>(null);
  const procs = [...(list.data?.procs ?? [])].sort((x, y) => y.started_at - x.started_at);
  const current = procs.find((p) => p.handle === selected) ?? procs[0];

  if (!running || list.error?.code === 'sandbox_not_running') {
    return (
      <Empty icon={<TerminalWindowIcon size={32} aria-hidden="true" />} title="Sandbox is not running">
        <Text variant="secondary">
          Processes exist only while the sandbox runs. Their records reset when it stops or restarts.
        </Text>
      </Empty>
    );
  }
  if (list.error && !list.data) return <ErrorNotice error={list.error} onRetry={list.reload} />;
  if (!list.data) {
    return (
      <Loading>Loading processes</Loading>
    );
  }
  if (procs.length === 0) {
    return (
      <Empty icon={<TerminalWindowIcon size={32} aria-hidden="true" />} title="No processes">
        <Text variant="secondary">
          Background processes and terminals started through the API since the last start appear here with their output.
        </Text>
      </Empty>
    );
  }

  return (
    <div className="flex min-w-0 flex-col gap-5">
      {list.error && <ErrorNotice error={list.error} onRetry={list.reload} compact />}
      <LayerCard className="max-h-80 overflow-auto p-0">
        <Table>
          <Table.Header sticky>
            <Table.Row>
              <Table.Head>Command</Table.Head>
              <Table.Head>Status</Table.Head>
              <Table.Head className="hidden sm:table-cell">PID</Table.Head>
              <Table.Head className="hidden sm:table-cell">Started</Table.Head>
            </Table.Row>
          </Table.Header>
          <Table.Body>
            {procs.map((p) => {
              const s = status(p);
              const active = current?.handle === p.handle;
              const cmd = p.cmd.join(' ');
              return (
                <Table.Row
                  key={p.handle}
                  aria-selected={active}
                  variant={active ? 'selected' : 'default'}
                  onClick={() => setSelected(p.handle)}
                >
                  <Table.Cell className="w-full max-w-0 min-w-40">
                    <Button
                      variant="ghost"
                      size="sm"
                      className="w-full min-w-0 justify-start"
                      onClick={() => setSelected(p.handle)}
                      aria-pressed={active}
                    >
                      <Text variant="mono" truncate title={cmd}>{cmd}</Text>
                    </Button>
                    <div className="flex min-w-0 px-2">
                      <Text variant="mono-secondary" truncate>
                        {p.handle}
                        {p.pty && ' · PTY'}
                      </Text>
                    </div>
                  </Table.Cell>
                  <Table.Cell className="whitespace-nowrap">
                    <Badge appearance="dot" variant={s.tone}>
                      {s.text}
                    </Badge>
                  </Table.Cell>
                  <Table.Cell className="hidden sm:table-cell">
                    <Text variant="mono">{p.pid}</Text>
                  </Table.Cell>
                  <Table.Cell className="hidden whitespace-nowrap sm:table-cell" title={absolute(p.started_at * 1000)}>
                    {relative(p.started_at * 1000)}
                  </Table.Cell>
                </Table.Row>
              );
            })}
          </Table.Body>
        </Table>
      </LayerCard>
      {current && <Output key={current.handle} sid={b.id} p={current} />}
    </div>
  );
}

// eslint-disable-next-line no-control-regex
const ANSI = /\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[@-Z\\-_]/g;

interface Stream {
  text: string;
  offset: number;
  dropped: number;
  clipped: boolean;
}

function append(s: Stream, chunk: string, dropped: number, offset: number): Stream {
  let text = s.text + chunk;
  let clipped = s.clipped;
  if (text.length > KEEP) {
    text = text.slice(text.length - KEEP);
    clipped = true;
  }
  return { text, offset, dropped: s.dropped + dropped, clipped };
}

function decode64(s: string): Uint8Array {
  const bin = atob(s);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

function Output({ sid, p }: { sid: string; p: Proc }) {
  const empty: Stream = { text: '', offset: 0, dropped: 0, clipped: false };
  const [out, setOut] = useState<Stream>(empty);
  const [err, setErr] = useState<Stream>(empty);
  const [done, setDone] = useState(false);
  const [error, setError] = useState<ApiError | null>(null);
  const [view, setView] = useState<'stdout' | 'stderr'>('stdout');
  const [touched, setTouched] = useState(false);
  const box = useRef<HTMLDivElement>(null);
  const pinned = useRef(true);

  useEffect(() => {
    const ctrl = new AbortController();
    const dec = { out: new TextDecoder(), err: new TextDecoder() };
    let so = 0;
    let se = 0;
    let timer: number | undefined;
    const pull = async () => {
      try {
        const r = await api<ProcLogs>(
          `/v1/sandboxes/${enc(sid)}/processes/${enc(p.handle)}/logs?encoding=base64&limit=${CHUNK}&stdout_offset=${so}&stderr_offset=${se}`,
          { signal: ctrl.signal },
        );
        const a = dec.out.decode(decode64(r.stdout), { stream: true }).replace(ANSI, '');
        const e = dec.err.decode(decode64(r.stderr), { stream: true }).replace(ANSI, '');
        const more = r.stdout_offset - so >= CHUNK || r.stderr_offset - se >= CHUNK;
        so = r.stdout_offset;
        se = r.stderr_offset;
        if (a || r.stdout_dropped) setOut((s) => append(s, a, r.stdout_dropped, so));
        if (e || r.stderr_dropped) setErr((s) => append(s, e, r.stderr_dropped, se));
        setError(null);
        if (more) timer = window.setTimeout(pull, 0);
        else if (r.running) timer = window.setTimeout(pull, document.hidden ? 5000 : 1500);
        else setDone(true);
      } catch (x) {
        if (isAbort(x)) return;
        const e2 = toApiError(x);
        setError(e2);
        if (e2.status !== 404 && e2.status !== 409) timer = window.setTimeout(pull, 5000);
      }
    };
    void pull();
    return () => {
      ctrl.abort();
      window.clearTimeout(timer);
    };
  }, [sid, p.handle]);

  // Show stderr when a process writes only there.
  const shown = !touched && !out.text && err.text ? 'stderr' : view;
  const s = shown === 'stdout' ? out : err;

  useLayoutEffect(() => {
    const el = box.current;
    if (el && pinned.current) el.scrollTop = el.scrollHeight;
  }, [s.text]);

  const st = status(p);
  const cmd = p.cmd.join(' ');
  return (
    <LayerCard render={<section />}>
      <LayerCard.Secondary className="flex-wrap justify-between">
        <div className="flex min-w-0 items-center gap-2">
          <Text variant="heading" as="h2" truncate title={cmd}>
            {cmd}
          </Text>
          {p.running && !done ? (
            <Badge appearance="dot" variant="success">
              Streaming
            </Badge>
          ) : (
            <Badge appearance="dot" variant={st.tone}>
              {st.text}
            </Badge>
          )}
        </div>
        <Tabs
          aria-label="Output stream"
          value={shown}
          onValueChange={(k) => {
            setTouched(true);
            setView(k === 'stderr' ? 'stderr' : 'stdout');
            pinned.current = true;
          }}
          tabs={(['stdout', 'stderr'] as const).map((k) => ({
            value: k,
            label: `${k} ${bytes(k === 'stdout' ? out.offset : err.offset)}`,
          }))}
        />
      </LayerCard.Secondary>
      <LayerCard.Primary className="gap-0 p-0">
        {error && (
          <div className="p-4">
            <ErrorNotice error={error} compact />
          </div>
        )}
        {(s.dropped > 0 || s.clipped) && (
          <div className="p-4">
            <Notice tone="warn">
              {s.dropped > 0 && `${bytes(s.dropped)} of older output was discarded by the server. `}
              {s.clipped && 'Only the last 1 MiB is shown.'}
            </Notice>
          </div>
        )}
        <div
          ref={box}
          className="h-96 overflow-auto p-4 break-words whitespace-pre-wrap lg:h-144"
          role="region"
          tabIndex={0}
          aria-label={`${shown} of ${cmd}`}
          onScroll={(e) => {
            const el = e.currentTarget;
            pinned.current = el.scrollHeight - el.scrollTop - el.clientHeight < 24;
          }}
        >
          {s.text ? (
            <Text variant="mono">{s.text}</Text>
          ) : (
            <Text variant="secondary">{done || !p.running ? `No ${shown} output.` : 'Waiting for output…'}</Text>
          )}
        </div>
      </LayerCard.Primary>
    </LayerCard>
  );
}
