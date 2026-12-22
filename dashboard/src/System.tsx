import { ArrowsClockwiseIcon, DatabaseIcon, HardDrivesIcon, PulseIcon } from '@phosphor-icons/react';
import { useEffect, useState, type ReactNode } from 'react';
import { Badge } from '@cloudflare/kumo/components/badge';
import { Button } from '@cloudflare/kumo/components/button';
import { Grid } from '@cloudflare/kumo/components/grid';
import { LayerCard } from '@cloudflare/kumo/components/layer-card';
import { Link } from '@cloudflare/kumo/components/link';
import { Table } from '@cloudflare/kumo/components/table';
import { Text } from '@cloudflare/kumo/components/text';
import { ApiError, api, isAbort, toApiError } from './api';
import { absolute, bytes, count, label, mib, relative } from './format';
import { useNow, usePoll } from './hooks';
import type { Diagnostics, Region } from './types';
import { ErrorNotice, Loading, StatePill, UsageMeter } from './ui';

interface Probe {
  ms: number;
  at: number;
}

/** Times one diagnostics round trip through the dashboard proxy. */
function useLatency(tick: number) {
  const [probe, setProbe] = useState<Probe | null>(null);
  const [error, setError] = useState<ApiError | null>(null);
  useEffect(() => {
    const ctrl = new AbortController();
    const t0 = performance.now();
    api<Diagnostics>('/v1/diagnostics', { signal: ctrl.signal }).then(
      () => {
        setProbe({ ms: performance.now() - t0, at: Date.now() });
        setError(null);
      },
      (e: unknown) => {
        if (!isAbort(e)) setError(toApiError(e));
      },
    );
    return () => ctrl.abort();
  }, [tick]);
  return { probe, error };
}

export function System({ diag }: { diag: { data?: Diagnostics; error?: ApiError; at?: number; reload: () => void } }) {
  const [tick, setTick] = useState(0);
  const latency = useLatency(tick);
  const runtimes = usePoll<string[]>('/v1/runtimes');
  const regions = usePoll<Region[]>('/v1/regions');
  useNow(10_000);
  const d = diag.data;

  const refresh = () => {
    diag.reload();
    runtimes.reload();
    regions.reload();
    setTick((t) => t + 1);
  };

  const states = d ? Object.entries(d.states).sort((a, b) => b[1] - a[1]) : [];
  const limits = d
    ? [
        { k: 'Sandboxes', used: d.reserved.sandboxes, max: d.limits.sandboxes, f: count },
        { k: 'CPU reservations', used: d.reserved.cpu, max: d.limits.cpu, f: (n: number) => `${count(n)} vCPU` },
        { k: 'Memory reservations', used: d.reserved.memory_mb, max: d.limits.memory_mb, f: mib },
      ]
    : [];

  return (
    <div className="flex min-w-0 flex-col gap-5">
      <header className="flex flex-wrap items-center justify-between gap-3">
        <div className="flex min-w-0 flex-col gap-1">
          <Text variant="heading" size="lg" as="h1">
            System
          </Text>
          <Text variant="secondary">Connection, storage and capacity of this Sandport server.</Text>
        </div>
        <Button onClick={refresh} icon={ArrowsClockwiseIcon}>
          Run checks
        </Button>
      </header>

      {diag.error && <ErrorNotice error={diag.error} onRetry={refresh} />}

      <section aria-label="Health checks">
        <Grid variant="1-3up" gap="sm">
          <Check
            icon={<PulseIcon size={16} aria-hidden="true" />}
            name="Dashboard API"
            ok={!latency.error && latency.probe !== null}
            pending={!latency.probe && !latency.error}
            value={latency.error ? latency.error.message : latency.probe ? `${Math.round(latency.probe.ms)} ms round trip` : 'Checking'}
            detail={latency.probe ? `Checked ${relative(latency.probe.at)}` : ''}
          />
          <Check
            icon={<HardDrivesIcon size={16} aria-hidden="true" />}
            name="Backend"
            ok={Boolean(d) && !diag.error}
            pending={!d && !diag.error}
            value={d ? d.backend : diag.error ? 'Unknown' : 'Checking'}
            detail={runtimes.data ? `Runtimes: ${runtimes.data.join(', ')}` : ''}
          />
          <Check
            icon={<DatabaseIcon size={16} aria-hidden="true" />}
            name="Database"
            ok={Boolean(d) && !diag.error}
            pending={!d && !diag.error}
            value={d ? databaseName(d.database) : diag.error ? 'Unknown' : 'Checking'}
            detail={diag.at ? `Reported ${relative(diag.at)}` : ''}
          />
        </Grid>
      </section>

      {!d && !diag.error && <Loading>Loading diagnostics</Loading>}

      {d && (
        <Grid variant="2up" gap="sm" className="items-start gap-5 xl:grid-cols-3">
          <LayerCard render={<section />}>
            <LayerCard.Secondary>
              <Text variant="heading" as="h2">
                Capacity
              </Text>
            </LayerCard.Secondary>
            <LayerCard.Primary className="gap-5">
              {limits.map((l) => (
                <UsageMeter
                  key={l.k}
                  label={l.k}
                  value={l.used}
                  max={l.max}
                  text={l.max > 0 ? `${l.f(l.used)} / ${l.f(l.max)}` : `${l.f(l.used)} · no limit`}
                />
              ))}
              <Text variant="secondary" size="sm">
                Reservations count stopped sandboxes too, because they can be started again.
              </Text>
              <dl className="flex flex-col gap-4">
                <div className="flex flex-col gap-1">
                  <Text variant="secondary" size="sm" as="dt">
                    Disk quota per sandbox
                  </Text>
                  <Text as="dd">{d.limits.disk_gb ? `${d.limits.disk_gb} GB` : 'Not enforced'}</Text>
                </div>
                <div className="flex flex-col gap-1">
                  <Text variant="secondary" size="sm" as="dt">
                    Volume quota
                  </Text>
                  <Text as="dd">{d.limits.volume_bytes ? bytes(d.limits.volume_bytes) : 'No limit'}</Text>
                </div>
              </dl>
            </LayerCard.Primary>
          </LayerCard>

          <LayerCard render={<section />}>
            <LayerCard.Secondary>
              <Text variant="heading" as="h2">
                Sandbox states
              </Text>
            </LayerCard.Secondary>
            {states.length === 0 ? (
              <LayerCard.Primary>
                <Text variant="secondary">No sandboxes.</Text>
              </LayerCard.Primary>
            ) : (
              <LayerCard.Primary className="overflow-x-auto p-0">
                <Table>
                  <Table.Header>
                    <Table.Row>
                      <Table.Head>State</Table.Head>
                      <Table.Head>Count</Table.Head>
                    </Table.Row>
                  </Table.Header>
                  <Table.Body>
                    {states.map(([s, n]) => (
                      <Table.Row key={s}>
                        <Table.Cell>
                          <Link href={`#/sandboxes?state=${encodeURIComponent(s)}`}>
                            <StatePill state={s} />
                          </Link>
                        </Table.Cell>
                        <Table.Cell>{count(n)}</Table.Cell>
                      </Table.Row>
                    ))}
                  </Table.Body>
                </Table>
              </LayerCard.Primary>
            )}
          </LayerCard>

          <LayerCard render={<section />}>
            <LayerCard.Secondary>
              <Text variant="heading" as="h2">
                Regions
              </Text>
            </LayerCard.Secondary>
            <LayerCard.Primary>
              {regions.error ? (
                <ErrorNotice error={regions.error} compact />
              ) : (
                <dl className="flex flex-col gap-4">
                  {(regions.data ?? []).map((r) => (
                    <div className="flex min-w-0 flex-col gap-1 wrap-anywhere" key={r.region}>
                      <Text variant="secondary" size="sm" as="dt">
                        {r.label}
                      </Text>
                      <Text variant="mono" as="dd">
                        {r.api_url}
                      </Text>
                      <Text variant="secondary" size="xs" as="dd">
                        {r.gpuAvailable ? 'GPU available' : 'No GPU'}
                      </Text>
                    </div>
                  ))}
                </dl>
              )}
            </LayerCard.Primary>
          </LayerCard>
        </Grid>
      )}
      {diag.at && (
        <Text variant="secondary" size="sm">
          Diagnostics refresh every 15 seconds. Last report {absolute(diag.at)}.
        </Text>
      )}
    </div>
  );
}

function databaseName(name: string) {
  if (name === 'sqlite') return 'SQLite';
  if (name === 'postgres') return 'PostgreSQL';
  return label(name);
}

function Check({
  icon,
  name,
  ok,
  pending,
  value,
  detail,
}: {
  icon: ReactNode;
  name: string;
  ok: boolean;
  pending: boolean;
  value: string;
  detail: string;
}) {
  return (
    <LayerCard>
      <LayerCard.Secondary className="justify-between">
        <span className="flex items-center gap-2">
          {icon}
          {name}
        </span>
        <Badge appearance="dot" variant={pending ? 'neutral' : ok ? 'success' : 'error'}>
          {pending ? 'Checking' : ok ? 'OK' : 'Failing'}
        </Badge>
      </LayerCard.Secondary>
      <LayerCard.Primary className="grow wrap-anywhere">
        <Text bold>{value}</Text>
        {detail && (
          <Text variant="secondary" size="sm">
            {detail}
          </Text>
        )}
      </LayerCard.Primary>
    </LayerCard>
  );
}
