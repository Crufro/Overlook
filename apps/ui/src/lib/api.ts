export type RecordingMode = 'continuous' | 'motion_only' | 'continuous_plus_alerts' | 'off';
export type CameraStatus = 'connecting' | 'online' | 'degraded' | 'offline' | 'disabled';

export interface CameraCapabilities {
  ptz: boolean;
  zoom: boolean;
  light: boolean;
  onvif_profile_token?: string | null;
  presets: { token: string; name: string }[];
}

export interface CameraConfig {
  id: string;
  name: string;
  enabled: boolean;
  vendor?: string | null;
  main_rtsp_url: string;
  sub_rtsp_url?: string | null;
  username?: string | null;
  password?: string | null;
  onvif_url?: string | null;
  recording_mode: RecordingMode;
  direct_to_disk: boolean;
  audio_enabled: boolean;
  capabilities?: CameraCapabilities;
  zones: unknown[];
  groups: string[];
}

export interface CameraTelemetry {
  camera_id: string;
  status: CameraStatus;
  fps: number;
  bitrate_kbps: number;
  width: number;
  height: number;
  codec: string;
  dropped_frames: number;
  last_frame_at?: string | null;
  last_error?: string | null;
  auth_failed?: boolean;
}

export interface RecordingSegment {
  id: string;
  camera_id: string;
  file_path: string;
  start_time: string;
  end_time?: string | null;
  duration_ms: number;
  size_bytes: number;
  codec: string;
  width: number;
  height: number;
  tier: string;
  locked?: boolean;
}

export interface DetectionEvent {
  id: string;
  camera_id: string;
  timestamp: string;
  duration_ms: number;
  label: string;
  confidence: number;
  zone_id?: string | null;
  thumbnail_path?: string | null;
  clip_segment_id?: string | null;
}

export interface AuthStatus {
  has_pin: boolean;
  require_pin_on_boot: boolean;
  require_pin_for_locked_clips: boolean;
  require_pin_for_bulk_delete: boolean;
}

export interface OverlookConfig {
  server: {
    bind_addr: string;
    port: number;
    web_ui_enabled: boolean;
    auth_required: boolean;
  };
  storage: {
    data_dir: string;
    hot_dir: string;
    cold_dir?: string | null;
    max_hot_gb: number;
    max_cold_gb: number;
    segment_seconds: number;
    pre_trigger_seconds: number;
  };
  ai: {
    enabled: boolean;
    accelerator: string;
    model_path?: string | null;
    min_confidence: number;
    max_fps: number;
  };
  active_profile: string;
  cameras: CameraConfig[];
  providers: Record<string, unknown>[];
}

export const API_BASE = '/api';

async function req<T>(path: string, init?: RequestInit): Promise<T> {
  const res = await fetch(`${API_BASE}${path}`, {
    headers: { 'Content-Type': 'application/json', ...(init?.headers ?? {}) },
    ...init
  });
  if (!res.ok) {
    throw new Error((await res.text()) || res.statusText);
  }
  if (res.status === 204 || res.headers.get('content-length') === '0') return undefined as T;
  const ct = res.headers.get('content-type') ?? '';
  if (!ct.includes('application/json')) return undefined as T;
  return res.json();
}

export const api = {
  authStatus: () => req<AuthStatus>('/auth/status'),
  verifyPin: (pin: string) =>
    req<{ ok: boolean }>('/auth/verify', { method: 'POST', body: JSON.stringify({ pin }) }),
  getConfig: () => req<OverlookConfig>('/config'),
  saveConfig: (cfg: OverlookConfig) =>
    req<OverlookConfig>('/config', { method: 'PUT', body: JSON.stringify(cfg) }),
  getTelemetry: () => req<CameraTelemetry[]>('/telemetry'),
  upsertCamera: (cam: CameraConfig) =>
    req<CameraConfig>('/cameras', { method: 'POST', body: JSON.stringify(cam) }),
  deleteCamera: (id: string) =>
    req<void>(`/cameras/${encodeURIComponent(id)}`, { method: 'DELETE' }),
  sendPtz: (
    id: string,
    body: { action: string; pan?: number; tilt?: number; zoom?: number; on?: boolean; token?: string }
  ) => req<void>(`/cameras/${encodeURIComponent(id)}/ptz`, { method: 'POST', body: JSON.stringify(body) }),
  getSegments: (cameraId?: string) =>
    req<RecordingSegment[]>(
      cameraId ? `/segments?camera_id=${encodeURIComponent(cameraId)}` : '/segments'
    ),
  lockSegments: (ids: string[], locked: boolean, pin?: string) =>
    req<{ updated: number }>('/segments/lock', {
      method: 'POST',
      body: JSON.stringify({ ids, locked, pin: pin ?? null })
    }),
  deleteSegments: (ids: string[], pin?: string) =>
    req<{ deleted: number; skipped_locked: number }>('/segments/delete', {
      method: 'POST',
      body: JSON.stringify({ ids, pin: pin ?? null })
    }),
  getEvents: (label?: string) =>
    req<DetectionEvent[]>(label ? `/events?label=${encodeURIComponent(label)}` : '/events')
};
