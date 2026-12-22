import { Badge, type BadgeVariant } from '@cloudflare/kumo/components/badge';
import { Banner } from '@cloudflare/kumo/components/banner';
import { Button } from '@cloudflare/kumo/components/button';
import { Empty as KumoEmpty } from '@cloudflare/kumo/components/empty';
import { InputGroup } from '@cloudflare/kumo/components/input';
import { Loader } from '@cloudflare/kumo/components/loader';
import { Meter } from '@cloudflare/kumo/components/meter';
import { Text } from '@cloudflare/kumo/components/text';
import { useKumoToastManager } from '@cloudflare/kumo/components/toast';
import { CheckIcon, CopyIcon, InfoIcon, WarningIcon } from '@phosphor-icons/react';
import { useEffect, useState, type ComponentProps, type ReactNode } from 'react';
import type { ApiError } from './api';
import { label } from './format';

export function Mark({ size = 22 }: { size?: number }) {
  return (
    <svg width={size} height={(size * 38) / 36} viewBox="0 0 36 38" aria-hidden="true">
      <path
        fill="currentColor"
        d="M18 1 34 9.5 27 13 18 8.4 8.3 13.5 27.1 23.6 20.3 27.2 2 17.4V9.5ZM18 37 2 28.5 9 25 18 29.6 27.7 24.5 8.9 14.4 15.7 10.8 34 20.6v7.9Z"
      />
    </svg>
  );
}

const TONES: Record<string, BadgeVariant> = {
  running: 'success',
  provisioning: 'info',
  deleting: 'info',
  unavailable: 'warning',
  lost: 'error',
  mounted: 'success',
  failed: 'error',
  ready: 'success',
  building: 'info',
};

export function StatePill({ state, paused = false }: { state: string; paused?: boolean }) {
  return <Badge variant={TONES[state] ?? 'secondary'}>{paused && state === 'stopped' ? 'Paused' : label(state)}</Badge>;
}

export function Spinner({ label: text = 'Loading' }: { label?: string }) {
  return <Loader size="sm" aria-label={text} />;
}

export function Loading({ children }: { children: ReactNode }) {
  return (
    <div className="flex items-center justify-center gap-2 p-8">
      <Spinner />
      <Text variant="secondary" as="span">
        {children}
      </Text>
    </div>
  );
}

export function UsageMeter({ label: name, value, max, text }: { label: string; value: number | null; max: number; text: string }) {
  if (value !== null && max > 0) {
    return <Meter label={name} value={value} max={max} customValue={text} getAriaValueText={() => text} />;
  }
  return (
    <div className="flex w-full items-center justify-between gap-4">
      <Text variant="secondary" size="xs" as="span">
        {name}
      </Text>
      <Text size="sm" bold as="span">
        {text}
      </Text>
    </div>
  );
}

export function Empty({ icon, title, children }: { icon: ReactNode; title: string; children?: ReactNode }) {
  return <KumoEmpty size="sm" icon={icon} title={title} contents={children && <div className="flex flex-col items-center gap-3">{children}</div>} />;
}

export function ErrorNotice({ error, onRetry, compact }: { error: ApiError; onRetry?: () => void; compact?: boolean }) {
  return (
    <Banner
      role="alert"
      variant="error"
      size={compact ? 'sm' : 'base'}
      icon={<WarningIcon size={16} aria-hidden="true" />}
      description={
        <span>
          {error.message}
          {error.code && <> <Text as="code" variant="mono">{error.code}</Text></>}
        </span>
      }
      action={onRetry && <Banner.Action variant="secondary" onClick={onRetry}>Retry</Banner.Action>}
    />
  );
}

export function Notice({ children, tone = 'info' }: { children: ReactNode; tone?: 'info' | 'warn' }) {
  return (
    <Banner
      variant={tone === 'warn' ? 'alert' : 'default'}
      icon={tone === 'warn' ? <WarningIcon size={16} aria-hidden="true" /> : <InfoIcon size={16} aria-hidden="true" />}
      description={children}
    />
  );
}

export function CopyButton({ value, title = 'Copy' }: { value: string; title?: string }) {
  const [done, setDone] = useState(false);
  useEffect(() => {
    if (!done) return;
    const t = window.setTimeout(() => setDone(false), 1400);
    return () => window.clearTimeout(t);
  }, [done]);
  return (
    <Button
      variant="ghost"
      shape="square"
      size="sm"
      title={done ? 'Copied' : title}
      aria-label={done ? 'Copied' : title}
      onClick={(e) => {
        e.stopPropagation();
        navigator.clipboard?.writeText(value).then(() => setDone(true), () => undefined);
      }}
      icon={done ? CheckIcon : CopyIcon}
    />
  );
}

export function UnitInput({
  label,
  description,
  unit,
  error,
  ...props
}: { label: string; description?: string; unit: string; error?: string } & ComponentProps<typeof InputGroup.Input>) {
  return (
    <InputGroup label={label} description={description} error={error ? { message: error, match: true } : undefined}>
      <InputGroup.Input inputMode="numeric" {...props} />
      <InputGroup.Addon align="end">{unit}</InputGroup.Addon>
    </InputGroup>
  );
}

export function useToast() {
  const { add } = useKumoToastManager();
  return (title: string, tone: 'ok' | 'bad' | 'info' = 'ok') => {
    add({ title, variant: tone === 'bad' ? 'error' : tone === 'ok' ? 'success' : 'info', timeout: tone === 'bad' ? 8000 : 4000 });
  };
}
