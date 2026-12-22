import { Badge } from '@cloudflare/kumo/components/badge';
import { Banner } from '@cloudflare/kumo/components/banner';
import { Button } from '@cloudflare/kumo/components/button';
import { Empty } from '@cloudflare/kumo/components/empty';
import { LayerCard } from '@cloudflare/kumo/components/layer-card';
import { Toolbar } from '@cloudflare/kumo/components/toolbar';
import { PlugIcon, PlugsIcon, TerminalWindowIcon } from '@phosphor-icons/react';
import '@xterm/xterm/css/xterm.css';
import { FitAddon } from '@xterm/addon-fit';
import { Terminal as XTerm, type ITheme } from '@xterm/xterm';
import { useEffect, useRef, useState } from 'react';
import { enc, raw } from './api';
import type { Sandbox } from './types';

const PROTOCOL = 'sandport.terminal.v1';
// The server caps input at 64 KiB per message; stay well below it.
const FRAME = 32 * 1024;

type Phase = 'idle' | 'connecting' | 'open' | 'closed' | 'failed';

const KEYS: { label: string; title: string; seq: string; arrow?: boolean }[] = [
  { label: 'Esc', title: 'Escape', seq: '\x1b' },
  { label: 'Tab', title: 'Tab', seq: '\t' },
  { label: '^C', title: 'Ctrl+C, interrupt', seq: '\x03' },
  { label: '^D', title: 'Ctrl+D, end of input', seq: '\x04' },
  { label: '^Z', title: 'Ctrl+Z, suspend', seq: '\x1a' },
  { label: '^L', title: 'Ctrl+L, clear screen', seq: '\x0c' },
  { label: '↑', title: 'Up arrow', seq: 'A', arrow: true },
  { label: '↓', title: 'Down arrow', seq: 'B', arrow: true },
  { label: '←', title: 'Left arrow', seq: 'D', arrow: true },
  { label: '→', title: 'Right arrow', seq: 'C', arrow: true },
];

function theme(el: HTMLElement): ITheme {
  const css = getComputedStyle(el);
  const background = css.getPropertyValue('--color-kumo-base').trim();
  return { background, foreground: css.color, cursor: css.color, cursorAccent: background };
}

function sendBytes(ws: WebSocket | null, data: Uint8Array<ArrayBuffer>) {
  if (!ws || ws.readyState !== WebSocket.OPEN) return;
  for (let i = 0; i < data.length; i += FRAME) ws.send(data.subarray(i, i + FRAME));
}

function socketUrl(id: string): string {
  const scheme = window.location.protocol === 'https:' ? 'wss:' : 'ws:';
  return `${scheme}//${window.location.host}/api/v1/sandboxes/${enc(id)}/terminal`;
}

/** The browser hides handshake errors, so ask the API why the socket was refused. */
async function explain(id: string): Promise<string> {
  try {
    const r = await raw(`/v1/sandboxes/${enc(id)}`);
    const b = (await r.json()) as Sandbox;
    if (b.state !== 'running') return 'The sandbox is not running.';
  } catch (e) {
    // raw() already signs out on 401.
    if (e instanceof Error) return e.message;
  }
  return 'The server refused the terminal connection.';
}

export function Terminal({ b }: { b: Sandbox }) {
  const running = b.state === 'running';
  if (!running) {
    return (
      <Empty
        icon={<TerminalWindowIcon size={28} />}
        title="Sandbox is not running"
        description="Start the sandbox to open a shell. Each connection starts a new shell that ends when you disconnect."
      />
    );
  }
  return <Session key={b.id} id={b.id} />;
}

function Session({ id }: { id: string }) {
  const host = useRef<HTMLDivElement>(null);
  const term = useRef<XTerm | null>(null);
  const sock = useRef<WebSocket | null>(null);
  const [phase, setPhase] = useState<Phase>('idle');
  const [message, setMessage] = useState('');
  const [size, setSize] = useState({ cols: 80, rows: 24 });

  useEffect(() => {
    const el = host.current;
    if (!el) return;
    const t = new XTerm({
      fontFamily: getComputedStyle(el).fontFamily,
      cursorBlink: true,
      scrollback: 5000,
      minimumContrastRatio: 4.5,
      theme: theme(el),
      // Guest output must not open URLs; OSC 52 clipboard and title changes are ignored by default.
      linkHandler: { activate: () => undefined },
      disableStdin: true,
    });
    const fit = new FitAddon();
    t.loadAddon(fit);
    t.open(el);
    term.current = t;

    const enc8 = new TextEncoder();
    const subs = [
      t.onData((d) => sendBytes(sock.current, enc8.encode(d))),
      // onBinary carries raw bytes (e.g. legacy mouse reports) as a latin-1 string.
      t.onBinary((d) => sendBytes(sock.current, Uint8Array.from(d, (c) => c.charCodeAt(0) & 0xff))),
      t.onResize(({ cols, rows }) => {
        setSize({ cols, rows });
        const ws = sock.current;
        if (ws?.readyState === WebSocket.OPEN) ws.send(JSON.stringify({ type: 'resize', cols, rows }));
      }),
    ];

    let frame = 0;
    const refit = () => {
      cancelAnimationFrame(frame);
      frame = requestAnimationFrame(() => {
        if (el.clientWidth > 0 && el.clientHeight > 0) fit.fit();
      });
    };
    const ro = new ResizeObserver(refit);
    ro.observe(el);
    refit();

    const retheme = () => {
      t.options.theme = theme(el);
    };
    const mo = new MutationObserver(retheme);
    mo.observe(document.documentElement, { attributes: true, attributeFilter: ['data-mode'] });

    return () => {
      cancelAnimationFrame(frame);
      ro.disconnect();
      mo.disconnect();
      subs.forEach((s) => s.dispose());
      const ws = sock.current;
      sock.current = null;
      ws?.close(1000);
      term.current = null;
      t.dispose();
    };
  }, []);

  const connect = () => {
    const t = term.current;
    if (!t || sock.current) return;
    let ws: WebSocket;
    try {
      ws = new WebSocket(socketUrl(id), PROTOCOL);
    } catch {
      setPhase('failed');
      setMessage('The browser could not open a WebSocket.');
      return;
    }
    ws.binaryType = 'arraybuffer';
    sock.current = ws;
    setPhase('connecting');
    setMessage('');
    let opened = false;

    ws.onopen = () => {
      // Browsers fail the handshake unless the server selects PROTOCOL.
      if (sock.current !== ws) return;
      opened = true;
      t.reset();
      t.options.disableStdin = false;
      ws.send(JSON.stringify({ type: 'resize', cols: t.cols, rows: t.rows }));
      setPhase('open');
      t.focus();
    };
    ws.onmessage = ({ data }) => {
      if (sock.current !== ws) return;
      if (data instanceof ArrayBuffer) t.write(new Uint8Array(data));
      else if (typeof data === 'string') t.write(data);
    };
    ws.onclose = (e) => {
      if (sock.current !== ws) return;
      sock.current = null;
      t.options.disableStdin = true;
      if (!opened) {
        setPhase('failed');
        void explain(id).then((m) => {
          if (!sock.current) setMessage(m);
        });
        return;
      }
      setPhase('closed');
      const reason = e.reason.slice(0, 160);
      setMessage(e.code === 1000 || e.code === 1005 ? reason || 'The shell exited.' : reason || `Connection lost (code ${e.code}).`);
    };
  };

  const disconnect = () => {
    const ws = sock.current;
    if (!ws) return;
    sock.current = null;
    ws.close(1000);
    if (term.current) term.current.options.disableStdin = true;
    setPhase('closed');
    setMessage('You disconnected. The shell was closed.');
  };

  const live = phase === 'open';
  const busy = phase === 'connecting';
  const status =
    phase === 'open'
      ? `Connected · ${size.cols}×${size.rows}`
      : phase === 'connecting'
        ? 'Connecting…'
        : phase === 'failed'
          ? 'Connection failed'
          : phase === 'closed'
            ? 'Disconnected'
            : 'Not connected';

  return (
    <LayerCard className="flex min-w-0 flex-col gap-3 p-4">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <span role="status" aria-label="Terminal connection">
          <Badge appearance="dot" variant={live ? 'success' : phase === 'failed' ? 'error' : 'neutral'}>
            {status}
          </Badge>
        </span>
        {live || busy ? (
          <Button size="sm" onClick={disconnect} icon={PlugsIcon}>Disconnect</Button>
        ) : phase !== 'idle' && (
          <Button variant="primary" size="sm" onClick={connect} icon={PlugIcon}>Reconnect</Button>
        )}
      </div>
      {message && (
        <Banner
          size="sm"
          variant={phase === 'failed' ? 'error' : 'secondary'}
          role={phase === 'failed' ? 'alert' : 'status'}
          description={message}
        />
      )}
      <div className="relative h-80 sm:h-112">
        <div ref={host} className={phase === 'idle' ? 'invisible h-full font-mono' : 'h-full font-mono'} aria-label="Terminal" />
        {phase === 'idle' && (
          <div className="absolute inset-0 grid place-items-center">
            <Empty
              size="sm"
              icon={<TerminalWindowIcon size={28} />}
              title="Open a shell"
              description="Start in this sandbox’s workspace. Leaving the Terminal tab ends the session."
              contents={<Button variant="primary" onClick={connect} icon={PlugIcon}>Connect</Button>}
            />
          </div>
        )}
      </div>
      {live && (
        <div className="flex flex-wrap justify-center gap-2 md:pointer-fine:hidden">
          {[KEYS.slice(0, 6), KEYS.slice(6)].map((group, i) => (
            <Toolbar key={i} size="sm" aria-label={i === 0 ? 'Terminal keys' : 'Arrow keys'}>
              {group.map((k) => (
                <Toolbar.Button
                  key={k.title}
                  aria-label={k.title}
                  // Keep focus and the mobile keyboard on the terminal.
                  onMouseDown={(e) => e.preventDefault()}
                  onClick={() => {
                    const t = term.current;
                    if (!t) return;
                    const seq = k.arrow ? `\x1b${t.modes.applicationCursorKeysMode ? 'O' : '['}${k.seq}` : k.seq;
                    sendBytes(sock.current, new TextEncoder().encode(seq));
                    t.focus();
                  }}
                >
                  {k.label}
                </Toolbar.Button>
              ))}
            </Toolbar>
          ))}
        </div>
      )}
    </LayerCard>
  );
}
