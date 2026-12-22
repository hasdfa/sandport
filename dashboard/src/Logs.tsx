import { ArrowElbowDownLeftIcon, ArrowLineDownIcon, BroadcastIcon, MagnifyingGlassIcon, ScrollIcon } from '@phosphor-icons/react';
import { useLayoutEffect, useMemo, useRef, useState } from 'react';
import { Button } from '@cloudflare/kumo/components/button';
import { InputGroup } from '@cloudflare/kumo/components/input-group';
import { LayerCard } from '@cloudflare/kumo/components/layer-card';
import { Select } from '@cloudflare/kumo/components/select';
import { Text } from '@cloudflare/kumo/components/text';
import { enc } from './api';
import { relative } from './format';
import { usePoll } from './hooks';
import type { Logs as LogsReply, Sandbox } from './types';
import { Empty, ErrorNotice, Loading, Notice } from './ui';

const TAILS = [200, 500, 1000, 2000].map((t) => ({ value: t, label: `Last ${t.toLocaleString()} lines` }));

export function Logs({ b }: { b: Sandbox }) {
  const [tail, setTail] = useState(200);
  const [follow, setFollow] = useState(b.state === 'running');
  const [wrap, setWrap] = useState(true);
  const [filter, setFilter] = useState('');
  const following = follow && b.state === 'running';
  const logs = usePoll<LogsReply>(`/v1/sandboxes/${enc(b.id)}/logs?tail=${tail}`, following ? 3000 : 0);
  const box = useRef<HTMLDivElement>(null);
  const pinned = useRef(true);

  const lines = useMemo(() => {
    const all = (logs.data?.lines ?? []).map((text, i) => ({ n: i + 1, text }));
    const f = filter.trim().toLowerCase();
    return f ? all.filter((l) => l.text.toLowerCase().includes(f)) : all;
  }, [logs.data, filter]);

  useLayoutEffect(() => {
    const el = box.current;
    if (el && pinned.current) el.scrollTop = el.scrollHeight;
  }, [lines]);

  if (logs.error?.status === 501) {
    return (
      <Empty icon={<ScrollIcon size={32} aria-hidden="true" />} title="Container logs are not available">
        <Text variant="secondary">
          The {b.runtime} backend does not keep entrypoint output. Use Processes to read command output.
        </Text>
      </Empty>
    );
  }

  const digits = String(logs.data?.lines.length ?? 0).length;
  return (
    <div className="flex min-w-0 flex-col gap-5">
      {logs.error && <ErrorNotice error={logs.error} onRetry={logs.reload} compact />}
      {logs.data?.truncated && (
        <Notice tone="warn">Showing the last {tail.toLocaleString()} lines. Older output is not loaded.</Notice>
      )}
      <LayerCard render={<section />}>
        <LayerCard.Secondary className="flex-wrap justify-between">
          <div className="flex w-full flex-wrap items-center gap-2 sm:w-auto">
            <InputGroup className="w-full sm:w-64">
              <InputGroup.Addon>
                <MagnifyingGlassIcon aria-hidden="true" />
              </InputGroup.Addon>
              <InputGroup.Input
                type="search"
                aria-label="Filter log lines"
                placeholder="Filter lines"
                value={filter}
                onChange={(e) => setFilter(e.target.value)}
              />
            </InputGroup>
            <Select
              aria-label="Lines to load"
              items={TAILS}
              value={tail}
              onValueChange={(v) => {
                if (v !== null) setTail(v);
              }}
            />
          </div>
          <div className="flex flex-wrap items-center gap-2">
            <Button
              variant={wrap ? 'secondary' : 'ghost'}
              aria-pressed={wrap}
              onClick={() => setWrap((w) => !w)}
              icon={<ArrowElbowDownLeftIcon size={16} aria-hidden="true" />}
            >
              Wrap
            </Button>
            <Button
              variant={following ? 'secondary' : 'ghost'}
              aria-pressed={following}
              disabled={b.state !== 'running'}
              title={b.state === 'running' ? 'Refresh every 3 seconds' : 'Follow needs a running sandbox'}
              onClick={() => {
                setFollow((f) => !f);
                pinned.current = true;
              }}
              icon={<BroadcastIcon size={16} weight={following ? 'fill' : 'regular'} aria-hidden="true" />}
            >
              Follow
            </Button>
            <Button
              variant="ghost"
              shape="square"
              aria-label="Scroll to end"
              title="Scroll to end"
              icon={<ArrowLineDownIcon size={16} aria-hidden="true" />}
              onClick={() => {
                pinned.current = true;
                const el = box.current;
                if (el) el.scrollTop = el.scrollHeight;
              }}
            />
          </div>
        </LayerCard.Secondary>
        <LayerCard.Primary className="p-0">
          <div
            ref={box}
            className={`h-96 overflow-auto p-4 lg:h-144 ${wrap ? 'break-words whitespace-pre-wrap' : 'whitespace-pre'}`}
            role="region"
            tabIndex={0}
            aria-label="Container log output"
            onScroll={(e) => {
              const el = e.currentTarget;
              pinned.current = el.scrollHeight - el.scrollTop - el.clientHeight < 24;
            }}
          >
            {!logs.data && logs.loading ? (
              <Loading>Loading logs</Loading>
            ) : lines.length === 0 ? (
              <div className="flex justify-center p-8">
                <Text variant="secondary">{filter ? 'No lines match the filter.' : 'No output yet.'}</Text>
              </div>
            ) : (
              lines.map((l) => (
                <div key={l.n} className="flex gap-4">
                  <div className="shrink-0 select-none" aria-hidden="true">
                    <Text variant="mono-secondary">{String(l.n).padStart(digits)}</Text>
                  </div>
                  <div className="min-w-0 flex-1">
                    <Text variant="mono">{l.text || ' '}</Text>
                  </div>
                </div>
              ))
            )}
          </div>
        </LayerCard.Primary>
        <LayerCard.Secondary className="flex-wrap justify-between">
          <Text as="span" variant="secondary" size="sm">
            {logs.data ? `${logs.data.lines.length.toLocaleString()} lines · stdout and stderr` : ''}
            {filter && logs.data ? ` · ${lines.length.toLocaleString()} shown` : ''}
          </Text>
          <Text as="span" variant="secondary" size="sm">
            {logs.at ? `Updated ${relative(logs.at)}` : ''}
          </Text>
        </LayerCard.Secondary>
      </LayerCard>
    </div>
  );
}
