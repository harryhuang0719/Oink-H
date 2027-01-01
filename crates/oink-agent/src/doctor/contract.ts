export type DoctorAction = { kind: 'check' | 'recent'; peer?: string | null };
export type DoctorMode = 'shared' | 'local' | 'disabled' | null;
export type DoctorPermission = {
  kind: 'accessibility' | 'input_monitoring' | 'local_network' | 'audio_capture' | 'microphone' | 'screen_recording' | 'firewall' | 'system_service';
  state: 'Granted' | 'Denied' | 'NotDetermined' | 'NotApplicable' | 'NotGranted';
  required: boolean;
};
export type DoctorStatus = 'ok' | 'warning' | 'unknown' | 'stale' | 'insufficient' | 'idle' | 'paused';
export type DoctorStage = 'network' | 'capture' | 'encode' | 'send' | 'receive' | 'decode' | 'present' | 'input_to_present';
// Thresholds apply to observed intervals, not inferred per-frame latency:
// RTT >=80 ms, adjacent change >=20 ms, direct loss >=2% (>=2 of >=40 packets).
// Stage means >=25 ms, queue peak >=50 ms, >=3 dropped pictures per report,
// >=10% gaps >25 ms at high cadence, sent <75% of measured active demand,
// matched input mean minus clock uncertainty >=100 ms.
export type DoctorReason = 'reconnect' | 'loss' | 'jitter' | 'high_rtt' | 'capture_gaps' | 'slow_capture' | 'slow_encode' | 'low_send' | 'slow_receive' | 'queue' | 'slow_decode' | 'slow_present' | 'dropped' | 'slow_input';
// All metrics are measured, never inferred zeroes. Rows with no observations have no metrics.
export type DoctorMetric = {
  kind: 'rtt' | 'jitter' | 'loss' | 'reconnects' | 'fresh_fps' | 'capture_gaps' | 'callback' | 'encode' | 'sent_fps' | 'target_fps' | 'receive' | 'queue' | 'decode' | 'present' | 'presented_fps' | 'dropped' | 'receive_to_present' | 'input_to_present' | 'uncertainty';
  value: number;
  unit: 'ms' | 'fps' | 'percent' | 'count';
  // RTT may have both latest and max; queue is the peak wait. Loss is a window ratio.
  statistic: 'max' | 'min' | 'total' | 'latest';
};
export type DoctorFinding = {
  stage: DoctorStage;
  status: DoctorStatus;
  reasons: DoctorReason[];
  // Distinct Pongs, sampled interval reports, or actual matched inputs (not polls).
  samples: number;
  age_ms: number | null;
  metrics: DoctorMetric[];
};
export type DoctorSnapshot = {
  peer: string | null;
  online: boolean;
  local_version: string;
  peer_version: string | null;
  direct_recheck: boolean | null;
  direct_drop: boolean | null;
  path: 'direct' | 'relay' | null;
  bulk_available: boolean | null;
  paused: boolean;
  peer_paused: boolean | null;
  emergency: boolean;
  settling: boolean;
  secure_input: boolean;
  alerts: number;
  capture_active: boolean | null;
  local_mouse: DoctorMode;
  local_keyboard: DoctorMode;
  peer_mouse: DoctorMode;
  peer_keyboard: DoctorMode;
  sharing: 'not_sharing' | 'establishing' | 'active';
  permissions: DoctorPermission[];
  file_provider: 'unsupported' | 'checking' | 'unregistered' | 'not_enabled' | 'available' | 'disconnected' | 'error';
  login: 'enabled' | 'disabled' | 'requires_approval' | 'unavailable' | null;
  window_seconds: number;
  network: DoctorFinding;
  // null for check, all display stages for recent, including unavailable ones.
  recent: DoctorFinding[] | null;
};
