import { Breadcrumbs } from '@cloudflare/kumo/components/breadcrumbs';
import { Button, LinkButton } from '@cloudflare/kumo/components/button';
import { Input } from '@cloudflare/kumo/components/input';
import { LayerCard } from '@cloudflare/kumo/components/layer-card';
import { Table } from '@cloudflare/kumo/components/table';
import { Text } from '@cloudflare/kumo/components/text';
import {
  ArrowUpIcon,
  DownloadSimpleIcon,
  FileIcon,
  FileTextIcon,
  FolderIcon,
  FolderOpenIcon,
  PencilSimpleIcon,
  XIcon,
} from '@phosphor-icons/react';
import { useCallback, useEffect, useMemo, useState, type FormEvent } from 'react';
import { enc, isAbort, raw, toApiError, type ApiError } from './api';
import { FileEditor, type FileRead } from './FileEditor';
import { absolute, bytes, mode, relative } from './format';
import { go, sandboxHref, usePoll } from './hooks';
import type { Entry, Sandbox } from './types';
import { CopyButton, Empty, ErrorNotice, Loading, Notice } from './ui';

const ROOT = '/workspace';
const PREVIEW = 256 * 1024;
const DOWNLOAD_MAX = 1024 * 1024;

function join(dir: string, name: string): string {
  return dir === '/' ? `/${name}` : `${dir}/${name}`;
}

function parent(path: string): string {
  const i = path.lastIndexOf('/');
  return i <= 0 ? '/' : path.slice(0, i);
}

function normalize(path: string): string {
  const parts: string[] = [];
  for (const p of path.split('/')) {
    if (!p || p === '.') continue;
    if (p === '..') parts.pop();
    else parts.push(p);
  }
  return `/${parts.join('/')}`;
}

export function Files({ b, path: requested }: { b: Sandbox; path: string | null }) {
  const dir = normalize(requested || ROOT);
  const running = b.state === 'running';
  const list = usePoll<{ entries: Entry[] }>(running ? `/v1/sandboxes/${enc(b.id)}/files/list?path=${enc(dir)}` : null);
  const [open, setOpen] = useState<Entry | null>(null);
  const [rev, setRev] = useState(0);
  const [editing, setEditing] = useState(false);
  const [jump, setJump] = useState(dir);

  const [seenDir, setSeenDir] = useState(dir);
  if (dir !== seenDir) {
    setSeenDir(dir);
    setJump(dir);
    setOpen(null);
    setEditing(false);
  }

  const entries = useMemo(
    () =>
      [...(list.data?.entries ?? [])].sort((x, y) =>
        x.is_dir === y.is_dir ? x.name.localeCompare(y.name, undefined, { numeric: true }) : x.is_dir ? -1 : 1,
      ),
    [list.data],
  );
  // Prefer the listed row so size and mode refresh after a save.
  const shown = open && (entries.find((e) => e.name === open.name && !e.is_dir) ?? open);
  const file = shown ? join(dir, shown.name) : '';
  const read = useCallback((signal: AbortSignal) => readFile(b.id, file, signal), [b.id, file]);

  const navigate = (p: string) => go(sandboxHref(b.id, 'files', `path=${enc(normalize(p))}`));
  const onJump = (e: FormEvent) => {
    e.preventDefault();
    if (jump.trim()) navigate(jump.trim().startsWith('/') ? jump.trim() : join(dir, jump.trim()));
  };

  if (!running && !editing) {
    return (
      <Empty icon={<FolderIcon size={32} aria-hidden="true" />} title="Sandbox is not running">
        <Text variant="secondary">Start the sandbox to browse its files. Files are read through the running container.</Text>
      </Empty>
    );
  }

  // The preview shows the mode, so drop the column when both share the width.
  const modeCell = shown ? 'hidden' : 'hidden whitespace-nowrap lg:table-cell';
  const crumbs = ['/', ...dir.split('/').filter(Boolean)];
  return (
    <div className="flex min-w-0 flex-col gap-5">
      <div className={`grid grid-cols-1 items-start gap-5${shown ? ' xl:grid-cols-2' : ''}`}>
        <LayerCard render={<section />}>
          <LayerCard.Secondary className="flex-wrap">
            <Button
              variant="ghost"
              shape="square"
              onClick={() => navigate(parent(dir))}
              disabled={dir === '/'}
              aria-label="Parent folder"
              title="Parent folder"
              icon={<ArrowUpIcon size={16} aria-hidden="true" />}
            />
            {/* Breadcrumbs collapses only direct children on phones, so pass a flat list. */}
            <Breadcrumbs size="sm" aria-label="Path" className="basis-0 overflow-x-auto">
              {crumbs.flatMap((c, i) => {
                const p = `/${crumbs.slice(1, i + 1).join('/')}`;
                return i === crumbs.length - 1
                  ? [<Breadcrumbs.Current key={p}>{c}</Breadcrumbs.Current>]
                  : [
                      <Breadcrumbs.Link key={p} href={sandboxHref(b.id, 'files', `path=${enc(p)}`)}>
                        {c}
                      </Breadcrumbs.Link>,
                      <Breadcrumbs.Separator key={`${p}:separator`} />,
                    ];
              })}
            </Breadcrumbs>
            <form className="w-full sm:w-56" onSubmit={onJump}>
              <Input
                aria-label="Go to path"
                className="w-full"
                value={jump}
                onChange={(e) => setJump(e.target.value)}
                spellCheck={false}
              />
            </form>
          </LayerCard.Secondary>
          {list.error ? (
            <LayerCard.Primary>
              <ErrorNotice error={list.error} onRetry={list.reload} />
              {dir !== ROOT && <Button onClick={() => navigate(ROOT)}>Go to {ROOT}</Button>}
            </LayerCard.Primary>
          ) : !list.data ? (
            <LayerCard.Primary>
              <Loading>Reading {dir}</Loading>
            </LayerCard.Primary>
          ) : entries.length === 0 ? (
            <LayerCard.Primary>
              <Empty icon={<FolderOpenIcon size={32} aria-hidden="true" />} title="Empty folder" />
            </LayerCard.Primary>
          ) : (
            <LayerCard.Primary className="overflow-x-auto p-0">
              <Table>
                <Table.Header variant="compact">
                  <Table.Row>
                    <Table.Head>Name</Table.Head>
                    <Table.Head>Size</Table.Head>
                    <Table.Head className={modeCell}>Mode</Table.Head>
                    <Table.Head className="hidden sm:table-cell">Modified</Table.Head>
                  </Table.Row>
                </Table.Header>
                <Table.Body>
                  {entries.map((e) => {
                    const p = join(dir, e.name);
                    const selected = open?.name === e.name;
                    const name = (
                      <span className="min-w-0 truncate" title={e.name}>
                        {e.name}
                      </span>
                    );
                    return (
                      <Table.Row
                        key={e.name}
                        aria-selected={selected}
                        variant={selected ? 'selected' : 'default'}
                        onClick={() => (e.is_dir ? navigate(p) : setOpen(e))}
                      >
                        <Table.Cell className="w-full max-w-0 min-w-40">
                          {e.is_dir ? (
                            <LinkButton
                              variant="ghost"
                              size="sm"
                              className="w-full min-w-0 justify-start"
                              href={sandboxHref(b.id, 'files', `path=${enc(p)}`)}
                              icon={<FolderIcon size={16} weight="fill" className="shrink-0" aria-hidden="true" />}
                            >
                              {name}
                            </LinkButton>
                          ) : (
                            <Button
                              variant="ghost"
                              size="sm"
                              className="w-full min-w-0 justify-start"
                              onClick={() => setOpen(e)}
                              aria-pressed={selected}
                              icon={<FileIcon size={16} className="shrink-0" aria-hidden="true" />}
                            >
                              {name}
                            </Button>
                          )}
                        </Table.Cell>
                        <Table.Cell className="whitespace-nowrap">{e.is_dir ? '—' : bytes(e.size)}</Table.Cell>
                        <Table.Cell className={modeCell}>
                          <Text variant="mono">{mode(e.mode, e.is_dir)}</Text>
                        </Table.Cell>
                        <Table.Cell className="hidden whitespace-nowrap sm:table-cell" title={absolute(e.mtime * 1000)}>
                          {relative(e.mtime * 1000)}
                        </Table.Cell>
                      </Table.Row>
                    );
                  })}
                </Table.Body>
              </Table>
            </LayerCard.Primary>
          )}
          {list.data && (
            <LayerCard.Secondary>
              <Text as="span" variant="secondary" size="sm">
                {entries.filter((e) => e.is_dir).length} folders · {entries.filter((e) => !e.is_dir).length} files
              </Text>
            </LayerCard.Secondary>
          )}
        </LayerCard>
        {shown && (
          <Preview
            key={`${file}:${rev}`}
            sid={b.id}
            path={file}
            entry={shown}
            onClose={() => setOpen(null)}
            onEdit={() => setEditing(true)}
          />
        )}
      </div>
      {editing && shown && (
        <FileEditor
          name={shown.name}
          path={file}
          limit={PREVIEW}
          read={read}
          stopped={!running}
          writeUrl={`/v1/sandboxes/${enc(b.id)}/files/atomic?path=${enc(file)}`}
          onClose={() => setEditing(false)}
          onSaved={() => {
            setRev((n) => n + 1);
            list.reload();
          }}
        />
      )}
    </div>
  );
}

type Loaded = { kind: 'text'; text: string; total: number; partial: boolean } | { kind: 'binary'; total: number };

async function readFile(sid: string, path: string, signal: AbortSignal): Promise<FileRead> {
  const res = await raw(`/v1/sandboxes/${enc(sid)}/files?path=${enc(path)}&limit=${PREVIEW}`, { signal });
  const data = new Uint8Array(await res.arrayBuffer());
  const total = Number(res.headers.get('x-total-bytes') ?? data.length);
  return { bytes: data, total: Number.isFinite(total) ? total : data.length, etag: res.headers.get('etag') };
}

function Preview({
  sid,
  path,
  entry,
  onClose,
  onEdit,
}: {
  sid: string;
  path: string;
  entry: Entry;
  onClose: () => void;
  onEdit: () => void;
}) {
  const [state, setState] = useState<Loaded | null>(null);
  const [error, setError] = useState<ApiError | null>(null);
  const [saving, setSaving] = useState(false);
  const editable = state?.kind === 'text' && !state.partial;

  useEffect(() => {
    const ctrl = new AbortController();
    (async () => {
      try {
        const { bytes: buf, total } = await readFile(sid, path, ctrl.signal);
        if (buf.includes(0)) {
          setState({ kind: 'binary', total });
          return;
        }
        try {
          // A preview cut mid-character fails strict decoding, so only whole files decode strictly.
          const partial = total > buf.length;
          const text = new TextDecoder('utf-8', { fatal: !partial }).decode(buf);
          setState({ kind: 'text', text, total, partial });
        } catch {
          setState({ kind: 'binary', total });
        }
      } catch (e) {
        if (!isAbort(e)) setError(toApiError(e));
      }
    })();
    return () => ctrl.abort();
  }, [sid, path]);

  const download = async () => {
    setSaving(true);
    try {
      const res = await raw(`/v1/sandboxes/${enc(sid)}/files?path=${enc(path)}`);
      const url = URL.createObjectURL(await res.blob());
      const a = document.createElement('a');
      a.href = url;
      a.download = entry.name;
      a.click();
      window.setTimeout(() => URL.revokeObjectURL(url), 1000);
    } catch (e) {
      setError(toApiError(e));
    } finally {
      setSaving(false);
    }
  };

  const lines = state?.kind === 'text' ? state.text.split('\n').length : 0;
  const digits = String(lines).length;
  return (
    <LayerCard render={<section />} aria-label={`Preview of ${entry.name}`} className="xl:sticky xl:top-5">
      <LayerCard.Secondary>
        <FileTextIcon size={16} className="shrink-0" aria-hidden="true" />
        <div className="flex min-w-0 flex-1 flex-col">
          <Text variant="heading" as="h2" truncate title={path}>
            {entry.name}
          </Text>
          <Text variant="mono-secondary" truncate>
            {bytes(entry.size)} · {mode(entry.mode, false)}
          </Text>
        </div>
        <CopyButton value={path} title="Copy path" />
        {editable && (
          <Button
            variant="ghost"
            shape="square"
            size="sm"
            onClick={onEdit}
            aria-label="Edit file"
            title="Edit file"
            icon={<PencilSimpleIcon size={16} aria-hidden="true" />}
          />
        )}
        <Button
          variant="ghost"
          shape="square"
          size="sm"
          onClick={() => void download()}
          loading={saving}
          disabled={entry.size > DOWNLOAD_MAX}
          aria-label="Download"
          title={entry.size > DOWNLOAD_MAX ? 'Use the API to download files over 1 MiB' : 'Download'}
          icon={<DownloadSimpleIcon size={16} aria-hidden="true" />}
        />
        <Button
          variant="ghost"
          shape="square"
          size="sm"
          onClick={onClose}
          aria-label="Close preview"
          icon={<XIcon size={16} aria-hidden="true" />}
        />
      </LayerCard.Secondary>
      <LayerCard.Primary className="gap-0 p-0">
        {error && (
          <div className="p-4">
            <ErrorNotice error={error} compact />
          </div>
        )}
        {!state && !error && (
          <Loading>Reading file</Loading>
        )}
        {state?.kind === 'binary' && (
          <div className="p-4">
            <Text variant="secondary">Binary file ({bytes(state.total)}). Preview is available for UTF-8 text only.</Text>
          </div>
        )}
        {state?.kind === 'text' && (
          <>
            {state.partial && (
              <div className="p-4">
                <Notice tone="warn">
                  Showing the first {bytes(PREVIEW)} of {bytes(state.total)}. Partial previews are read-only.
                </Notice>
              </div>
            )}
            <div
              className="flex max-h-160 gap-4 overflow-auto p-4 whitespace-pre"
              role="region"
              tabIndex={0}
              aria-label={`Contents of ${entry.name}`}
            >
              {state.text === '' ? (
                <Text variant="secondary">Empty file.</Text>
              ) : (
                <>
                  {/* One node per column keeps long files cheap; matching wrappers keep the rows aligned. */}
                  <div className="shrink-0 select-none" aria-hidden="true">
                    <Text variant="mono-secondary">
                      {Array.from({ length: lines }, (_, i) => String(i + 1).padStart(digits)).join('\n')}
                    </Text>
                  </div>
                  <div>
                    <Text variant="mono">{state.text}</Text>
                  </div>
                </>
              )}
            </div>
          </>
        )}
      </LayerCard.Primary>
    </LayerCard>
  );
}
