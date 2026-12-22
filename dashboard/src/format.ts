const num = new Intl.NumberFormat();

export function count(n: number): string {
  return num.format(n);
}

export function bytes(n: number): string {
  if (!Number.isFinite(n)) return '—';
  if (n < 1024) return `${n} B`;
  const units = ['KiB', 'MiB', 'GiB', 'TiB'];
  let v = n / 1024;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i++;
  }
  return `${v < 10 ? v.toFixed(1) : Math.round(v)} ${units[i]}`;
}

export function mib(n: number): string {
  return n >= 1024 ? `${+(n / 1024).toFixed(n % 1024 ? 1 : 0)} GiB` : `${Math.round(n)} MiB`;
}

export function resources(cpu: number, ramMb: number, diskGb: number): string {
  const parts = [];
  if (cpu) parts.push(`${cpu} vCPU`);
  if (ramMb) parts.push(mib(ramMb));
  if (diskGb) parts.push(`${diskGb} GB`);
  return parts.join(' · ') || 'Host limits';
}

const rtf = new Intl.RelativeTimeFormat(undefined, { numeric: 'auto', style: 'short' });

export function relative(iso: string | number | undefined | null): string {
  if (iso === undefined || iso === null || iso === '') return '—';
  const t = typeof iso === 'number' ? iso : Date.parse(iso);
  if (!Number.isFinite(t)) return '—';
  const s = Math.round((t - Date.now()) / 1000);
  const a = Math.abs(s);
  if (a < 45) return s <= 0 ? 'just now' : 'in a few seconds';
  if (a < 3600) return rtf.format(Math.round(s / 60), 'minute');
  if (a < 86400) return rtf.format(Math.round(s / 3600), 'hour');
  if (a < 86400 * 30) return rtf.format(Math.round(s / 86400), 'day');
  return new Date(t).toLocaleDateString(undefined, { dateStyle: 'medium' });
}

export function absolute(iso: string | number | undefined | null): string {
  if (iso === undefined || iso === null || iso === '') return '';
  const t = typeof iso === 'number' ? iso : Date.parse(iso);
  return Number.isFinite(t) ? new Date(t).toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'medium' }) : '';
}

export function duration(seconds: number): string {
  if (seconds < 60) return `${Math.max(0, Math.floor(seconds))}s`;
  const m = Math.floor(seconds / 60);
  if (m < 60) return `${m}m`;
  const h = Math.floor(m / 60);
  if (h < 48) return `${h}h ${m % 60}m`;
  return `${Math.floor(h / 24)}d ${h % 24}h`;
}

export function mode(m: number, dir: boolean): string {
  const r = (b: number) => (m & b ? 'r' : '-');
  const w = (b: number) => (m & b ? 'w' : '-');
  const x = (b: number) => (m & b ? 'x' : '-');
  return `${dir ? 'd' : '-'}${r(256)}${w(128)}${x(64)}${r(32)}${w(16)}${x(8)}${r(4)}${w(2)}${x(1)}`;
}

export function label(state: string): string {
  return state ? state[0].toUpperCase() + state.slice(1) : 'Unknown';
}
