import { ArrowLeftIcon, MagnifyingGlassIcon } from '@phosphor-icons/react';
import { lazy, Suspense, type ReactNode } from 'react';
import { Badge } from '@cloudflare/kumo/components/badge';
import { LinkButton } from '@cloudflare/kumo/components/button';
import { Grid, GridItem } from '@cloudflare/kumo/components/grid';
import { InlineCopyText } from '@cloudflare/kumo/components/inline-copy-text';
import { LayerCard } from '@cloudflare/kumo/components/layer-card';
import { Table } from '@cloudflare/kumo/components/table';
import { Tabs } from '@cloudflare/kumo/components/tabs';
import { Text } from '@cloudflare/kumo/components/text';
import { enc } from './api';
import { LifecycleActions, SettingsForm } from './actions';
import { Files } from './Files';
import { absolute, bytes, count, duration, label, mib, relative } from './format';
import { sandboxHref, useNow, usePoll, type Tab } from './hooks';
import { Logs } from './Logs';
import { Processes } from './Processes';
import type { Metrics, Sandbox } from './types';
import { Empty, ErrorNotice, Loading, Notice, StatePill, UsageMeter } from './ui';

const Terminal = lazy(() => import('./Terminal').then((m) => ({ default: m.Terminal })));
const UsageChart = lazy(() => import('./UsageChart'));
const TABS: Tab[] = ['overview', 'logs', 'processes', 'files', 'terminal'];

export function SandboxDetail({
  dark,
  id,
  tab,
  params,
  onChanged,
}: {
  dark: boolean;
  id: string;
  tab: Tab;
  params: URLSearchParams;
  onChanged: () => void;
}) {
  const sb = usePoll<Sandbox>(`/v1/sandboxes/${enc(id)}`, 5000);
  // A 404 on refresh means it was deleted elsewhere; drop the stale copy.
  const b = sb.error?.status === 404 ? undefined : sb.data;
  useNow();

  const refresh = () => {
    sb.reload();
    onChanged();
  };

  const back = (
    <div>
      <LinkButton size="sm" href="#/sandboxes" icon={ArrowLeftIcon}>
        Sandboxes
      </LinkButton>
    </div>
  );

  if (!b) {
    return (
      <div className="flex min-w-0 flex-col gap-5">
        {back}
        {sb.error ? (
          sb.error.status === 404 ? (
            <Empty icon={<MagnifyingGlassIcon size={48} aria-hidden="true" />} title="Sandbox not found">
              <div className="wrap-anywhere">
                <Text variant="secondary">
                  <Text variant="mono-secondary" as="code">
                    {id}
                  </Text>{' '}
                  does not exist. It may have been deleted or expired.
                </Text>
              </div>
              <LinkButton variant="secondary" size="sm" href="#/sandboxes">
                Back to sandboxes
              </LinkButton>
            </Empty>
          ) : (
            <ErrorNotice error={sb.error} onRetry={sb.reload} />
          )
        ) : (
          <Loading>Loading sandbox</Loading>
        )}
      </div>
    );
  }

  return (
    <div className="flex min-w-0 flex-col gap-5">
      {back}
      <header className="flex flex-wrap items-start justify-between gap-3">
        <div className="flex min-w-0 flex-col gap-2">
          <div className="flex min-w-0 flex-wrap items-center gap-2 wrap-anywhere">
            <Text variant="heading" size="lg" as="h1" title={b.name || b.id}>
              {b.name || 'Unnamed sandbox'}
            </Text>
            <StatePill state={b.state} paused={b.memory_saved} />
          </div>
          <div className="flex min-w-0 flex-wrap items-center gap-2">
            <InlineCopyText as="code" labels={{ copyAction: 'Copy sandbox ID' }} title={b.id}>{b.id}</InlineCopyText>
            <Text variant="secondary" size="sm" as="span">
              {b.runtime} · <span title={absolute(b.createdAt)}>created {relative(b.createdAt)}</span>
            </Text>
          </div>
        </div>
        <LifecycleActions b={b} onDone={refresh} />
      </header>

      {sb.error && <ErrorNotice error={sb.error} onRetry={sb.reload} compact />}
      {b.volume_mount_failures.length > 0 && (
        <Notice tone="warn">
          {b.volume_mount_failures.length === 1 ? 'A volume mount failed' : `${b.volume_mount_failures.length} volume mounts failed`}{' '}
          during creation. See Storage below.
        </Notice>
      )}

      <Tabs
        className="max-w-full self-start"
        aria-label="Sandbox sections"
        value={tab}
        tabs={TABS.map((key) => ({
          value: key,
          label: label(key),
          nativeButton: false,
          render: <a href={sandboxHref(b.id, key)} />,
        }))}
      />

      <div role="tabpanel" aria-label={label(tab)} className="flex min-w-0 flex-col gap-5">
        {tab === 'overview' && <Overview b={b} dark={dark} onSaved={refresh} />}
        {tab === 'logs' && <Logs b={b} />}
        {tab === 'processes' && <Processes b={b} />}
        {tab === 'files' && <Files b={b} path={params.get('path')} />}
        {tab === 'terminal' && (
          <Suspense fallback={<Loading>Loading terminal</Loading>}>
            <Terminal b={b} />
          </Suspense>
        )}
      </div>
    </div>
  );
}

function Overview({ b, dark, onSaved }: { b: Sandbox; dark: boolean; onSaved: () => void }) {
  const metadata = Object.entries(b.metadata).filter(([k]) => k !== 'exposures');
  return (
    <Grid variant="1-3up" gap="sm" className="items-start gap-5">
      <GridItem className="flex min-w-0 flex-col gap-5 lg:col-span-2">
        <Usage b={b} dark={dark} />
        <LayerCard render={<section />}>
          <LayerCard.Secondary>
            <Text variant="heading" as="h2">
              Configuration
            </Text>
          </LayerCard.Secondary>
          <LayerCard.Primary>
            <dl className="grid grid-cols-1 gap-4 sm:grid-cols-2">
              <Prop k="Template" mono>
                {b.templateId}
              </Prop>
              <Prop k="Type">{label(b.type)}</Prop>
              <Prop k="Runtime">{b.runtime}</Prop>
              <Prop k="Region">{b.region}</Prop>
              <Prop k="CPU">{b.cpu ? `${b.cpu} vCPU` : 'Host limit'}</Prop>
              <Prop k="Memory">{b.ramMb ? mib(b.ramMb) : 'Host limit'}</Prop>
              <Prop k="Disk">{b.diskGb ? `${b.diskGb} GB` : 'Not reserved'}</Prop>
              <Prop k="Auto-stop">{b.auto_stop_minutes ? `After ${b.auto_stop_minutes} min idle` : 'Off'}</Prop>
              <Prop k="Auto-resume">{b.autoResume ? 'On' : 'Off'}</Prop>
              <Prop k="Expires">
                {b.expires_at ? <span title={absolute(b.expires_at)}>{relative(b.expires_at)}</span> : 'Never'}
              </Prop>
              <Prop k="Created">{absolute(b.createdAt)}</Prop>
              <Prop k="Last started">{b.startedAt ? absolute(b.startedAt) : '—'}</Prop>
            </dl>
          </LayerCard.Primary>
        </LayerCard>

        <LayerCard render={<section />}>
          <LayerCard.Secondary>
            <Text variant="heading" as="h2">
              Network and storage
            </Text>
          </LayerCard.Secondary>
          <LayerCard.Primary className="gap-4">
            <Text bold as="h3">
              Exposed ports
            </Text>
            {b.exposedPorts.length ? (
              <ul className="flex flex-col gap-2">
                {b.exposedPorts.map((p) => (
                  <li key={p} className="flex flex-wrap items-center gap-2">
                    <Badge variant="secondary">{p}</Badge>
                    <Text variant="secondary" as="span">
                      Private preview, token required
                    </Text>
                  </li>
                ))}
              </ul>
            ) : (
              <Text variant="secondary">No ports are exposed.</Text>
            )}
            <Text bold as="h3">
              Volume mounts
            </Text>
            {b.volume_mounts.length || b.volume_mount_failures.length ? (
              <LayerCard className="overflow-x-auto">
                <Table>
                  <Table.Header>
                    <Table.Row>
                      <Table.Head>Volume</Table.Head>
                      <Table.Head>Path</Table.Head>
                      <Table.Head className="hidden md:table-cell">Access</Table.Head>
                      <Table.Head>State</Table.Head>
                    </Table.Row>
                  </Table.Header>
                  <Table.Body>
                    {[...b.volume_mounts, ...b.volume_mount_failures].map((m, i) => (
                      <Table.Row key={`${m.volume_name}-${m.mount_path}-${i}`}>
                        <Table.Cell className="wrap-anywhere">
                          <Text variant="mono">{m.volume_name}</Text>
                        </Table.Cell>
                        <Table.Cell className="wrap-anywhere">
                          <Text variant="mono">{m.mount_path}</Text>
                          {m.subdir && m.subdir !== '/' && (
                            <Text variant="secondary" size="xs">
                              subdir {m.subdir}
                            </Text>
                          )}
                        </Table.Cell>
                        <Table.Cell className="hidden md:table-cell">
                          <Text>{m.read_only ? 'Read-only' : 'Read-write'}</Text>
                          {m.share === 'node' && (
                            <Text variant="secondary" size="xs">
                              Shared
                            </Text>
                          )}
                        </Table.Cell>
                        <Table.Cell>
                          <div className="flex flex-col items-start gap-1">
                            <StatePill state={m.state} />
                            {m.code && <Text variant="mono-secondary">{m.code}</Text>}
                          </div>
                        </Table.Cell>
                      </Table.Row>
                    ))}
                  </Table.Body>
                </Table>
              </LayerCard>
            ) : (
              <Text variant="secondary">No volumes are mounted. Files live in the container and /workspace.</Text>
            )}
          </LayerCard.Primary>
        </LayerCard>

        {metadata.length > 0 && (
          <LayerCard render={<section />}>
            <LayerCard.Secondary>
              <Text variant="heading" as="h2">
                Metadata
              </Text>
            </LayerCard.Secondary>
            <LayerCard.Primary>
              <dl className="flex flex-col gap-4">
                {metadata.map(([k, v]) => (
                  <Prop key={k} k={k} mono>
                    {typeof v === 'string' ? v : JSON.stringify(v)}
                  </Prop>
                ))}
              </dl>
            </LayerCard.Primary>
          </LayerCard>
        )}
      </GridItem>
      <GridItem className="min-w-0">
        <LayerCard render={<aside />}>
          <LayerCard.Secondary>
            <Text variant="heading" as="h2">
              Settings
            </Text>
          </LayerCard.Secondary>
          <LayerCard.Primary>
            {b.state === 'deleting' ? (
              <Text variant="secondary">This sandbox is being deleted.</Text>
            ) : (
              <SettingsForm b={b} onSaved={onSaved} />
            )}
          </LayerCard.Primary>
        </LayerCard>
      </GridItem>
    </Grid>
  );
}

function Prop({ k, mono = false, children }: { k: string; mono?: boolean; children: ReactNode }) {
  return (
    <div className="flex min-w-0 flex-col gap-1 wrap-anywhere">
      <Text variant="secondary" size="sm" as="dt">
        {k}
      </Text>
      <Text variant={mono ? 'mono' : 'body'} as="dd">
        {children}
      </Text>
    </div>
  );
}

function Usage({ b, dark }: { b: Sandbox; dark: boolean }) {
  const running = b.state === 'running';
  const m = usePoll<Metrics>(`/v1/sandboxes/${enc(b.id)}/metrics`, running ? 5000 : 0);
  const d = m.data;
  const history = (name: 'CPU' | 'Memory', value: number | null | undefined) => {
    if (!running || !d || value == null) return null;
    return (
      <Suspense fallback={<Loading>Loading chart</Loading>}>
        <UsageChart key={d.started_at} name={name} timestamp={Date.parse(d.ts)} value={value} dark={dark} />
      </Suspense>
    );
  };
  const cores = d?.cpu_count || b.cpu;
  const memLimit = d?.mem_limit_mb ?? (d?.mem_total_mb || b.ramMb);
  const diskGb = d?.disk_total_gb || b.diskGb;

  return (
    <LayerCard render={<section />}>
      <LayerCard.Secondary className="flex-wrap justify-between">
        <Text variant="heading" as="h2">
          Usage
        </Text>
        <Text variant="secondary" size="sm" as="span">
          {running ? (d ? 'Live · every 5 s' : 'Connecting') : `${label(b.state)} · live usage needs a running sandbox`}
        </Text>
      </LayerCard.Secondary>
      <LayerCard.Primary className="gap-4">
        {m.error && m.error.status !== 501 && <ErrorNotice error={m.error} compact onRetry={m.reload} />}
        <Grid variant="2up" gap="sm" className="gap-5">
          <UsageCell
            name="CPU"
            chart={history('CPU', d?.cpu_pct)}
            used={d?.cpu_pct ?? null}
            max={cores * 100}
            value={d?.cpu_pct != null ? `${count(d.cpu_pct)}%` : '—'}
            detail={cores ? `of ${cores * 100}% (${cores} vCPU)` : 'No CPU reservation'}
          />
          <UsageCell
            name="Memory"
            chart={history('Memory', d?.mem_used_mb)}
            used={d?.mem_used_mb ?? null}
            max={memLimit}
            value={d?.mem_used_mb != null ? mib(d.mem_used_mb) : '—'}
            detail={memLimit ? `of ${mib(memLimit)}` : 'No memory limit'}
          />
          <UsageCell
            name="Writable layer"
            used={d?.disk_used_mb ?? null}
            max={(diskGb * 1e9) / 1048576}
            value={d?.disk_used_mb != null ? bytes(d.disk_used_mb * 1048576) : '—'}
            detail={diskGb ? `of ${diskGb} GB` : 'No disk quota'}
          />
          <UsageCell
            name="Activity"
            used={null}
            max={0}
            value={d?.last_activity_at ? relative(d.last_activity_at) : '—'}
            detail={d ? `Age ${duration(d.age_seconds)}${d.started_at ? ` · up since ${relative(d.started_at)}` : ''}` : ''}
          />
        </Grid>
      </LayerCard.Primary>
    </LayerCard>
  );
}

function UsageCell({ name, used, max, value, detail, chart }: { chart?: ReactNode; name: string; used: number | null; max: number; value: string; detail: string }) {
  return (
    <GridItem className="flex min-w-0 flex-col gap-2">
      <UsageMeter label={name} value={used} max={max} text={value} />
      <Text variant="secondary" size="xs">
        {detail}
      </Text>
      {chart}
    </GridItem>
  );
}
