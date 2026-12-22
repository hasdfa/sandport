/* Create form: the only place the dashboard provisions new sandboxes. */
import { Banner } from '@cloudflare/kumo/components/banner';
import { Button, LinkButton } from '@cloudflare/kumo/components/button';
import { Checkbox } from '@cloudflare/kumo/components/checkbox';
import { Grid, GridItem } from '@cloudflare/kumo/components/grid';
import { Input, InputArea } from '@cloudflare/kumo/components/input';
import { LayerCard } from '@cloudflare/kumo/components/layer-card';
import { Radio } from '@cloudflare/kumo/components/radio';
import { Select } from '@cloudflare/kumo/components/select';
import { Text } from '@cloudflare/kumo/components/text';
import { ArrowLeftIcon, MinusIcon, PlusIcon, WarningCircleIcon } from '@phosphor-icons/react';
import { useMemo, useRef, useState, type FormEvent, type ReactNode } from 'react';
import { api, json, toApiError } from './api';
import { count, mib } from './format';
import { usePoll } from './hooks';
import type { Diagnostics, Sandbox, Template } from './types';
import { Notice, UnitInput, UsageMeter, useToast } from './ui';

const NAME = /^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$/;
const VAR = /^[A-Za-z_][A-Za-z_0-9]*$/;
const VOLUME = /^[A-Za-z0-9][A-Za-z0-9._-]{0,62}$/;
const MOUNT_LIMIT = 32;

interface MountRow {
  key: number;
  volume: string;
  path: string;
  readOnly: boolean;
}

function newKey(): string {
  return typeof crypto.randomUUID === 'function'
    ? crypto.randomUUID()
    : Array.from(crypto.getRandomValues(new Uint8Array(16)), (b) => b.toString(16).padStart(2, '0')).join('');
}

function parseEnv(text: string, local: boolean): { env: Record<string, string>; error: string } {
  const env: Record<string, string> = {};
  const lines = text.split('\n');
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i].replace(/\r$/, '');
    if (!line.trim() || line.trimStart().startsWith('#')) continue;
    const eq = line.indexOf('=');
    const k = (eq < 0 ? line : line.slice(0, eq)).trim();
    if (eq < 0 || !VAR.test(k)) return { env, error: `Line ${i + 1}: use NAME=value with a name like MY_VAR.` };
    env[k] = line.slice(eq + 1);
  }
  if (!local && Object.values(env).some((v) => v.includes('\0'))) return { env, error: 'Values cannot contain NUL.' };
  return { env, error: '' };
}

function int(s: string): number | null {
  if (s.trim() === '') return null;
  const n = Number(s);
  return Number.isInteger(n) ? n : Number.NaN;
}

export function CreateSandbox({
  backend,
  diagnostics,
  onCreated,
}: {
  backend: string;
  diagnostics?: Diagnostics;
  onCreated: (id: string) => void;
}) {
  const toast = useToast();
  const local = backend === 'local';
  const mountsSupported = ['docker', 'gvisor', 'kata', 'podman'].includes(backend);
  const templates = usePoll<Template[]>(local || !backend ? null : '/v1/templates?limit=200');
  const ready = (templates.data ?? []).filter((t) => t.state === 'ready');

  const [name, setName] = useState('');
  const [template, setTemplate] = useState('');
  const [kind, setKind] = useState<'ephemeral' | 'persistent'>('ephemeral');
  const [cpu, setCpu] = useState('');
  const [ram, setRam] = useState('');
  const [disk, setDisk] = useState('');
  const [autoStop, setAutoStop] = useState('');
  const [ttl, setTtl] = useState('');
  const [autoResume, setAutoResume] = useState(true);
  const [offline, setOffline] = useState(false);
  const [envText, setEnvText] = useState('');
  const [mounts, setMounts] = useState<MountRow[]>([]);
  const lastAttempt = useRef<{ payload: string; key: string } | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [tried, setTried] = useState(false);

  const tpl = ready.find((t) => t.id === template);
  const defCpu = tpl?.default_cpu ?? (local ? 0 : 2);
  const defRam = tpl?.default_ram_mb ?? (local ? 0 : 4096);
  const defDisk = tpl?.default_disk_gb ?? diagnostics?.limits.disk_gb ?? 0;
  const defStop = kind === 'persistent' ? 0 : 60;
  const diskLimit = diagnostics?.limits.disk_gb ?? 0;

  const cpuN = int(cpu);
  const ramN = int(ram);
  const diskN = int(disk);
  const stopN = int(autoStop);
  const ttlN = int(ttl);
  const env = useMemo(() => parseEnv(envText, local), [envText, local]);

  const errors: Record<string, string> = {};
  if (name && !NAME.test(name)) errors.name = 'Lowercase letters, digits and inner hyphens, up to 63 characters.';
  if (cpuN !== null && !(cpuN >= 1 && cpuN <= 8)) errors.cpu = '1 to 8.';
  if (ramN !== null && !(ramN >= 128 && ramN <= 16384)) errors.ram = '128 to 16,384 MiB.';
  if (diskN !== null && !(diskN >= 1 && (diskLimit === 0 || diskN <= diskLimit)))
    errors.disk = diskLimit ? `1 to ${diskLimit} GB.` : 'At least 1 GB.';
  if (stopN !== null && !(stopN >= 0 && stopN <= 43200)) errors.autoStop = '0 to 43,200 minutes.';
  if (ttlN !== null && !(ttlN >= 1 && ttlN <= 1440)) errors.ttl = '1 to 1,440 minutes.';
  if (env.error) errors.env = env.error;
  const targets = new Set<string>();
  mounts.forEach((m) => {
    const p = m.path.trim();
    if (!VOLUME.test(m.volume.trim())) errors[`mv${m.key}`] = 'Enter an existing or new volume name.';
    if (!p.startsWith('/') || p === '/' || p.split('/').includes('..') || p.startsWith('/.sandport'))
      errors[`mp${m.key}`] = 'Absolute path such as /data, not / or /.sandport.';
    else if (targets.has(p)) errors[`mp${m.key}`] = 'Each mount needs its own path.';
    targets.add(p);
  });
  const valid = Object.keys(errors).length === 0;

  const effCpu = cpuN ?? defCpu;
  const effRam = ramN ?? defRam;

  const submit = async (e: FormEvent) => {
    e.preventDefault();
    setTried(true);
    if (!valid || busy) return;
    const body: Record<string, unknown> = { type: kind };
    if (name) body.name = name;
    if (template) body.template = template;
    if (!local) {
      if (cpuN !== null) body.cpu = cpuN;
      if (ramN !== null) body.ram_mb = ramN;
      if (diskN !== null) body.disk_gb = diskN;
    }
    if (stopN !== null) body.auto_stop_minutes = stopN;
    if (ttlN !== null) body.ttl_seconds = ttlN * 60;
    if (!autoResume) body.auto_resume = false;
    if (offline) body.allow_internet_access = false;
    if (Object.keys(env.env).length) body.env = env.env;
    if (mounts.length) {
      body.volumes = Object.fromEntries(
        mounts.map((m) => [m.path.trim(), { volume: m.volume.trim(), ...(m.readOnly ? { read_only: true } : {}) }]),
      );
    }
    setBusy(true);
    setError('');
    try {
      // A retry after a lost response must reuse the key for the same form.
      const payload = JSON.stringify(body);
      if (lastAttempt.current?.payload !== payload) lastAttempt.current = { payload, key: newKey() };
      const created = await api<Sandbox>('/v1/sandboxes', json('POST', body, { 'Idempotency-Key': lastAttempt.current.key }));
      toast(`Created ${created.name || created.id}`);
      onCreated(created.id);
    } catch (err) {
      const e2 = toApiError(err);
      const hints: Record<string, string> = {
        name_taken: 'Another sandbox already uses this name.',
        capacity: `${e2.message}. Free capacity or lower the reservation.`,
        template_not_found: 'The selected template is no longer ready.',
        volume_busy: 'One of the volumes is already mounted by another sandbox.',
      };
      setError(hints[e2.code] ?? e2.message);
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="flex min-w-0 flex-col gap-5">
      <LinkButton size="sm" className="self-start" href="#/sandboxes" icon={ArrowLeftIcon}>
        Sandboxes
      </LinkButton>
      <header className="flex flex-col gap-1">
        <Text variant="heading" size="lg" as="h1">
          New sandbox
        </Text>
        <Text variant="secondary">Every field is optional. Empty fields use the template or server defaults.</Text>
      </header>

      <form onSubmit={submit} noValidate>
        <Grid variant="1-3up" gap="sm" className="items-start">
          <GridItem className="flex min-w-0 flex-col gap-3 lg:col-span-2">
            <Group title="Identity">
              <Input
                label="Name"
                description="Optional. Lowercase letters, digits and hyphens."
                error={errors.name}
                value={name}
                onChange={(e) => setName(e.target.value.toLowerCase())}
                placeholder="my-sandbox"
                maxLength={63}
                spellCheck={false}
                autoComplete="off"
                autoFocus
              />
              <Select
                label="Template"
                description={local ? 'The local backend runs the server default only.' : templates.error?.message}
                value={template}
                onValueChange={(v) => setTemplate(v ?? '')}
                disabled={local}
                items={[{ label: 'Server default', value: '' }, ...ready.map((t) => ({ label: t.name || t.id, value: t.id }))]}
              />
              <Radio.Group<typeof kind>
                legend="Type"
                appearance="segmented"
                orientation="horizontal"
                name="kind"
                value={kind}
                onValueChange={setKind}
                description={kind === 'ephemeral' ? 'Stops after 60 idle minutes unless set below.' : 'Keeps running until stopped.'}
              >
                <Radio.Item value="ephemeral" label="Ephemeral" />
                <Radio.Item value="persistent" label="Persistent" />
              </Radio.Group>
            </Group>

            {!local && (
              <Group title="Resources">
                <Grid variant="3up" gap="sm">
                  <UnitInput label="CPU" unit="vCPU" value={cpu} onChange={(e) => setCpu(digits(e.target.value))} placeholder={String(defCpu)} error={errors.cpu} />
                  <UnitInput label="Memory" unit="MiB" value={ram} onChange={(e) => setRam(digits(e.target.value))} placeholder={String(defRam)} error={errors.ram} />
                  <UnitInput
                    label="Disk"
                    unit="GB"
                    value={disk}
                    onChange={(e) => setDisk(digits(e.target.value))}
                    placeholder={defDisk ? String(defDisk) : 'none'}
                    error={errors.disk}
                  />
                </Grid>
                {!diskLimit && (
                  <Text variant="secondary" size="sm">
                    This server has no disk quota, so disk size is recorded but not enforced.
                  </Text>
                )}
              </Group>
            )}

            <Group title="Lifecycle">
              <Grid variant="2up" gap="sm">
                <UnitInput
                  label="Auto-stop after idle"
                  unit="min"
                  description="0 keeps it running."
                  value={autoStop}
                  onChange={(e) => setAutoStop(digits(e.target.value))}
                  placeholder={String(defStop)}
                  error={errors.autoStop}
                />
                <UnitInput
                  label="Delete after"
                  unit="min"
                  description="Optional lifetime, up to 24 hours."
                  value={ttl}
                  onChange={(e) => setTtl(digits(e.target.value))}
                  placeholder="never"
                  error={errors.ttl}
                />
              </Grid>
              <Checkbox label="Resume automatically when a request arrives" checked={autoResume} onCheckedChange={setAutoResume} />
              <Checkbox label="Block outbound internet access" checked={offline} onCheckedChange={setOffline} />
            </Group>

            <Group title="Environment">
              <InputArea
                label="Variables"
                description="One NAME=value per line. Lines starting with # are ignored."
                error={errors.env}
                className="font-mono"
                rows={4}
                value={envText}
                onChange={(e) => setEnvText(e.target.value)}
                placeholder={'NODE_ENV=development\nPORT=3000'}
                spellCheck={false}
                autoComplete="off"
              />
            </Group>

            {mountsSupported && (
              <Group title="Volumes">
                {mounts.length === 0 && <Text variant="secondary">Mount named volumes for data that should outlive the sandbox.</Text>}
                {mounts.map((m) => (
                  <LayerCard className="flex flex-col gap-3 p-4" key={m.key}>
                    <Grid variant="2up" gap="sm">
                      <Input
                        label="Volume"
                        error={tried ? errors[`mv${m.key}`] : undefined}
                        value={m.volume}
                        onChange={(e) => setMounts((xs) => xs.map((x) => (x.key === m.key ? { ...x, volume: e.target.value } : x)))}
                        placeholder="project-data"
                        spellCheck={false}
                      />
                      <Input
                        label="Mount path"
                        error={tried ? errors[`mp${m.key}`] : undefined}
                        value={m.path}
                        onChange={(e) => setMounts((xs) => xs.map((x) => (x.key === m.key ? { ...x, path: e.target.value } : x)))}
                        placeholder="/data"
                        spellCheck={false}
                      />
                    </Grid>
                    <div className="flex items-center justify-between gap-3">
                      <Checkbox
                        label="Read-only"
                        checked={m.readOnly}
                        onCheckedChange={(readOnly) => setMounts((xs) => xs.map((x) => (x.key === m.key ? { ...x, readOnly } : x)))}
                      />
                      <Button
                        variant="ghost"
                        shape="square"
                        icon={<MinusIcon size={16} aria-hidden="true" />}
                        aria-label={`Remove mount ${m.path || m.volume || ''}`.trim()}
                        onClick={() => setMounts((xs) => xs.filter((x) => x.key !== m.key))}
                      />
                    </div>
                  </LayerCard>
                ))}
                {mounts.length < MOUNT_LIMIT && (
                  <Button
                    className="self-start"
                    icon={PlusIcon}
                    onClick={() => setMounts((xs) => [...xs, { key: Date.now() + xs.length, volume: '', path: '', readOnly: false }])}
                  >
                    Add volume mount
                  </Button>
                )}
              </Group>
            )}
          </GridItem>

          <aside className="flex min-w-0 flex-col gap-3 lg:sticky lg:top-5">
            <Group title="Summary">
              <dl className="flex flex-col gap-2">
                <Row k="Backend">{backend || '—'}</Row>
                <Row k="Template">{tpl ? tpl.name || tpl.id : 'Server default'}</Row>
                {!local && (
                  <Row k="Reserves">
                    {effCpu} vCPU · {mib(effRam)}
                  </Row>
                )}
                <Row k="Auto-stop">{(stopN ?? defStop) ? `${stopN ?? defStop} min idle` : 'Off'}</Row>
                <Row k="Lifetime">{ttlN ? `${count(ttlN)} min` : 'Until deleted'}</Row>
              </dl>
              {diagnostics && !local && <After d={diagnostics} cpu={effCpu} ram={effRam} />}
              {error && <Banner role="alert" variant="error" size="sm" icon={<WarningCircleIcon aria-hidden="true" />} description={error} />}
              {tried && !valid && !error && <Text variant="error">Fix the highlighted fields.</Text>}
              <Button type="submit" variant="primary" className="w-full justify-center" loading={busy} icon={PlusIcon}>
                {busy ? 'Creating sandbox' : 'Create sandbox'}
              </Button>
              {busy && (
                <Text variant="secondary" size="sm">
                  The first start of an image can take a while.
                </Text>
              )}
            </Group>
            {offline && <Notice>Commands inside the sandbox will not reach the internet.</Notice>}
          </aside>
        </Grid>
      </form>
    </div>
  );
}

function After({ d, cpu, ram }: { d: Diagnostics; cpu: number; ram: number }) {
  const rows = [
    { k: 'Sandboxes', used: d.reserved.sandboxes + 1, max: d.limits.sandboxes, f: count },
    { k: 'CPU', used: d.reserved.cpu + cpu, max: d.limits.cpu, f: (n: number) => `${count(n)} vCPU` },
    { k: 'Memory', used: d.reserved.memory_mb + ram, max: d.limits.memory_mb, f: mib },
  ].filter((r) => r.max > 0);
  if (!rows.length) return null;
  return (
    <div className="flex flex-col gap-3">
      <Text variant="heading" as="h3">
        Capacity after creation
      </Text>
      {rows.map((r) => {
        const text = `${r.f(r.used)} / ${r.f(r.max)}`;
        return <UsageMeter key={r.k} label={r.k} value={r.used} max={r.max} text={text} />;
      })}
      {rows.some((r) => r.used > r.max) && <Text variant="error">This exceeds the server limit and will be rejected.</Text>}
    </div>
  );
}

function Row({ k, children }: { k: string; children: ReactNode }) {
  return (
    <div className="flex justify-between gap-4">
      <dt className="shrink-0">
        <Text variant="secondary" as="span">
          {k}
        </Text>
      </dt>
      <dd className="min-w-0 break-words">
        <Text as="span">{children}</Text>
      </dd>
    </div>
  );
}

function Group({ title, children }: { title: string; children: ReactNode }) {
  return (
    <LayerCard render={<section />}>
      <LayerCard.Secondary>
        <Text variant="heading" as="h2">
          {title}
        </Text>
      </LayerCard.Secondary>
      <LayerCard.Primary className="gap-4">{children}</LayerCard.Primary>
    </LayerCard>
  );
}

const digits = (s: string) => s.replace(/\D/g, '');
