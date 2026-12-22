import { Banner } from '@cloudflare/kumo/components/banner';
import { InputArea } from '@cloudflare/kumo/components/input';
import { LayerDialog } from '@cloudflare/kumo/components/layer-dialog';
import { Text } from '@cloudflare/kumo/components/text';
import { useEffect, useId, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { ApiError, isAbort, raw, toApiError } from './api';
import { Confirm } from './Confirm';
import { bytes as formatBytes } from './format';
import { CopyButton, ErrorNotice, Spinner, useToast } from './ui';

/** A read of the whole file, or of its first bytes when `total` is larger. */
export interface FileRead {
  bytes: Uint8Array;
  total: number;
  etag: string | null;
}

interface Doc {
  text: string;
  etag: string;
  bom: boolean;
  crlf: boolean;
}

type Pending = { kind: 'close' } | { kind: 'reload' } | { kind: 'navigate'; hash: string };

const encoder = new TextEncoder();

// Textareas normalize line breaks to LF, so only files with one consistent style round-trip exactly.
function toDoc(r: FileRead, limit: number): Doc | string {
  if (r.total > limit) return `Files over ${formatBytes(limit)} cannot be edited here.`;
  if (r.bytes.length !== r.total) return 'The file changed while it was read. Try again.';
  if (!r.etag) return 'The server did not return a file version, so the file cannot be edited safely.';
  if (r.bytes.includes(0)) return 'This file contains NUL bytes, so it cannot be edited as text.';
  let text: string;
  try {
    text = new TextDecoder('utf-8', { fatal: true }).decode(r.bytes);
  } catch {
    return 'This file is not valid UTF-8 text.';
  }
  const bom = r.bytes[0] === 0xef && r.bytes[1] === 0xbb && r.bytes[2] === 0xbf;
  const crs = text.split('\r').length - 1;
  const lfs = text.split('\n').length - 1;
  const crlfs = text.split('\r\n').length - 1;
  if (crs > 0 && (crs !== crlfs || lfs !== crlfs)) {
    return 'This file mixes line endings, which the browser editor cannot preserve.';
  }
  return { text: crs > 0 ? text.replaceAll('\r\n', '\n') : text, etag: r.etag, bom, crlf: crs > 0 };
}

function encode(doc: Doc, draft: string): Uint8Array<ArrayBuffer> {
  const body = doc.crlf ? draft.replaceAll('\n', '\r\n') : draft;
  return encoder.encode(doc.bom ? `\uFEFF${body}` : body);
}

export function FileEditor({
  name,
  path,
  limit,
  read,
  writeUrl,
  stopped = false,
  onSaved,
  onClose,
}: {
  name: string;
  path: string;
  limit: number;
  read: (signal: AbortSignal) => Promise<FileRead>;
  writeUrl: string;
  stopped?: boolean;
  onSaved: (size: number) => void;
  onClose: () => void;
}) {
  const area = useRef<HTMLTextAreaElement>(null);
  const leaving = useRef(false);
  const home = useRef(window.location.hash);
  const id = useId();
  const toast = useToast();
  const [doc, setDoc] = useState<Doc | null>(null);
  const [draft, setDraft] = useState('');
  const [loadError, setLoadError] = useState<ApiError | null>(null);
  const [attempt, setAttempt] = useState(0);
  const [saving, setSaving] = useState(false);
  const [saveError, setSaveError] = useState<ApiError | null>(null);
  const [conflict, setConflict] = useState(false);
  const [pending, setPending] = useState<Pending | null>(null);

  const dirty = doc !== null && draft !== doc.text;
  const size = useMemo(() => (doc ? encode(doc, draft).length : 0), [doc, draft]);
  const tooLarge = size > limit;

  useEffect(() => {
    const ctrl = new AbortController();
    read(ctrl.signal).then(
      (r) => {
        const next = toDoc(r, limit);
        if (typeof next === 'string') {
          setLoadError(new ApiError(0, next));
          return;
        }
        setDoc(next);
        setDraft(next.text);
      },
      (e: unknown) => {
        if (!isAbort(e)) setLoadError(toApiError(e));
      },
    );
    return () => ctrl.abort();
  }, [read, limit, attempt]);

  useLayoutEffect(() => {
    if (!doc) return;
    area.current?.focus();
    area.current?.setSelectionRange(0, 0);
  }, [doc]);

  // Guard reloads, tab closes and in-app hash navigation (including mobile back) while the draft is unsaved.
  useEffect(() => {
    if (!dirty && !saving) return;
    const beforeUnload = (e: BeforeUnloadEvent) => {
      e.preventDefault();
      e.returnValue = '';
    };
    // History traversal fires popstate before the router sees the new hash.
    const hashChange = () => {
      if (leaving.current || window.location.hash === home.current) return;
      const hash = window.location.hash;
      history.replaceState(history.state, '', home.current);
      if (!saving) setPending({ kind: 'navigate', hash });
    };
    window.addEventListener('beforeunload', beforeUnload);
    window.addEventListener('popstate', hashChange);
    window.addEventListener('hashchange', hashChange, true);
    return () => {
      window.removeEventListener('beforeunload', beforeUnload);
      window.removeEventListener('popstate', hashChange);
      window.removeEventListener('hashchange', hashChange, true);
    };
  }, [dirty, saving]);

  const leave = () => {
    leaving.current = true;
    onClose();
  };

  const discard = () => {
    const p = pending;
    setPending(null);
    if (!p) return;
    if (p.kind === 'reload') {
      setDoc(null);
      setDraft('');
      setConflict(false);
      setSaveError(null);
      setLoadError(null);
      setAttempt((n) => n + 1);
      return;
    }
    leave();
    if (p.kind === 'navigate') window.location.hash = p.hash;
  };

  const save = async () => {
    if (!doc || !dirty || saving || conflict || stopped) return;
    if (draft.includes('\0')) {
      setSaveError(new ApiError(0, 'Remove NUL characters before saving.'));
      return;
    }
    if (tooLarge) {
      setSaveError(new ApiError(0, `The file must be ${formatBytes(limit)} or smaller.`));
      return;
    }
    setSaving(true);
    setSaveError(null);
    try {
      await raw(writeUrl, {
        method: 'PUT',
        headers: { 'Content-Type': 'text/plain; charset=utf-8', 'If-Match': doc.etag },
        body: encode(doc, draft),
      });
      leaving.current = true;
      toast(`Saved ${name}`);
      onSaved(size);
      onClose();
    } catch (e) {
      const err = toApiError(e);
      if (err.status === 412) setConflict(true);
      else setSaveError(err);
    } finally {
      setSaving(false);
    }
  };

  const status = saving ? 'Saving…' : dirty ? 'Unsaved changes' : doc ? 'No changes' : '';
  return (
    <LayerDialog.Root
      open
      dismissDisabled={saving}
      onOpenChange={(open, details) => {
        if (open || leaving.current) return;
        if (dirty || saving) {
          details.cancel();
          if (!saving && !pending) setPending({ kind: 'close' });
        } else leave();
      }}
    >
      <LayerDialog.Content size="xl" verticalAlign="center" closeLabel="Close editor" initialFocus={area}>
        <LayerDialog.Title><span className="wrap-anywhere">Edit {name}</span></LayerDialog.Title>
        <LayerDialog.Description><Text as="code" variant="mono-secondary" truncate title={path}>{path}</Text></LayerDialog.Description>
        <LayerDialog.Body>
          <div className="flex min-w-0 flex-col gap-3">
            {loadError && (
              <ErrorNotice
                error={loadError}
                onRetry={() => {
                  setLoadError(null);
                  setAttempt((n) => n + 1);
                }}
              />
            )}
            {!doc && !loadError && <Spinner label="Reading file" />}
            {stopped && doc && (
              <Banner
                variant="alert"
                role="alert"
                description="The sandbox stopped. Copy your draft or restart the sandbox in another tab to save."
                action={<CopyButton value={draft} title="Copy draft" />}
              />
            )}
            {conflict && (
              <Banner
                variant="error"
                role="alert"
                description="The file changed after you opened it. Copy your draft before loading the latest version."
                action={
                  <>
                    <CopyButton value={draft} title="Copy draft" />
                    <Banner.Action variant="secondary" onClick={() => setPending({ kind: 'reload' })}>
                      Load latest
                    </Banner.Action>
                  </>
                }
              />
            )}
            {saveError && <ErrorNotice error={saveError} compact />}
            {doc && (
              <>
                <InputArea
                  ref={area}
                  aria-label="File contents"
                  className="w-full font-mono"
                  rows={16}
                  value={draft}
                  onValueChange={(value) => {
                    setDraft(value);
                    setSaveError(null);
                  }}
                  onKeyDown={(e) => {
                    if ((e.ctrlKey || e.metaKey) && !e.altKey && e.key.toLowerCase() === 's') {
                      e.preventDefault();
                      if (!pending) void save();
                    }
                  }}
                  readOnly={saving}
                  spellCheck={false}
                  autoCapitalize="off"
                  autoComplete="off"
                  autoCorrect="off"
                  wrap="off"
                  aria-describedby={id}
                  aria-invalid={tooLarge || undefined}
                  variant={tooLarge ? 'error' : 'default'}
                />
                <div id={id} className="flex flex-wrap items-center justify-between gap-2">
                  <Text role="status" variant="secondary" size="sm">{status}</Text>
                  <Text variant={tooLarge ? 'error' : 'secondary'} size="sm">
                    {formatBytes(size)} of {formatBytes(limit)}
                    {doc.crlf && ' · CRLF'}
                    {doc.bom && ' · UTF-8 BOM'}
                  </Text>
                </div>
              </>
            )}
          </div>
          <Confirm
            open={pending !== null}
            title="Discard unsaved changes?"
            confirmLabel="Discard"
            danger
            onConfirm={discard}
            onClose={() => {
              setPending(null);
              area.current?.focus();
            }}
          >
            <Text>
              Your edits to <strong>{name}</strong> have not been saved.
              {pending?.kind === 'reload' ? ' Loading the latest version replaces them.' : ''}
            </Text>
          </Confirm>
        </LayerDialog.Body>
        <LayerDialog.Actions dismissLabel="Cancel">
          <LayerDialog.Action
            onClick={() => void save()}
            disabled={!dirty || conflict || tooLarge || stopped}
            loading={saving}
            aria-keyshortcuts="Control+S Meta+S"
          >
            Save
          </LayerDialog.Action>
        </LayerDialog.Actions>
      </LayerDialog.Content>
    </LayerDialog.Root>
  );
}
