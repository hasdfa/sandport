import { Banner } from '@cloudflare/kumo/components/banner';
import { Button } from '@cloudflare/kumo/components/button';
import { InputGroup } from '@cloudflare/kumo/components/input';
import { LayerCard } from '@cloudflare/kumo/components/layer-card';
import { Text } from '@cloudflare/kumo/components/text';
import { EyeIcon, EyeSlashIcon, MoonIcon, SignInIcon, SunIcon, WarningCircleIcon } from '@phosphor-icons/react';
import { useState, type FormEvent } from 'react';
import { api, json, toApiError } from './api';
import type { Theme } from './hooks';
import { Mark } from './ui';

export function Login({
  expired,
  onSignedIn,
  theme,
  onTheme,
}: {
  expired: boolean;
  onSignedIn: () => void;
  theme: Theme;
  onTheme: () => void;
}) {
  const [password, setPassword] = useState('');
  const [show, setShow] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');

  const submit = async (e: FormEvent) => {
    e.preventDefault();
    if (!password || busy) return;
    setBusy(true);
    setError('');
    try {
      const r = await api<{ authenticated: boolean }>('/login', json('POST', { password }));
      if (r?.authenticated) {
        setPassword('');
        onSignedIn();
      } else setError('Incorrect password.');
    } catch (err) {
      const e2 = toApiError(err);
      setError(
        e2.status === 401 || e2.status === 403
          ? 'Incorrect password.'
          : e2.status === 429
            ? 'Too many attempts. Wait a minute before trying again.'
            : e2.message,
      );
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="flex min-h-dvh flex-col gap-5 p-4">
      <Button
        variant="ghost"
        shape="square"
        className="self-end"
        onClick={onTheme}
        aria-label={theme === 'dark' ? 'Use light theme' : 'Use dark theme'}
        title={theme === 'dark' ? 'Light theme' : 'Dark theme'}
        icon={theme === 'dark' ? <SunIcon size={18} aria-hidden="true" /> : <MoonIcon size={18} aria-hidden="true" />}
      />
      <main className="flex flex-1 items-center justify-center">
        <LayerCard className="flex w-full max-w-sm flex-col gap-5 p-6">
          <div className="flex items-center gap-2">
            <Mark size={28} />
            <Text variant="heading">Sandport</Text>
          </div>
          <div className="flex flex-col gap-1">
            <Text variant="heading" size="lg" as="h1">
              Sign in to the operator console
            </Text>
            <Text variant="secondary">Use the dashboard password configured on this server.</Text>
          </div>
          {expired && <Banner role="status" size="sm" description="Your session ended. Sign in again to continue." />}
          <form className="flex flex-col gap-4" onSubmit={submit} noValidate>
            <InputGroup label="Password">
              <InputGroup.Input
                type={show ? 'text' : 'password'}
                name="password"
                autoComplete="current-password"
                value={password}
                onChange={(e) => setPassword(e.target.value)}
                aria-invalid={error ? true : undefined}
                aria-describedby={error ? 'login-error' : undefined}
                autoFocus
                required
              />
              <InputGroup.Addon align="end">
                <InputGroup.Button
                  shape="square"
                  onClick={() => setShow((s) => !s)}
                  aria-label={show ? 'Hide password' : 'Show password'}
                  aria-pressed={show}
                  icon={show ? EyeSlashIcon : EyeIcon}
                />
              </InputGroup.Addon>
            </InputGroup>
            {error && (
              <Banner id="login-error" role="alert" variant="error" size="sm" icon={<WarningCircleIcon aria-hidden="true" />} description={error} />
            )}
            <Button type="submit" variant="primary" className="w-full justify-center" disabled={!password} loading={busy} icon={SignInIcon}>
              {busy ? 'Signing in' : 'Sign in'}
            </Button>
          </form>
          <Text variant="secondary" size="sm">
            Sessions expire after 12 hours. The Sandport API key stays on the server.
          </Text>
        </LayerCard>
      </main>
    </div>
  );
}
