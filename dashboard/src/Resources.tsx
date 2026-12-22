import { Fragment, useCallback, useEffect, useState, type FormEvent, type ReactNode } from 'react';
import {
  ArrowLeftIcon,
  ArrowsClockwiseIcon,
  ClockCounterClockwiseIcon,
  FileIcon,
  FileTextIcon,
  FolderIcon,
  FolderOpenIcon,
  GaugeIcon,
  HardDriveIcon,
  LinkIcon,
  LockIcon,
  PackageIcon,
  PencilSimpleIcon,
  PlusIcon,
  ShareNetworkIcon,
  XIcon,
  type Icon,
} from '@phosphor-icons/react';
import { Badge } from '@cloudflare/kumo/components/badge';
import { Breadcrumbs } from '@cloudflare/kumo/components/breadcrumbs';
import { Button } from '@cloudflare/kumo/components/button';
import { Grid, GridItem } from '@cloudflare/kumo/components/grid';
import { Input } from '@cloudflare/kumo/components/input';
import { InlineCopyText } from '@cloudflare/kumo/components/inline-copy-text';
import { LayerCard } from '@cloudflare/kumo/components/layer-card';
import { Pagination } from '@cloudflare/kumo/components/pagination';
import { Radio } from '@cloudflare/kumo/components/radio';
import { Table } from '@cloudflare/kumo/components/table';
import { Tabs } from '@cloudflare/kumo/components/tabs';
import { Text } from '@cloudflare/kumo/components/text';
import { ApiError, api, enc, isAbort, json, raw, toApiError } from './api';
import { Confirm } from './Confirm';
import { FileEditor, type FileRead } from './FileEditor';
import { absolute, bytes, count, mib, relative } from './format';
import { usePoll } from './hooks';
import type { Mount, Page, Sandbox, Template } from './types';
import { Empty, ErrorNotice, Loading, Notice, StatePill } from './ui';

export interface ResourcesProps {
  section: 'templates' | 'volumes';
  backend: string;
  onSandbox: (id: string) => void;
}

// Shapes follow src/templates.rs, src/volumes.rs, src/volumes/history.rs and src/mounts.rs.
type TemplateInfo = Template & { entrypoint?: string; build_logs?: string; source_template_id?: string };

type VolumeType = 'block' | 'sharedfs';
interface VolumeRow {
  id: string;
  name: string;
  type: VolumeType;
}
interface VolumeInfo extends VolumeRow {
  size_limit_bytes: number;
  logical_bytes: number | null;
  file_count: number | null;
  head_commit_id: string | null;
  last_commit_at: string | null;
  updated_at: string;
  created_at: string;
  usage: { free_bytes: number | null; scan: { too_large: boolean } };
  history_limit: number;
}
type VolumeMount = Mount & { sandbox_id?: string };
interface FileEntry {
  path: string;
  type: 'file' | 'dir' | 'symlink' | 'other';
  size: number;
  mode: number;
  mtime: number;
}
interface Listing {
  entries: FileEntry[];
  next_cursor: string | null;
}
interface FolderUsage {
  bytes: number;
  files: number;
  dirs: number;
  complete: boolean;
}
interface Commit {
  id: string;
  seq: number;
  kind: string;
  created_at: string;
  logical_bytes: number;
  file_count: number;
  stats?: { changed_paths: number; deleted_paths: number };
}
interface CommitPage {
  commits: Commit[];
  next_cursor: string | null;
}
type VolumeList =
  | { mode: 'listed'; page: Page<VolumeRow> }
  | { mode: 'derived'; rows: { name: string; sandboxes: number }[]; scanned: number; total: number }
  | { mode: 'unsupported' };

const PAGE = 50;
const FILE_PAGE = 200;
const COMMIT_PAGE = 20;
const SANDBOX_SCAN = { pages: 5, size: 200 };
const PREVIEW_BYTES = 64 * 1024;
const LOG_CHARS = 100_000;
const VOLUME_BACKENDS = new Set(['docker', 'gvisor', 'kata', 'podman']);
const NAME_RE = /^[A-Za-z0-9][A-Za-z0-9._-]{0,62}$/;
const COMMIT_KINDS: Record<string, string> = { init: 'Created', api: 'API write', restore: 'Restore' };

export function Resources({ section, backend, onSandbox }: ResourcesProps) {
  return section === 'templates' ? <Templates backend={backend} /> : <Volumes backend={backend} onSandbox={onSandbox} />;
}

/* ---------- helpers ---------- */

function qs(params: Record<string, string | number | null | undefined>): string {
  const p = new URLSearchParams();
  for (const [k, v] of Object.entries(params)) if (v !== undefined && v !== null && v !== '') p.set(k, String(v));
  return p.toString();
}

const vpath = (name: string) => `/v1/volumes/${enc(name)}`;
const validName = (name: string) => NAME_RE.test(name) && name !== 'limits';
const baseName = (path: string) => path.slice(path.lastIndexOf('/') + 1) || '/';
const maybeBytes = (n: number | null | undefined) => (n === null || n === undefined ? '—' : bytes(n));

function shortId(id: string | null | undefined): string {
  if (!id) return '—';
  const cut = id.indexOf('_') + 1;
  return id.length - cut > 10 ? `${id.slice(0, cut + 8)}…` : id;
}

function When({ at }: { at: string | number | null | undefined }) {
  if (at === null || at === undefined || at === '') return <>—</>;
  return <time title={absolute(at)}>{relative(at)}</time>;
}

/* Cursor pagination on top of usePoll: the first page reloads, later pages append. */
function useCursorPages<P, R>(
  path: string,
  first: { data?: P; reload: () => void },
  pick: (page: P) => { rows: R[]; next: string | null },
  cursorParam: string,
) {
  const [extra, setExtra] = useState<{ rows: R[]; next: string | null } | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<ApiError | null>(null);
  const head = first.data ? pick(first.data) : null;
  const rows = [...(head?.rows ?? []), ...(extra?.rows ?? [])];
  const next = extra ? extra.next : (head?.next ?? null);
  const more = async () => {
    if (!next) return;
    setBusy(true);
    setError(null);
    try {
      const page = pick(await api<P>(`${path}&${qs({ [cursorParam]: next })}`));
      setExtra((e) => ({ rows: [...(e?.rows ?? []), ...page.rows], next: page.next }));
    } catch (e) {
      setError(toApiError(e));
    } finally {
      setBusy(false);
    }
  };
  const reload = () => {
    setExtra(null);
    first.reload();
  };
  return { rows, next, more, busy, error, reload };
}

/* ---------- shared bits ---------- */

function Header({ title, summary, children }: { title: string; summary: ReactNode; children?: ReactNode }) {
  return (
    <header className="flex flex-wrap items-start justify-between gap-4">
      <div className="flex min-w-0 flex-col gap-1">
        <Text variant="heading" size="lg" as="h1">
          {title}
        </Text>
        <Text variant="secondary">{summary}</Text>
      </div>
      {children && <div className="flex flex-wrap items-center gap-2">{children}</div>}
    </header>
  );
}

function Refresh({ onClick, loading, compact }: { onClick: () => void; loading: boolean; compact?: boolean }) {
  return (
    <Button size={compact ? 'sm' : 'base'} icon={ArrowsClockwiseIcon} loading={loading} onClick={onClick}>
      Refresh
    </Button>
  );
}

/* List and detail side by side on large screens, one at a time below that. */
function Split({ open, list, children }: { open: boolean; list: ReactNode; children: ReactNode }) {
  return (
    <Grid variant="1-3up" gap="sm" className="items-start">
      <GridItem className={`${open ? 'hidden lg:flex' : 'flex'} min-w-0 flex-col gap-3`}>{list}</GridItem>
      <GridItem className={`${open ? '' : 'hidden lg:block'} min-w-0 lg:col-span-2`}>{children}</GridItem>
    </Grid>
  );
}

interface PickerRow {
  key: string;
  value: string;
  name: string;
  detail?: ReactNode;
  badge?: ReactNode;
}

function Picker({ heading, badgeHeading, rows, selected, busy, onSelect }: { heading: string; badgeHeading?: string; rows: PickerRow[]; selected: string | null; busy: boolean; onSelect: (value: string) => void }) {
  return (
    <LayerCard>
      <Table layout="fixed" aria-busy={busy}>
        <Table.Header variant="compact">
          <Table.Row>
            <Table.Head>{heading}</Table.Head>
            {badgeHeading && <Table.Head className="w-28">{badgeHeading}</Table.Head>}
          </Table.Row>
        </Table.Header>
        <Table.Body>
          {rows.map((r) => (
            // The name button has no handler of its own: its click bubbles to the row.
            <Table.Row key={r.key} variant={selected === r.value ? 'selected' : 'default'} onClick={() => onSelect(r.value)}>
              <Table.Cell>
                <div className="flex min-w-0 flex-col items-start">
                  <Button variant="ghost" size="sm" className="max-w-full" aria-current={selected === r.value || undefined}>
                    <span className="truncate">{r.name}</span>
                  </Button>
                  {r.detail}
                </div>
              </Table.Cell>
              {badgeHeading && <Table.Cell>{r.badge}</Table.Cell>}
            </Table.Row>
          ))}
        </Table.Body>
      </Table>
    </LayerCard>
  );
}

function DetailHead({ title, badge, onBack, backLabel, children }: { title: string; badge?: ReactNode; onBack: () => void; backLabel: string; children?: ReactNode }) {
  return (
    <div className="flex flex-wrap items-center justify-between gap-3">
      <Button variant="ghost" size="sm" className="lg:hidden" icon={ArrowLeftIcon} onClick={onBack}>
        {backLabel}
      </Button>
      <div className="order-last flex w-full min-w-0 items-center gap-2 lg:order-none lg:w-auto lg:flex-1">
        <Text variant="heading" as="h2" truncate>
          {title}
        </Text>
        {badge}
      </div>
      {children && <div className="flex flex-wrap items-center gap-2">{children}</div>}
    </div>
  );
}

function Stats({ children }: { children: ReactNode }) {
  return (
    <LayerCard render={<dl />} className="grid grid-cols-2 gap-4 p-4 xl:grid-cols-4">
      {children}
    </LayerCard>
  );
}

function Stat({ label, wide, children }: { label: string; wide?: boolean; children: ReactNode }) {
  return (
    <div className={`flex min-w-0 flex-col gap-1 wrap-anywhere ${wide ? 'col-span-2' : ''}`}>
      <Text variant="secondary" size="sm" as="dt">
        {label}
      </Text>
      <Text as="dd">{children}</Text>
    </div>
  );
}

function Mono({ children }: { children: ReactNode }) {
  return (
    <Text variant="mono" as="code">{children}</Text>
  );
}

function Hint({ children }: { children: ReactNode }) {
  return (
    <Text variant="secondary" size="sm">
      {children}
    </Text>
  );
}

function SectionHead({ hint, children }: { hint: ReactNode; children: ReactNode }) {
  return (
    <div className="flex flex-wrap items-center justify-between gap-2">
      <Hint>{hint}</Hint>
      <div className="flex flex-wrap items-center gap-2">{children}</div>
    </div>
  );
}

function Output({ children }: { children: string }) {
  return (
    <LayerCard tabIndex={0} className="max-h-96 overflow-auto p-4 whitespace-pre-wrap wrap-anywhere">
      <Text variant="mono" as="code">{children}</Text>
    </LayerCard>
  );
}

const PAGER_LABELS = { navigation: 'Pages' };

function Pager({ offset, shown, total, hasMore, onPage }: { offset: number; shown: number; total?: number; hasMore: boolean; onPage: (offset: number) => void }) {
  if (offset === 0 && !hasMore) return null;
  return (
    <Pagination page={offset / PAGE + 1} perPage={PAGE} totalCount={total} hasNextPage={hasMore} setPage={(page) => onPage((page - 1) * PAGE)} labels={PAGER_LABELS}>
      <Pagination.Info>
        {() => (
          <>
            {shown ? `${offset + 1}–${offset + shown}` : '0'}
            {total !== undefined && ` of ${count(total)}`}
          </>
        )}
      </Pagination.Info>
      <Pagination.Controls controls="simple" />
    </Pagination>
  );
}

function MoreButton({ next, busy, onClick, label }: { next: string | null; busy: boolean; onClick: () => void; label: string }) {
  if (!next) return null;
  return (
    <Button size="sm" className="self-center" loading={busy} onClick={onClick}>
      {label}
    </Button>
  );
}

function TypeTag({ type }: { type: VolumeType }) {
  return <Badge variant="secondary">{type === 'block' ? 'Block' : 'Shared'}</Badge>;
}

/* ---------- templates ---------- */

function Templates({ backend }: { backend: string }) {
  const [offset, setOffset] = useState(0);
  const [selected, setSelected] = useState<string | null>(null);
  const list = usePoll<TemplateInfo[]>(`/v1/templates?${qs({ limit: PAGE, offset })}`);
  const rows = list.data ?? [];

  return (
    <section className="flex min-w-0 flex-col gap-5" aria-label="Templates">
      <Header
        title="Templates"
        summary={backend === 'local' ? 'The local backend serves only its configured template.' : 'Images that new sandboxes start from, newest first.'}
      >
        <Refresh onClick={list.reload} loading={list.loading} />
      </Header>
      <Split
        open={selected !== null}
        list={
          <>
            {list.error && <ErrorNotice error={list.error} onRetry={list.reload} compact />}
            {list.loading && !list.data && <Loading>Loading templates</Loading>}
            {list.data && rows.length === 0 && <Empty icon={<PackageIcon size={20} />} title="No templates on this server" />}
            {rows.length > 0 && (
              <Picker
                heading="Template"
                badgeHeading="State"
                rows={rows.map((t) => ({
                  key: t.id,
                  value: t.id,
                  name: t.name || t.id,
                  detail: t.id !== t.name && <Text variant="mono-secondary">{shortId(t.id)}</Text>,
                  badge: <StatePill state={t.state} />,
                }))}
                selected={selected}
                busy={list.loading}
                onSelect={setSelected}
              />
            )}
            <Pager offset={offset} shown={rows.length} hasMore={rows.length === PAGE} onPage={setOffset} />
          </>
        }
      >
        {selected ? (
          <TemplateDetail key={selected} id={selected} onBack={() => setSelected(null)} onOpen={setSelected} />
        ) : (
          <Empty icon={<PackageIcon size={20} />} title="Select a template">
            <Text variant="secondary">See its default resources, source and build log.</Text>
          </Empty>
        )}
      </Split>
    </section>
  );
}

function TemplateDetail({ id, onBack, onOpen }: { id: string; onBack: () => void; onOpen: (id: string) => void }) {
  const [building, setBuilding] = useState(false);
  const detail = usePoll<TemplateInfo>(`/v1/templates/${enc(id)}`, building ? 3000 : 0);
  const t = detail.data;
  const nowBuilding = t?.state === 'building';
  if (t && nowBuilding !== building) setBuilding(nowBuilding);

  const logs = t?.build_logs ?? '';
  const clipped = logs.length > LOG_CHARS;
  const cpu = t?.default_cpu;

  return (
    <article className="flex min-w-0 flex-col gap-4" aria-label={`Template ${t?.name ?? id}`}>
      <DetailHead title={t?.name ?? id} badge={t && <StatePill state={t.state} />} onBack={onBack} backLabel="Templates">
        <Refresh onClick={detail.reload} loading={detail.loading} />
      </DetailHead>
      {detail.error?.status === 404 ? (
        <Notice tone="warn">This template no longer exists.</Notice>
      ) : (
        detail.error && <ErrorNotice error={detail.error} onRetry={detail.reload} />
      )}
      {!t && detail.loading && <Loading>Loading template</Loading>}
      {t && (
        <>
          <Stats>
            <Stat label="CPU">{cpu ? `${cpu} vCPU` : 'Host default'}</Stat>
            <Stat label="Memory">{t.default_ram_mb ? mib(t.default_ram_mb) : 'Host default'}</Stat>
            <Stat label="Disk">{t.default_disk_gb ? `${t.default_disk_gb} GB` : 'Host default'}</Stat>
            <Stat label="Created">
              <When at={t.created_at} />
            </Stat>
            <Stat label="Entrypoint">{t.entrypoint ? <Mono>{t.entrypoint}</Mono> : 'Image default'}</Stat>
            <Stat label="Source">
              {t.source_template_id ? (
                <Button variant="ghost" size="sm" onClick={() => onOpen(t.source_template_id ?? '')}>
                  <Mono>{shortId(t.source_template_id)}</Mono>
                </Button>
              ) : (
                'Dockerfile or image'
              )}
            </Stat>
            <Stat label="ID" wide>
              <InlineCopyText as="code" variant="mono" labels={{ copyAction: 'Copy ID' }} title={t.id}>{t.id}</InlineCopyText>
            </Stat>
          </Stats>
          <section className="flex min-w-0 flex-col gap-3" aria-labelledby="build-log-heading">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <Text variant="heading" as="h3" id="build-log-heading">
                Build log
              </Text>
              {nowBuilding && <Hint>Building · refreshes every 3 s</Hint>}
            </div>
            {logs ? (
              <>
                {clipped && <Hint>Showing the last {count(LOG_CHARS)} characters.</Hint>}
                <Output>{clipped ? logs.slice(-LOG_CHARS) : logs}</Output>
              </>
            ) : (
              <Hint>No build log. Templates registered from an existing image have none.</Hint>
            )}
          </section>
        </>
      )}
    </article>
  );
}

/* ---------- volumes ---------- */

async function loadVolumes(offset: number, signal: AbortSignal): Promise<VolumeList> {
  try {
    const page = await api<Page<VolumeRow>>(`/v1/volumes?${qs({ limit: PAGE, offset, paginated: 'true' })}`, { signal });
    return { mode: 'listed', page };
  } catch (e) {
    const status = e instanceof ApiError ? e.status : 0;
    if (status === 501) return { mode: 'unsupported' };
    if (status !== 400 && status !== 404 && status !== 405) throw e;
  }
  // v1.0.0 servers cannot list volumes, so collect the names that sandboxes mount.
  const found = new Map<string, Set<string>>();
  let scanned = 0;
  let total = 0;
  for (let page = 0; page < SANDBOX_SCAN.pages; page++) {
    const res = await api<Page<Sandbox>>(`/v1/sandboxes?${qs({ paginated: 'true', limit: SANDBOX_SCAN.size, offset: page * SANDBOX_SCAN.size })}`, { signal });
    total = res.total;
    scanned += res.rows.length;
    for (const box of res.rows) {
      for (const m of box.volume_mounts ?? []) {
        found.set(m.volume_name, (found.get(m.volume_name) ?? new Set<string>()).add(box.id));
      }
    }
    if (!res.has_more) break;
  }
  const rows = [...found].map(([name, ids]) => ({ name, sandboxes: ids.size })).sort((a, b) => a.name.localeCompare(b.name));
  return { mode: 'derived', rows, scanned, total };
}

function useVolumeList(enabled: boolean, offset: number) {
  const [tick, setTick] = useState(0);
  const [state, setState] = useState<{ key: string; data?: VolumeList; error?: ApiError; loading: boolean }>({ key: '', loading: false });
  const key = `${offset}:${tick}`;
  useEffect(() => {
    if (!enabled) return;
    const ctrl = new AbortController();
    loadVolumes(offset, ctrl.signal).then(
      (data) => setState({ key: `${offset}:${tick}`, data, loading: false }),
      (e: unknown) => {
        if (!isAbort(e)) setState({ key: `${offset}:${tick}`, error: toApiError(e), loading: false });
      },
    );
    return () => ctrl.abort();
  }, [enabled, offset, tick]);
  const done = state.key === key;
  return {
    // Keep the previous list visible while a refresh is in flight.
    data: state.data,
    error: done ? state.error : undefined,
    loading: enabled && !done,
    reload: () => setTick((t) => t + 1),
  };
}

function Unsupported({ backend }: { backend: string }) {
  return (
    <Notice>
      <strong>Volumes are not available on this server.</strong> Named volumes need the <Mono>docker</Mono>, <Mono>gvisor</Mono>, <Mono>kata</Mono> or{' '}
      <Mono>podman</Mono> backend{backend && <>, and this server runs <Mono>{backend}</Mono></>}, so the volume API answers 501.{' '}
      {backend === 'local' && 'The local backend keeps only each sandbox’s own workspace.'}
      {backend === 'docker-remote' && 'Volume data must live on the Docker host itself, which a remote context does not provide.'}
    </Notice>
  );
}

function Volumes({ backend, onSandbox }: { backend: string; onSandbox: (id: string) => void }) {
  const knownUnsupported = backend !== '' && !VOLUME_BACKENDS.has(backend);
  const [offset, setOffset] = useState(0);
  const [selected, setSelected] = useState<string | null>(null);
  const [creating, setCreating] = useState(false);
  const list = useVolumeList(!knownUnsupported, offset);
  const data = list.data;
  const unsupported = knownUnsupported || data?.mode === 'unsupported';

  const open = (name: string) => {
    setCreating(false);
    setSelected(name);
  };

  const summary = unsupported
    ? 'Not supported by this backend.'
    : data?.mode === 'listed'
      ? `${count(data.page.total)} ${data.page.total === 1 ? 'volume' : 'volumes'} on this host.`
      : 'Persistent named storage on the Docker host.';

  return (
    <section className="flex min-w-0 flex-col gap-5" aria-label="Volumes">
      <Header title="Volumes" summary={summary}>
        {!unsupported && (
          <>
            <Refresh onClick={list.reload} loading={list.loading} />
            <Button
              variant="primary"
              icon={PlusIcon}
              onClick={() => {
                setCreating(true);
                setSelected(null);
              }}
            >
              New volume
            </Button>
          </>
        )}
      </Header>
      {unsupported ? (
        <Unsupported backend={backend} />
      ) : (
        <Split
          open={selected !== null || creating}
          list={
            <>
              <OpenByName onOpen={open} />
              {list.error && <ErrorNotice error={list.error} onRetry={list.reload} compact />}
              {list.loading && !data && <Loading>Loading volumes</Loading>}
              {data?.mode === 'derived' && (
                <Notice tone="warn">
                  <strong>Mounted volumes only.</strong> This server predates volume listing, so these names come from the mounts of{' '}
                  {data.scanned === data.total ? `all ${count(data.total)} sandboxes` : `the newest ${count(data.scanned)} of ${count(data.total)} sandboxes`}. Open
                  detached volumes by name.
                </Notice>
              )}
              {data?.mode === 'listed' && (
                <>
                  {data.page.rows.length === 0 ? (
                    <Empty icon={<HardDriveIcon size={20} />} title="No volumes yet" />
                  ) : (
                    <Picker
                      heading="Volume"
                      badgeHeading="Type"
                      rows={data.page.rows.map((v) => ({
                        key: v.id,
                        value: v.name,
                        name: v.name,
                        detail: <Text variant="mono-secondary">{shortId(v.id)}</Text>,
                        badge: <TypeTag type={v.type} />,
                      }))}
                      selected={selected}
                      busy={list.loading}
                      onSelect={open}
                    />
                  )}
                  <Pager offset={data.page.offset} shown={data.page.rows.length} total={data.page.total} hasMore={data.page.has_more} onPage={setOffset} />
                </>
              )}
              {data?.mode === 'derived' &&
                (data.rows.length === 0 ? (
                  <Empty icon={<HardDriveIcon size={20} />} title="No sandbox mounts a volume" />
                ) : (
                  <Picker
                    heading="Volume"
                    rows={data.rows.map((v) => ({
                      key: v.name,
                      value: v.name,
                      name: v.name,
                      detail: (
                        <Hint>
                          Mounted by {v.sandboxes} {v.sandboxes === 1 ? 'sandbox' : 'sandboxes'}
                        </Hint>
                      ),
                    }))}
                    selected={selected}
                    busy={list.loading}
                    onSelect={open}
                  />
                ))}
            </>
          }
        >
          {creating ? (
            <CreateVolume
              onCancel={() => setCreating(false)}
              onCreated={(name) => {
                list.reload();
                open(name);
              }}
              onOpen={open}
            />
          ) : selected ? (
            <VolumeDetail key={selected} name={selected} backend={backend} onBack={() => setSelected(null)} onSandbox={onSandbox} />
          ) : (
            <Empty icon={<HardDriveIcon size={20} />} title="Select a volume">
              <Text variant="secondary">Browse its files, see which sandboxes mount it and inspect its commit history.</Text>
            </Empty>
          )}
        </Split>
      )}
    </section>
  );
}

function OpenByName({ onOpen }: { onOpen: (name: string) => void }) {
  const [name, setName] = useState('');
  const value = name.trim();
  const submit = (e: FormEvent) => {
    e.preventDefault();
    if (validName(value)) onOpen(value);
  };
  return (
    <form className="flex items-center gap-2" onSubmit={submit} role="search">
      <Input
        size="sm"
        className="min-w-0 flex-1"
        aria-label="Open a volume by name"
        value={name}
        onChange={(e) => setName(e.target.value)}
        placeholder="Open by name"
        autoComplete="off"
        spellCheck={false}
        maxLength={63}
      />
      <Button type="submit" size="sm" disabled={!validName(value)}>
        Open
      </Button>
    </form>
  );
}

const NAME_HINT = 'Up to 63 letters, digits, dots, underscores or hyphens, starting with a letter or digit.';
const TYPES: [VolumeType, Icon, string, string][] = [
  ['sharedfs', ShareNetworkIcon, 'Shared files', 'Project files that several sandboxes can mount at once.'],
  ['block', HardDriveIcon, 'Private workspace', 'One sandbox at a time, usually at /workspace.'],
];

function CreateVolume({ onCancel, onCreated, onOpen }: { onCancel: () => void; onCreated: (name: string) => void; onOpen: (name: string) => void }) {
  const [name, setName] = useState('');
  const [type, setType] = useState<VolumeType>('sharedfs');
  const [confirming, setConfirming] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<ApiError | null>(null);
  const value = name.trim();
  const invalid = value !== '' && !validName(value);

  const create = async () => {
    setBusy(true);
    setError(null);
    try {
      await api<VolumeInfo>('/v1/volumes', json('POST', { name: value, type }));
      setConfirming(false);
      onCreated(value);
    } catch (e) {
      setError(toApiError(e));
      setConfirming(false);
    } finally {
      setBusy(false);
    }
  };

  return (
    <article className="flex min-w-0 flex-col gap-4" aria-label="New volume">
      <DetailHead title="New volume" onBack={onCancel} backLabel="Volumes">
        <Button variant="ghost" shape="square" className="hidden lg:flex" icon={XIcon} onClick={onCancel} aria-label="Cancel" />
      </DetailHead>
      <LayerCard className="p-4">
        <form
          className="flex max-w-xl flex-col gap-4"
          onSubmit={(e) => {
            e.preventDefault();
            if (validName(value)) setConfirming(true);
          }}
        >
          <Input
            label="Name"
            value={name}
            onChange={(e) => setName(e.target.value)}
            description={invalid ? undefined : NAME_HINT}
            error={invalid ? NAME_HINT : undefined}
            autoComplete="off"
            spellCheck={false}
            maxLength={63}
            disabled={busy}
          />
          <Radio.Group<VolumeType> legend="Type" appearance="card" value={type} onValueChange={setType} disabled={busy}>
            {TYPES.map(([id, TypeIcon, title, hint]) => (
              <Radio.Item
                key={id}
                value={id}
                label={
                  <span className="flex items-center gap-2">
                    <TypeIcon size={16} aria-hidden="true" />
                    {title}
                  </span>
                }
                description={hint}
              />
            ))}
          </Radio.Group>
          {error?.status === 409 ? (
            <Notice tone="warn">
              A volume named <Mono>{value}</Mono> already exists. <Button variant="ghost" size="sm" onClick={() => onOpen(value)}>Open it</Button>
            </Notice>
          ) : (
            error && <ErrorNotice error={error} />
          )}
          <Button type="submit" variant="primary" className="self-start" disabled={!validName(value) || busy}>
            Create volume
          </Button>
        </form>
      </LayerCard>
      <Confirm open={confirming} title="Create volume" confirmLabel="Create" busy={busy} onConfirm={create} onClose={() => setConfirming(false)}>
        <Text as="p">
          Create the {type === 'block' ? 'private workspace' : 'shared'} volume <Mono>{value}</Mono>? It stays on this host until someone deletes it, even
          after the sandboxes that use it are gone.
        </Text>
      </Confirm>
    </article>
  );
}

type Tab = 'files' | 'mounts' | 'history';
const TABS: [Tab, string, Icon][] = [
  ['files', 'Files', FolderIcon],
  ['mounts', 'Mounts', LinkIcon],
  ['history', 'History', ClockCounterClockwiseIcon],
];

function VolumeDetail({ name, backend, onBack, onSandbox }: { name: string; backend: string; onBack: () => void; onSandbox: (id: string) => void }) {
  const info = usePoll<VolumeInfo>(vpath(name));
  const [tab, setTab] = useState<Tab>('files');
  const [at, setAt] = useState<string | null>(null);
  const v = info.data;

  return (
    <article className="flex min-w-0 flex-col gap-4" aria-label={`Volume ${name}`}>
      <DetailHead title={name} badge={v && <TypeTag type={v.type} />} onBack={onBack} backLabel="Volumes">
        <Refresh onClick={info.reload} loading={info.loading} />
      </DetailHead>
      {info.error?.status === 404 ? (
        <Notice tone="warn">
          No volume named <Mono>{name}</Mono> exists on this host.
        </Notice>
      ) : info.error?.status === 501 ? (
        <Unsupported backend={backend} />
      ) : (
        info.error && <ErrorNotice error={info.error} onRetry={info.reload} />
      )}
      {!v && info.loading && <Loading>Reading volume</Loading>}
      {v && (
        <>
          <Stats>
            <Stat label="Used">{maybeBytes(v.logical_bytes)}</Stat>
            <Stat label="Files">{v.file_count === null ? '—' : count(v.file_count)}</Stat>
            <Stat label="Free">{maybeBytes(v.usage.free_bytes)}</Stat>
            <Stat label="Limit">{bytes(v.size_limit_bytes)}</Stat>
            <Stat label="Created">
              <When at={v.created_at} />
            </Stat>
            <Stat label="Last change">
              <When at={v.updated_at} />
            </Stat>
            <Stat label="Last commit">
              <When at={v.last_commit_at} />
            </Stat>
            <Stat label="ID" wide>
              <InlineCopyText as="code" variant="mono" labels={{ copyAction: 'Copy ID' }} title={v.id}>{v.id}</InlineCopyText>
            </Stat>
          </Stats>
          {v.usage.scan.too_large && <Notice tone="warn">This volume has too many entries to count, so totals are unavailable.</Notice>}
          <Tabs
            variant="underline"
            aria-label="Volume views"
            activateOnFocus
            value={tab}
            onValueChange={(next) => setTab(TABS.find(([id]) => id === next)?.[0] ?? 'files')}
            tabs={TABS.map(([id, label, TabIcon]) => ({
              value: id,
              label: (
                <span className="flex items-center gap-1.5">
                  <TabIcon size={14} aria-hidden="true" />
                  {label}
                </span>
              ),
            }))}
          />
          <div role="tabpanel" aria-label={TABS.find(([id]) => id === tab)?.[1]}>
            {tab === 'files' && <FilesTab key={at ?? 'live'} name={name} at={at} onLive={() => setAt(null)} onChange={info.reload} />}
            {tab === 'mounts' && <MountsTab name={name} onSandbox={onSandbox} />}
            {tab === 'history' && (
              <HistoryTab
                name={name}
                head={v.head_commit_id}
                limit={v.history_limit}
                onBrowse={(id) => {
                  setAt(id);
                  setTab('files');
                }}
              />
            )}
          </div>
        </>
      )}
    </article>
  );
}

function FilesTab({ name, at, onLive, onChange }: { name: string; at: string | null; onLive: () => void; onChange: () => void }) {
  const [path, setPath] = useState('/');
  const [file, setFile] = useState<FileEntry | null>(null);
  const [rev, setRev] = useState(0);

  const saved = async (entry: FileEntry, size: number) => {
    onChange();
    const updated = { ...entry, size, mtime: Date.now() };
    setFile(updated);
    setRev((n) => n + 1);
    try {
      const current = await api<FileEntry>(`${vpath(name)}/files/stat?${qs({ path: entry.path })}`);
      setFile((f) => (f === updated && current.size === size ? current : f));
    } catch {
      // Keep the saved size and local time until the next folder refresh.
    }
  };
  const parts = path.split('/').filter(Boolean);
  const crumbs = [{ label: name, path: '/' }, ...parts.map((p, i) => ({ label: p, path: `/${parts.slice(0, i + 1).join('/')}` }))];

  return (
    <div className="flex min-w-0 flex-col gap-3">
      {at && (
        <Notice>
          Viewing the read-only snapshot from commit <Mono>{shortId(at)}</Mono>. <Button variant="ghost" size="sm" onClick={onLive}>Back to live files</Button>
        </Notice>
      )}
      {/* Folders are local state, not URLs, so crumbs are buttons instead of Breadcrumbs.Link. */}
      <Breadcrumbs size="sm" aria-label="Folder path" className="h-auto flex-wrap whitespace-normal wrap-anywhere">
        {crumbs.map((c, i) => (
          <Fragment key={c.path}>
            {i > 0 && <Breadcrumbs.Separator />}
            {i === crumbs.length - 1 && !file ? (
              <Breadcrumbs.Current>{c.label}</Breadcrumbs.Current>
            ) : (
              <Button
                variant="ghost"
                size="sm"
                onClick={() => {
                  setPath(c.path);
                  setFile(null);
                }}
              >
                {c.label}
              </Button>
            )}
          </Fragment>
        ))}
        {file && <Breadcrumbs.Separator />}
        {file && <Breadcrumbs.Current>{baseName(file.path)}</Breadcrumbs.Current>}
      </Breadcrumbs>
      {file ? (
        <FilePreview
          key={`${file.path}:${rev}`}
          name={name}
          at={at}
          entry={file}
          onClose={() => setFile(null)}
          onSaved={(size) => void saved(file, size)}
        />
      ) : (
        <FolderListing key={path} name={name} at={at} path={path} onDir={setPath} onFile={setFile} />
      )}
    </div>
  );
}

function FolderListing({ name, at, path, onDir, onFile }: { name: string; at: string | null; path: string; onDir: (path: string) => void; onFile: (entry: FileEntry) => void }) {
  const url = `${vpath(name)}/files?${qs({ path, limit: FILE_PAGE, at })}`;
  const first = usePoll<Listing>(url);
  const pages = useCursorPages(url, first, (l: Listing) => ({ rows: l.entries, next: l.next_cursor }), 'cursor');
  const [usage, setUsage] = useState<FolderUsage | null>(null);
  const [measuring, setMeasuring] = useState(false);
  const [usageError, setUsageError] = useState<ApiError | null>(null);

  const measure = async () => {
    setMeasuring(true);
    setUsageError(null);
    try {
      setUsage(await api<FolderUsage>(`${vpath(name)}/files/usage?${qs({ path, at })}`));
    } catch (e) {
      setUsageError(toApiError(e));
    } finally {
      setMeasuring(false);
    }
  };

  const entries = pages.rows;
  return (
    <>
      <SectionHead
        hint={
          usage
            ? `${bytes(usage.bytes)} · ${count(usage.files)} ${usage.files === 1 ? 'file' : 'files'} · ${count(usage.dirs)} ${usage.dirs === 1 ? 'folder' : 'folders'}${usage.complete ? '' : ' (partial count)'}`
            : `${count(entries.length)}${pages.next ? '+' : ''} ${entries.length === 1 ? 'entry' : 'entries'}`
        }
      >
        <Button size="sm" icon={GaugeIcon} loading={measuring} onClick={measure}>
          Measure
        </Button>
        <Refresh
          compact
          onClick={() => {
            setUsage(null);
            pages.reload();
          }}
          loading={first.loading}
        />
      </SectionHead>
      {usageError && <ErrorNotice error={usageError} compact />}
      {first.error && <ErrorNotice error={first.error} onRetry={first.reload} />}
      {first.loading && !first.data && <Loading>Listing folder</Loading>}
      {first.data && entries.length === 0 && <Empty icon={<FolderOpenIcon size={20} />} title="This folder is empty" />}
      {entries.length > 0 && (
        <LayerCard>
          <Table layout="fixed">
            <Table.Header variant="compact">
              <Table.Row>
                <Table.Head>Name</Table.Head>
                <Table.Head className="w-24">Size</Table.Head>
                <Table.Head className="hidden w-32 sm:table-cell">Modified</Table.Head>
              </Table.Row>
            </Table.Header>
            <Table.Body>
              {entries.map((e) => {
                const open = e.type === 'dir' ? () => onDir(e.path) : e.type === 'file' ? () => onFile(e) : undefined;
                const EntryIcon = e.type === 'dir' ? FolderIcon : FileIcon;
                const entryName = (
                  <span className="flex min-w-0 items-center gap-2">
                    <EntryIcon size={16} className="shrink-0" aria-hidden="true" />
                    <span className="truncate">{baseName(e.path)}</span>
                  </span>
                );
                return (
                  <Table.Row key={e.path} onClick={open} title={open ? undefined : 'Links and special files cannot be opened here'}>
                    <Table.Cell>{open ? <Button variant="ghost" size="sm" className="max-w-full">{entryName}</Button> : entryName}</Table.Cell>
                    <Table.Cell>{e.type === 'file' ? bytes(e.size) : e.type === 'dir' ? '' : e.type}</Table.Cell>
                    <Table.Cell className="hidden sm:table-cell">
                      <When at={e.mtime} />
                    </Table.Cell>
                  </Table.Row>
                );
              })}
            </Table.Body>
          </Table>
        </LayerCard>
      )}
      {pages.error && <ErrorNotice error={pages.error} compact />}
      <MoreButton next={pages.next} busy={pages.busy} onClick={pages.more} label="Load more" />
    </>
  );
}

type Preview = { kind: 'text'; text: string; truncated: boolean } | { kind: 'binary' } | { kind: 'empty' };

// Strict UTF-8 without NUL bytes counts as text. A capped read may split the final character.
function decodeText(data: Uint8Array, truncated: boolean): string | null {
  if (data.includes(0)) return null;
  const decoder = new TextDecoder('utf-8', { fatal: true });
  for (let trim = 0; trim <= (truncated ? 3 : 0); trim++) {
    try {
      return decoder.decode(data.subarray(0, data.length - trim));
    } catch {
      // Retry without a partial trailing character.
    }
  }
  return null;
}

async function readCapped(res: Response, cap: number): Promise<Uint8Array> {
  const reader = res.body?.getReader();
  if (!reader) return new Uint8Array(await res.arrayBuffer()).slice(0, cap);
  const out = new Uint8Array(cap);
  let n = 0;
  while (n < cap) {
    const { done, value } = await reader.read();
    if (done) break;
    const take = Math.min(value.length, cap - n);
    out.set(value.subarray(0, take), n);
    n += take;
  }
  await reader.cancel().catch(() => undefined);
  return out.slice(0, n);
}

// Range keeps the read capped. An empty file has no satisfiable range, so it is read without one.
async function readFile(name: string, path: string, size: number, at: string | null, signal: AbortSignal): Promise<FileRead> {
  const url = `${vpath(name)}/files/content?${qs({ path, at })}`;
  const get = (ranged: boolean) =>
    raw(url, { signal, headers: ranged ? { Range: `bytes=0-${PREVIEW_BYTES - 1}` } : undefined });
  let res: Response;
  try {
    res = await get(size > 0);
  } catch (e) {
    if (!(e instanceof ApiError && e.status === 416)) throw e;
    res = await get(false);
  }
  const data = await readCapped(res, PREVIEW_BYTES + 1);
  const total = Number(res.headers.get('content-range')?.match(/\/(\d+)$/)?.[1] ?? data.length);
  return { bytes: data, total, etag: res.headers.get('etag') };
}

function FilePreview({
  name,
  at,
  entry,
  onClose,
  onSaved,
}: {
  name: string;
  at: string | null;
  entry: FileEntry;
  onClose: () => void;
  onSaved: (size: number) => void;
}) {
  const [result, setResult] = useState<{ preview?: Preview; error?: ApiError }>(entry.size === 0 ? { preview: { kind: 'empty' } } : {});
  const [editing, setEditing] = useState(false);
  const read = useCallback((signal: AbortSignal) => readFile(name, entry.path, entry.size, at, signal), [name, entry.path, entry.size, at]);

  useEffect(() => {
    if (entry.size === 0) return;
    const ctrl = new AbortController();
    read(ctrl.signal)
      .then(({ bytes: data, total }): Preview => {
        if (!data.length) return { kind: 'empty' };
        const truncated = total > PREVIEW_BYTES || total > data.length;
        const text = decodeText(data.subarray(0, PREVIEW_BYTES), truncated);
        return text === null ? { kind: 'binary' } : { kind: 'text', text, truncated };
      })
      .then(
        (preview) => setResult({ preview }),
        (e: unknown) => {
          if (isAbort(e)) return;
          setResult({ error: toApiError(e) });
        },
      );
    return () => ctrl.abort();
  }, [read, entry.size]);

  const p = result.preview;
  const editable = !at && entry.size <= PREVIEW_BYTES && (p?.kind === 'empty' || (p?.kind === 'text' && !p.truncated));
  return (
    <section className="flex min-w-0 flex-col gap-3" aria-label={`Preview of ${baseName(entry.path)}`}>
      <div className="flex flex-wrap items-center justify-between gap-2">
        <span className="flex min-w-0 items-center gap-2 wrap-anywhere">
          <FileTextIcon size={16} className="shrink-0" aria-hidden="true" />
          <Text as="strong" bold>
            {baseName(entry.path)}
          </Text>
        </span>
        <div className="flex flex-wrap items-center gap-2">
          {editable && (
            <Button size="sm" icon={PencilSimpleIcon} onClick={() => setEditing(true)} aria-label="Edit file">
              Edit
            </Button>
          )}
          <Button variant="ghost" shape="square" size="sm" icon={XIcon} onClick={onClose} aria-label="Close preview" />
        </div>
      </div>
      <Stats>
        <Stat label="Size">{bytes(entry.size)}</Stat>
        <Stat label="Modified">
          <When at={entry.mtime} />
        </Stat>
        <Stat label="Mode">
          <Mono>{entry.mode.toString(8).padStart(3, '0')}</Mono>
        </Stat>
      </Stats>
      {result.error && <ErrorNotice error={result.error} />}
      {!p && !result.error && <Loading>Reading file</Loading>}
      {p?.kind === 'empty' && <Hint>Empty file.</Hint>}
      {p?.kind === 'binary' && <Notice>This file is not UTF-8 text, so the dashboard does not preview it.</Notice>}
      {p?.kind === 'text' && (
        <>
          {p.truncated && (
            <Hint>
              Showing the first {bytes(PREVIEW_BYTES)} of {bytes(entry.size)}.
            </Hint>
          )}
          <Output>{p.text}</Output>
        </>
      )}
      {editing && (
        <FileEditor
          name={baseName(entry.path)}
          path={entry.path}
          limit={PREVIEW_BYTES}
          read={read}
          writeUrl={`${vpath(name)}/files/content?${qs({ path: entry.path })}`}
          onSaved={onSaved}
          onClose={() => setEditing(false)}
        />
      )}
    </section>
  );
}

function MountsTab({ name, onSandbox }: { name: string; onSandbox: (id: string) => void }) {
  const mounts = usePoll<{ mounts: VolumeMount[] }>(`${vpath(name)}/mounts`);
  const rows = mounts.data?.mounts ?? [];
  return (
    <div className="flex min-w-0 flex-col gap-3">
      <SectionHead hint="Sandboxes that attach this volume. Stopped and archived ones show as parked.">
        <Refresh compact onClick={mounts.reload} loading={mounts.loading} />
      </SectionHead>
      {mounts.error && <ErrorNotice error={mounts.error} onRetry={mounts.reload} />}
      {mounts.loading && !mounts.data && <Loading>Loading mounts</Loading>}
      {mounts.data && rows.length === 0 && <Empty icon={<LinkIcon size={20} />} title="No sandbox mounts this volume" />}
      {rows.length > 0 && (
        <LayerCard className="overflow-x-auto">
          <Table>
            <Table.Header variant="compact">
              <Table.Row>
                <Table.Head>Sandbox</Table.Head>
                <Table.Head>Path</Table.Head>
                <Table.Head>State</Table.Head>
                <Table.Head>Access</Table.Head>
              </Table.Row>
            </Table.Header>
            <Table.Body>
              {rows.map((m) => (
                <Table.Row key={`${m.sandbox_id ?? ''}:${m.mount_path}`}>
                  <Table.Cell>
                    {m.sandbox_id ? (
                      <Button variant="ghost" size="sm" onClick={() => onSandbox(m.sandbox_id ?? '')}>
                        <Mono>{shortId(m.sandbox_id)}</Mono>
                      </Button>
                    ) : (
                      '—'
                    )}
                  </Table.Cell>
                  <Table.Cell>
                    <div className="flex flex-col">
                      <Mono>{m.mount_path}</Mono>
                      {m.subdir && m.subdir !== '/' && <Hint>from {m.subdir}</Hint>}
                    </div>
                  </Table.Cell>
                  <Table.Cell>
                    <StatePill state={m.state} />
                  </Table.Cell>
                  <Table.Cell>
                    <div className="flex flex-col items-start gap-1">
                      <span>{m.share === 'node' ? 'Shared mount' : 'Private mount'}</span>
                      {m.read_only && (
                        <Badge variant="secondary">
                          <span className="flex items-center gap-1">
                            <LockIcon size={12} aria-hidden="true" />
                            Read-only
                          </span>
                        </Badge>
                      )}
                    </div>
                  </Table.Cell>
                </Table.Row>
              ))}
            </Table.Body>
          </Table>
        </LayerCard>
      )}
    </div>
  );
}

function HistoryTab({ name, head, limit, onBrowse }: { name: string; head: string | null; limit: number; onBrowse: (id: string) => void }) {
  const url = `${vpath(name)}/commits?${qs({ limit: COMMIT_PAGE })}`;
  const first = usePoll<CommitPage>(url);
  const pages = useCursorPages(url, first, (c: CommitPage) => ({ rows: c.commits, next: c.next_cursor }), 'before');

  return (
    <div className="flex min-w-0 flex-col gap-3">
      <SectionHead hint={`Up to ${limit} recent API commits. Writes through a mount enter history at the next API commit.`}>
        <Refresh compact onClick={pages.reload} loading={first.loading} />
      </SectionHead>
      {first.error && <ErrorNotice error={first.error} onRetry={first.reload} />}
      {first.loading && !first.data && <Loading>Loading history</Loading>}
      {first.data && pages.rows.length === 0 && <Empty icon={<ClockCounterClockwiseIcon size={20} />} title="No commits recorded" />}
      {pages.rows.length > 0 && (
        <LayerCard className="overflow-x-auto">
          <Table>
            <Table.Header variant="compact">
              <Table.Row>
                <Table.Head>Commit</Table.Head>
                <Table.Head>Contents</Table.Head>
                <Table.Head>Created</Table.Head>
                <Table.Head sticky="right">
                  <span className="sr-only">Actions</span>
                </Table.Head>
              </Table.Row>
            </Table.Header>
            <Table.Body>
              {pages.rows.map((c) => (
                <Table.Row key={c.id}>
                  <Table.Cell>
                    <div className="flex flex-col items-start">
                      <span className="flex items-center gap-2 whitespace-nowrap">
                        <Text variant="mono-secondary">#{c.seq}</Text>
                        <Text as="strong" bold>
                          {COMMIT_KINDS[c.kind] ?? c.kind}
                        </Text>
                        {c.id === head && <Badge variant="info">Head</Badge>}
                      </span>
                      <Text variant="mono-secondary">{shortId(c.id)}</Text>
                    </div>
                  </Table.Cell>
                  <Table.Cell className="whitespace-nowrap">
                    {bytes(c.logical_bytes)} · {count(c.file_count)} files
                    {c.stats && (c.stats.changed_paths > 0 || c.stats.deleted_paths > 0) && (
                      <Hint>
                        {count(c.stats.changed_paths)} changed · {count(c.stats.deleted_paths)} deleted
                      </Hint>
                    )}
                  </Table.Cell>
                  <Table.Cell className="whitespace-nowrap">
                    <When at={c.created_at} />
                  </Table.Cell>
                  <Table.Cell sticky="right">
                    <Button size="sm" onClick={() => onBrowse(c.id)}>
                      Browse files
                    </Button>
                  </Table.Cell>
                </Table.Row>
              ))}
            </Table.Body>
          </Table>
        </LayerCard>
      )}
      {pages.error && <ErrorNotice error={pages.error} compact />}
      <MoreButton next={pages.next} busy={pages.busy} onClick={pages.more} label="Load older" />
    </div>
  );
}
