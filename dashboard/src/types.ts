export interface Mount {
  volume_id?: string;
  volume_name: string;
  mount_path: string;
  subdir?: string;
  read_only?: boolean;
  share?: string;
  state: string;
  code?: string;
}

export interface Sandbox {
  id: string;
  name: string;
  state: string;
  templateId: string;
  type: string;
  runtime: string;
  region: string;
  metadata: Record<string, unknown>;
  exposedPorts: number[];
  createdAt: string;
  startedAt?: string;
  expires_at?: string;
  autoResume: boolean;
  auto_stop_minutes: number;
  memory_saved: boolean;
  cpu: number;
  ramMb: number;
  diskGb: number;
  volume_mounts: Mount[];
  volume_mount_failures: Mount[];
}

export interface Page<T> {
  rows: T[];
  limit: number;
  offset: number;
  total: number;
  has_more: boolean;
}

export interface Diagnostics {
  backend: string;
  database: string;
  states: Record<string, number>;
  reserved: { sandboxes: number; cpu: number; memory_mb: number };
  limits: { sandboxes: number; cpu: number; memory_mb: number; disk_gb: number; volume_bytes: number };
}

export interface Region {
  region: string;
  label: string;
  gpuAvailable: boolean;
  api_url: string;
}

export interface Metrics {
  ts: string;
  state: string;
  cpu_count: number;
  mem_total_mb: number;
  disk_total_gb: number;
  created_at: string;
  started_at: string | null;
  last_activity_at: string | null;
  age_seconds: number;
  cpu_pct: number | null;
  mem_used_mb: number | null;
  mem_limit_mb: number | null;
  disk_used_mb: number | null;
}

export interface Logs {
  lines: string[];
  truncated: boolean;
}

export interface Proc {
  handle: string;
  pid: number;
  cmd: string[];
  pty: boolean;
  started_at: number;
  exited_at: number;
  stdout_len: number;
  stderr_len: number;
  running: boolean;
  exit_code: number | null;
  timed_out: boolean;
  signal?: number;
}

export interface ProcLogs {
  stdout: string;
  stderr: string;
  stdout_offset: number;
  stderr_offset: number;
  stdout_dropped: number;
  stderr_dropped: number;
  running: boolean;
  exit_code: number | null;
}

export interface Entry {
  name: string;
  size: number;
  is_dir: boolean;
  mode: number;
  mtime: number;
}

export interface Template {
  id: string;
  name: string;
  state: string;
  created_at: string;
  default_cpu?: number;
  default_ram_mb?: number;
  default_disk_gb?: number;
}
