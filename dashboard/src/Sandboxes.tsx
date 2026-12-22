import { CubeIcon, MagnifyingGlassIcon, PlusIcon, XIcon } from '@phosphor-icons/react';
import { useEffect, useMemo, useState } from 'react';
import { Badge } from '@cloudflare/kumo/components/badge';
import { Button, LinkButton, RefreshButton } from '@cloudflare/kumo/components/button';
import { Grid } from '@cloudflare/kumo/components/grid';
import { InputGroup } from '@cloudflare/kumo/components/input-group';
import { InlineCopyText } from '@cloudflare/kumo/components/inline-copy-text';
import { LayerCard } from '@cloudflare/kumo/components/layer-card';
import { Link } from '@cloudflare/kumo/components/link';
import { Pagination } from '@cloudflare/kumo/components/pagination';
import { Table } from '@cloudflare/kumo/components/table';
import { Tabs } from '@cloudflare/kumo/components/tabs';
import { Text } from '@cloudflare/kumo/components/text';
import { ApiError, api, enc, isAbort, toApiError } from './api';
import { absolute, count, label, mib, relative, resources } from './format';
import { go, sandboxHref, useNow, usePoll } from './hooks';
import type { Diagnostics, Page, Sandbox } from './types';
import { Empty, ErrorNotice, Loading, StatePill, UsageMeter } from './ui';

const PAGE = 25;
const SEARCH_PAGE = 200;
const SEARCH_CAP = 2000;
const REFRESH = 10_000;
const BASE_STATES = ['running', 'stopped'];
const ALL = '__all';

function currentParams(): URLSearchParams {
  const hash = window.location.hash;
  const i = hash.indexOf('?');
  return new URLSearchParams(i < 0 ? '' : hash.slice(i + 1));
}

function setParams(patch: Record<string, string | null>, replace = false) {
  const next = currentParams();
  for (const [k, v] of Object.entries(patch)) {
    if (v === null || v === '') next.delete(k);
    else next.set(k, v);
  }
  const q = next.toString();
  go(`#/sandboxes${q ? `?${q}` : ''}`, replace);
}

function matches(b: Sandbox, q: string): boolean {
  const needle = q.toLowerCase();
  return [b.id, b.name, b.templateId].some((s) => s?.toLowerCase().includes(needle));
}

/** The list API filters by exact name only, so search loads up to SEARCH_CAP rows once and filters locally. */
function useSearchRows(enabled: boolean, state: string) {
  const [result, setResult] = useState<{ state: string; rows: Sandbox[]; capped: boolean; at: number } | null>(null);
  const [error, setError] = useState<ApiError | null>(null);
  const [tick, setTick] = useState(0);
  useEffect(() => {
    if (!enabled) return;
    const ctrl = new AbortController();
    let timer: number | undefined;
    const run = async () => {
      try {
        const rows: Sandbox[] = [];
        let total = 0;
        for (let offset = 0; offset < SEARCH_CAP; offset += SEARCH_PAGE) {
          const page = await api<Page<Sandbox>>(
            `/v1/sandboxes?paginated=true&limit=${SEARCH_PAGE}&offset=${offset}${state ? `&state=${enc(state)}` : ''}`,
            { signal: ctrl.signal },
          );
          rows.push(...page.rows);
          total = page.total;
          if (!page.has_more) break;
        }
        setResult({ state, rows, capped: total > SEARCH_CAP, at: Date.now() });
        setError(null);
      } catch (e) {
        if (isAbort(e)) return;
        setError(toApiError(e));
      }
      timer = window.setTimeout(() => {
        if (!document.hidden) setTick((t) => t + 1);
        else timer = window.setTimeout(() => setTick((t) => t + 1), REFRESH);
      }, REFRESH);
    };
    void run();
    return () => {
      ctrl.abort();
      window.clearTimeout(timer);
    };
  }, [enabled, state, tick]);
  return { result: enabled ? result : null, error: enabled ? error : null, reload: () => setTick((t) => t + 1) };
}

export function Sandboxes({
  params,
  diagnostics,
  onDiagnostics,
}: {
  params: URLSearchParams;
  diagnostics?: Diagnostics;
  onDiagnostics: () => void;
}) {
  const state = params.get('state') ?? '';
  const urlQ = params.get('q') ?? '';
  const page = Math.max(0, Number.parseInt(params.get('page') ?? '1', 10) - 1 || 0);
  const [draft, setDraft] = useState(urlQ);
  const q = draft.trim();
  useNow();

  // Follow back/forward navigation without clobbering what is being typed.
  const [seenQ, setSeenQ] = useState(urlQ);
  if (urlQ !== seenQ) {
    setSeenQ(urlQ);
    if (draft.trim() !== urlQ.trim()) setDraft(urlQ);
  }
  useEffect(() => {
    if (q === urlQ.trim()) return;
    const t = window.setTimeout(() => setParams({ q, page: null }, true), 300);
    return () => window.clearTimeout(t);
  }, [q, urlQ]);

  const listPath = q
    ? null
    : `/v1/sandboxes?paginated=true&limit=${PAGE}&offset=${page * PAGE}${state ? `&state=${enc(state)}` : ''}`;
  const list = usePoll<Page<Sandbox>>(listPath, REFRESH);
  const search = useSearchRows(Boolean(q), state);

  const found = useMemo(
    () => (q && search.result ? search.result.rows.filter((b) => (!state || b.state === state) && matches(b, q)) : []),
    [q, state, search.result],
  );
  const rows = q ? found.slice(page * PAGE, page * PAGE + PAGE) : (list.data?.rows ?? []);
  const total = q ? found.length : (list.data?.total ?? 0);
  const loading = q ? !search.result && !search.error : list.loading && !list.data;
  const error = q ? search.error : list.error;
  const refreshing = q ? false : list.loading && Boolean(list.data);
  const updated = q ? search.result?.at : list.at;
  const reload = () => {
    if (q) search.reload();
    else list.reload();
    onDiagnostics();
  };

  // Keep the page in range when rows disappear.
  useEffect(() => {
    if (!loading && !error && page > 0 && page * PAGE >= total) {
      setParams({ page: total > PAGE ? String(Math.ceil(total / PAGE)) : null }, true);
    }
  }, [loading, error, page, total]);

  const states = useMemo(() => {
    const counts = diagnostics?.states ?? {};
    const keys = new Set([...BASE_STATES, ...Object.keys(counts)]);
    if (state) keys.add(state);
    return [...keys].map((k) => ({ key: k, n: counts[k] ?? 0 }));
  }, [diagnostics, state]);
  const all = diagnostics?.reserved.sandboxes;
  const filtered = Boolean(q || state);

  return (
    <div className="flex min-w-0 flex-col gap-5">
      <header className="flex flex-wrap items-center justify-between gap-3">
        <div className="flex min-w-0 flex-col gap-1">
          <Text variant="heading" size="lg" as="h1">
            Sandboxes
          </Text>
          <Text variant="secondary">
            {all === undefined ? 'Inventory' : `${count(all)} ${all === 1 ? 'sandbox' : 'sandboxes'} on this server`}
          </Text>
        </div>
        <LinkButton variant="primary" href="#/new" icon={PlusIcon}>
          New sandbox
        </LinkButton>
      </header>

      {diagnostics && <Capacity d={diagnostics} />}

      <div className="flex flex-wrap items-center justify-between gap-3">
        <Tabs
          className="max-w-full"
          aria-label="Filter by state"
          value={state || ALL}
          onValueChange={(v) => setParams({ state: v === ALL ? null : v, page: null })}
          tabs={[
            { value: ALL, label: all === undefined ? 'All' : `All ${count(all)}` },
            ...states.map((s) => ({ value: s.key, label: `${label(s.key)} ${count(s.n)}` })),
          ]}
        />
        <div className="flex w-full min-w-0 items-center gap-2 sm:w-80">
          <InputGroup className="min-w-0 grow">
            <InputGroup.Addon>
              <MagnifyingGlassIcon aria-hidden="true" />
            </InputGroup.Addon>
            <InputGroup.Input
              type="search"
              aria-label="Search sandboxes"
              placeholder="Search name, ID or template"
              value={draft}
              onChange={(e) => setDraft(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Escape') setDraft('');
              }}
              spellCheck={false}
            />
            {draft && (
              <InputGroup.Addon align="end">
                <InputGroup.Button shape="square" aria-label="Clear search" icon={XIcon} onClick={() => setDraft('')} />
              </InputGroup.Addon>
            )}
          </InputGroup>
          <RefreshButton
            aria-label="Refresh"
            title={updated ? `Updated ${relative(updated)}` : 'Refresh'}
            loading={refreshing}
            onClick={reload}
          />
        </div>
      </div>

      {error && <ErrorNotice error={error} onRetry={reload} compact={rows.length > 0} />}
      {q && search.result?.capped && (
        <Text variant="secondary" size="sm">
          Search covers the {count(SEARCH_CAP)} newest sandboxes. Narrow by state to reach older ones.
        </Text>
      )}

      <div className="min-w-0" aria-busy={loading}>
        {loading ? (
          <Loading>Loading sandboxes</Loading>
        ) : rows.length === 0 && !error ? (
          filtered ? (
            <Empty icon={<MagnifyingGlassIcon size={48} aria-hidden="true" />} title="No sandboxes match">
              <Button size="sm" onClick={() => go('#/sandboxes')}>
                Clear filters
              </Button>
            </Empty>
          ) : (
            <Empty icon={<CubeIcon size={48} aria-hidden="true" />} title="No sandboxes yet">
              <Text variant="secondary">Create one here or through the API. It will appear in this list as it provisions.</Text>
              <LinkButton variant="primary" size="sm" href="#/new" icon={PlusIcon}>
                New sandbox
              </LinkButton>
            </Empty>
          )
        ) : rows.length > 0 ? (
          <LayerCard className="overflow-x-auto">
            <Table>
              <Table.Header>
                <Table.Row>
                  <Table.Head>Sandbox</Table.Head>
                  <Table.Head>State</Table.Head>
                  <Table.Head className="hidden xl:table-cell">Template</Table.Head>
                  <Table.Head className="hidden md:table-cell">Resources</Table.Head>
                  <Table.Head className="hidden xl:table-cell">Ports</Table.Head>
                  <Table.Head className="hidden md:table-cell">Created</Table.Head>
                  <Table.Head className="hidden xl:table-cell">Lifetime</Table.Head>
                </Table.Row>
              </Table.Header>
              <Table.Body>
                {rows.map((b) => (
                  <Row key={b.id} b={b} />
                ))}
              </Table.Body>
            </Table>
          </LayerCard>
        ) : null}
      </div>

      {total > PAGE && (
        <Pagination
          page={page + 1}
          perPage={PAGE}
          totalCount={total}
          setPage={(p) => setParams({ page: p <= 1 ? null : String(p) })}
          labels={{ previousPage: 'Previous', nextPage: 'Next' }}
        >
          <Pagination.Info>
            {() => `${count(page * PAGE + 1)}–${count(Math.min(total, page * PAGE + PAGE))} of ${count(total)}`}
          </Pagination.Info>
          <Pagination.Controls controls="simple" />
        </Pagination>
      )}
    </div>
  );
}

function Row({ b }: { b: Sandbox }) {
  const href = sandboxHref(b.id);
  const lifetime = b.expires_at
    ? `Expires ${relative(b.expires_at)}`
    : b.auto_stop_minutes
      ? `Stops after ${b.auto_stop_minutes} min idle`
      : b.type === 'persistent'
        ? 'Persistent'
        : 'No limit';
  return (
    <Table.Row
      onClick={(e) => {
        if ((e.target as HTMLElement).closest('a,button') || window.getSelection()?.toString()) return;
        go(href);
      }}
    >
      <Table.Cell>
        <div className="flex w-48 flex-col items-start gap-1 wrap-anywhere sm:w-72 xl:w-80">
          <Link href={href} variant="plain">
            {b.name || 'Unnamed'}
          </Link>
          <InlineCopyText as="code" labels={{ copyAction: 'Copy sandbox ID' }} title={b.id}>{b.id}</InlineCopyText>
          <div className="xl:hidden">
            <Text variant="secondary" size="xs">
              {b.templateId}
              <span className="md:hidden"> · {resources(b.cpu, b.ramMb, b.diskGb)}</span>
            </Text>
          </div>
        </div>
      </Table.Cell>
      <Table.Cell>
        <StatePill state={b.state} paused={b.memory_saved} />
      </Table.Cell>
      <Table.Cell className="hidden xl:table-cell">
        <div className="flex max-w-48 flex-col gap-1">
          <Text variant="mono" truncate title={b.templateId}>
            {b.templateId}
          </Text>
          <Text variant="secondary" size="xs">
            {label(b.type)}
          </Text>
        </div>
      </Table.Cell>
      <Table.Cell className="hidden whitespace-nowrap md:table-cell">
        <div className="flex flex-col gap-1">
          <Text>{b.cpu ? `${b.cpu} vCPU` : '—'}</Text>
          <Text variant="secondary" size="xs">
            {b.ramMb ? mib(b.ramMb) : ''}
            {b.diskGb ? ` · ${b.diskGb} GB` : ''}
          </Text>
        </div>
      </Table.Cell>
      <Table.Cell className="hidden xl:table-cell">
        {b.exposedPorts.length ? (
          <div className="flex flex-wrap items-center gap-1">
            {b.exposedPorts.slice(0, 3).map((p) => (
              <Badge key={p} variant="secondary">
                {p}
              </Badge>
            ))}
            {b.exposedPorts.length > 3 && (
              <Text variant="secondary" size="xs" as="span">
                +{b.exposedPorts.length - 3}
              </Text>
            )}
          </div>
        ) : (
          <Text variant="secondary">—</Text>
        )}
      </Table.Cell>
      <Table.Cell className="hidden whitespace-nowrap md:table-cell" title={absolute(b.createdAt)}>
        {relative(b.createdAt)}
      </Table.Cell>
      <Table.Cell className="hidden xl:table-cell">
        <Text variant="secondary">{lifetime}</Text>
      </Table.Cell>
    </Table.Row>
  );
}

function Capacity({ d }: { d: Diagnostics }) {
  const running = d.states.running ?? 0;
  const items = [
    { name: 'Sandboxes', used: d.reserved.sandboxes, max: d.limits.sandboxes, fmt: count },
    { name: 'CPU reserved', used: d.reserved.cpu, max: d.limits.cpu, fmt: (n: number) => `${count(n)} vCPU` },
    { name: 'Memory reserved', used: d.reserved.memory_mb, max: d.limits.memory_mb, fmt: mib },
  ];
  return (
    <LayerCard render={<section aria-label="Capacity" />} className="p-4">
      <Grid variant="2up" gap="sm" className="gap-5 xl:grid-cols-4">
        <UsageMeter
          label="Running"
          value={running}
          max={d.reserved.sandboxes}
          text={`${count(running)} of ${count(d.reserved.sandboxes)}`}
        />
        {items.map((i) => (
          <UsageMeter
            key={i.name}
            label={i.name}
            value={i.used}
            max={i.max}
            text={i.max > 0 ? `${i.fmt(i.used)} of ${i.fmt(i.max)}` : `${i.fmt(i.used)} · no limit`}
          />
        ))}
      </Grid>
    </LayerCard>
  );
}
