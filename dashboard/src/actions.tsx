/* All sandbox mutations in the detail view live here so control scope can be adjusted in one place. */
import { Banner } from '@cloudflare/kumo/components/banner';
import { Button } from '@cloudflare/kumo/components/button';
import { Checkbox } from '@cloudflare/kumo/components/checkbox';
import { Input } from '@cloudflare/kumo/components/input';
import { Text } from '@cloudflare/kumo/components/text';
import { ArrowClockwiseIcon, FloppyDiskIcon, PlayIcon, StopIcon, TrashIcon, WarningCircleIcon } from '@phosphor-icons/react';
import { useState, type FormEvent } from 'react';
import { api, enc, json, toApiError } from './api';
import { Confirm } from './Confirm';
import { go } from './hooks';
import type { Sandbox } from './types';
import { UnitInput, useToast } from './ui';

type Action = 'start' | 'stop' | 'restart' | 'delete';

const BUSY_STATES = new Set(['provisioning', 'deleting']);

export function LifecycleActions({ b, onDone }: { b: Sandbox; onDone: () => void }) {
  const toast = useToast();
  const [busy, setBusy] = useState<Action | null>(null);
  const [confirm, setConfirm] = useState<Action | null>(null);
  const display = b.name || b.id;
  const reconciling = BUSY_STATES.has(b.state);
  const running = b.state === 'running';
  const startable = b.state === 'stopped' || b.state === 'archived';

  const run = async (action: Action) => {
    setBusy(action);
    try {
      if (action === 'delete') {
        await api(`/v1/sandboxes/${enc(b.id)}`, { method: 'DELETE' });
        toast(`Deleted ${display}`);
        setConfirm(null);
        onDone();
        go('#/sandboxes');
        return;
      }
      await api(`/v1/sandboxes/${enc(b.id)}/${action}`, json('POST'));
      toast(action === 'start' ? `Started ${display}` : action === 'stop' ? `Stopped ${display}` : `Restarted ${display}`);
      setConfirm(null);
      onDone();
    } catch (e) {
      toast(`Could not ${action} ${display}: ${toApiError(e).message}`, 'bad');
    } finally {
      setBusy(null);
    }
  };

  return (
    <div className="flex flex-wrap items-center gap-2" role="group" aria-label="Sandbox actions">
      {startable && (
        <Button
          variant="primary"
          onClick={() => void run('start')}
          disabled={busy !== null}
          loading={busy === 'start'}
          icon={PlayIcon}
        >
          {b.memory_saved ? 'Resume' : 'Start'}
        </Button>
      )}
      {running && (
        <>
          <Button onClick={() => setConfirm('restart')} disabled={busy !== null} icon={ArrowClockwiseIcon}>
            Restart
          </Button>
          <Button onClick={() => setConfirm('stop')} disabled={busy !== null} icon={StopIcon}>
            Stop
          </Button>
        </>
      )}
      <Button
        variant="secondary-destructive"
        onClick={() => setConfirm('delete')}
        disabled={busy !== null || b.state === 'deleting'}
        aria-label="Delete sandbox"
        title={reconciling ? 'Deleting cancels the operation in progress' : 'Delete sandbox'}
        icon={TrashIcon}
      >
        Delete
      </Button>

      <Confirm
        open={confirm === 'stop'}
        title="Stop sandbox?"
        confirmLabel="Stop"
        busy={busy === 'stop'}
        onConfirm={() => void run('stop')}
        onClose={() => setConfirm(null)}
      >
        <Text>
          <strong>{display}</strong> stops and every running process and terminal ends. Files are kept and you can start it again.
        </Text>
      </Confirm>
      <Confirm
        open={confirm === 'restart'}
        title="Restart sandbox?"
        confirmLabel="Restart"
        busy={busy === 'restart'}
        onConfirm={() => void run('restart')}
        onClose={() => setConfirm(null)}
      >
        <Text>
          Running processes and terminals in <strong>{display}</strong> end, then the sandbox starts again with its files intact.
        </Text>
      </Confirm>
      <Confirm
        open={confirm === 'delete'}
        title="Delete sandbox?"
        confirmLabel="Delete sandbox"
        danger
        requireText={display}
        busy={busy === 'delete'}
        onConfirm={() => void run('delete')}
        onClose={() => setConfirm(null)}
      >
        <Text>
          This permanently removes <strong>{display}</strong>, its container and its writable layer. Named volumes stay until you
          delete them separately. This cannot be undone.
        </Text>
      </Confirm>
    </div>
  );
}

export function SettingsForm({ b, onSaved }: { b: Sandbox; onSaved: () => void }) {
  const toast = useToast();
  const [name, setName] = useState(b.name);
  const [autoStop, setAutoStop] = useState(String(b.auto_stop_minutes));
  const [autoResume, setAutoResume] = useState(b.autoResume);
  const [ttl, setTtl] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');

  const dirty = name !== b.name || autoStop !== String(b.auto_stop_minutes) || autoResume !== b.autoResume || ttl !== '';
  // Pick up server-side changes unless the operator has edits in progress.
  const server = { name: b.name, autoStop: String(b.auto_stop_minutes), autoResume: b.autoResume };
  const [base, setBase] = useState(server);
  if (server.name !== base.name || server.autoStop !== base.autoStop || server.autoResume !== base.autoResume) {
    const edited = name !== base.name || autoStop !== base.autoStop || autoResume !== base.autoResume;
    setBase(server);
    if (!edited && !busy) {
      setName(server.name);
      setAutoStop(server.autoStop);
      setAutoResume(server.autoResume);
    }
  }

  const nameOk = name === '' || /^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$/.test(name);
  const stopN = Number(autoStop);
  const stopOk = autoStop !== '' && Number.isInteger(stopN) && stopN >= 0 && stopN <= 43200;
  const ttlN = Number(ttl);
  const ttlOk = ttl === '' || (Number.isInteger(ttlN) && ttlN >= 1 && ttlN <= 1440);

  const submit = async (e: FormEvent) => {
    e.preventDefault();
    if (!dirty || !nameOk || !stopOk || !ttlOk) return;
    const patch: Record<string, unknown> = {};
    if (name !== b.name) patch.name = name;
    if (stopN !== b.auto_stop_minutes) patch.auto_stop_minutes = stopN;
    if (autoResume !== b.autoResume) patch.auto_resume = autoResume;
    if (ttl) patch.ttl_seconds = ttlN * 60;
    setBusy(true);
    setError('');
    try {
      await api(`/v1/sandboxes/${enc(b.id)}`, json('PATCH', patch));
      setTtl('');
      toast('Settings saved');
      onSaved();
    } catch (err) {
      const e2 = toApiError(err);
      setError(e2.code === 'name_taken' ? 'Another sandbox already uses this name.' : e2.message);
    } finally {
      setBusy(false);
    }
  };

  return (
    <form className="flex flex-col gap-4" onSubmit={submit} noValidate>
      <Input
        label="Name"
        error={nameOk ? undefined : 'Lowercase letters, digits and inner hyphens, up to 63 characters.'}
        value={name}
        onChange={(e) => setName(e.target.value.toLowerCase())}
        placeholder="unnamed"
        maxLength={63}
        spellCheck={false}
      />
      <UnitInput
        label="Auto-stop after idle"
        unit="min"
        description="0 keeps it running. Up to 43,200."
        value={autoStop}
        onChange={(e) => setAutoStop(e.target.value.replace(/\D/g, ''))}
        error={stopOk ? undefined : '0 to 43,200 minutes.'}
      />
      <UnitInput
        label={b.expires_at ? 'Reset expiry to' : 'Expire in'}
        unit="min from now"
        description="1 to 1,440. The sandbox is deleted when it expires."
        value={ttl}
        onChange={(e) => setTtl(e.target.value.replace(/\D/g, ''))}
        placeholder={b.expires_at ? 'unchanged' : 'never'}
        error={ttlOk ? undefined : '1 to 1,440 minutes.'}
      />
      <Checkbox label="Resume automatically when a request arrives" checked={autoResume} onCheckedChange={setAutoResume} />
      {error && <Banner role="alert" variant="error" size="sm" icon={<WarningCircleIcon aria-hidden="true" />} description={error} />}
      <div className="flex flex-wrap gap-2">
        <Button
          type="submit"
          variant="primary"
          disabled={!dirty || busy || !nameOk || !stopOk || !ttlOk}
          loading={busy}
          icon={FloppyDiskIcon}
        >
          Save changes
        </Button>
        {dirty && !busy && (
          <Button
            variant="ghost"
            onClick={() => {
              setName(b.name);
              setAutoStop(String(b.auto_stop_minutes));
              setAutoResume(b.autoResume);
              setTtl('');
              setError('');
            }}
          >
            Discard
          </Button>
        )}
      </div>
    </form>
  );
}
