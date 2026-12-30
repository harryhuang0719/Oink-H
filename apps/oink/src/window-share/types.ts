export interface WindowRect { x: number; y: number; width: number; height: number }
export interface SharedWindow {
  id: number;
  pid: number;
  app_name: string;
  title: string;
  rect: WindowRect;
}
export interface WindowGeometry {
  revision: number;
  rect: WindowRect;
  width: number;
  height: number;
  rtp_timestamp?: number | null;
}
export interface WindowSession {
  id: string;
  peer: string;
  source_window: SharedWindow;
  geometry: WindowGeometry;
  direction: 'source' | 'viewer';
  state: 'connecting' | 'ready' | 'reconnecting' | 'closed' | 'failed';
  offer_sdp: string | null;
  error: string | null;
  /** The source Mac's whole extended display; false for one window from an older Mac. */
  display: boolean;
  /** System display UUID on the desktop source, valid for this live session only. */
  source_display_key?: string | null;
  workspace?: DisplayWorkspace | null;
}
export interface ViewerBounds {
  rect: WindowRect;
  viewport_width: number;
  viewport_height: number;
  geometry_revision: number;
  media_ready: boolean;
  /** The whole picture area in CSS pixels; the Mac's extended display follows it. */
  stage_width: number;
  stage_height: number;
  /** Bottom controls covering the stage in full screen, in CSS pixels. */
  overlay_height: number;
  transport: ViewerTransport;
  control_epoch?: number;
  sequence?: number;
}
/**
 * The native picture of a session that the viewer window receives and shows
 * itself, in place of this page's receiver and video element.
 */
export interface NativeStatus {
  transport_epoch?: number;
  transport_error?: boolean;
  /** Counts the changes; statuses can arrive out of order, and the highest one is current. */
  sequence: number;
  /** A picture has been presented. */
  playing: boolean;
  /** The geometry revision the presented picture belongs to, 0 if none. */
  presented_revision: number;
  /** Why presentation ended. */
  error: string | null;
}
/** First use: 1920×1200/30. Adaptive HiDPI and Follow have a 60 fps ceiling. */
export type ViewerTransport = 'fixed_800p' | 'fixed_1000p' | 'fixed_1200p' | 'fixed_1600p' | 'fixed_1800p' | 'follow';
export type DisplayCommand = { kind: 'show'; visible: boolean } | { kind: 'resolution'; resolution: ViewerTransport };
export interface DisplayWorkspace {
  enhanced?: boolean;
  transport_epoch?: number;
  visible: boolean;
  resolution: ViewerTransport;
  docked_to: string | null;
}
export type WindowTransfer = 'sent' | 'returned';
export type WindowTile = 'left' | 'right' | 'fill';
export type WindowLayout = 'halves' | 'grid' | 'primary';
export interface WindowCandidate {
  /** Opaque, single-snapshot reference. Never a native window ID. */
  token: string;
  app: string;
  ordinal: number;
}
export type WindowSceneAction =
  | { kind: 'list' | 'undo' | 'candidates' }
  | { kind: 'arrange'; layout: WindowLayout; tokens: string[] }
  | { kind: 'save'; name: string }
  | { kind: 'rename'; id: string; name: string }
  | { kind: 'apply' | 'apply_by_app' | 'update' | 'delete'; id: string };
export interface WindowScene {
  id: string;
  name: string;
  windows: number;
  screens: number;
}
export interface WindowSceneReport {
  available: boolean;
  scenes: WindowScene[];
  can_undo: boolean;
  candidates?: WindowCandidate[];
  matched_by_app?: number;
  /** Includes windows whose size was adjusted. */
  applied: number;
  adjusted: number;
  skipped: number;
}
export type DisplayPace = 'steady' | 'idle' | 'network' | 'viewer' | 'encoder';
/** Shares the encoder sample's time window and geometry revision. */
export interface CaptureSample {
  panel_hz: number | null;
  fresh_fps_x10: number;
  submitted_fps_x10: number;
  repeat_fps_x10: number;
  interval_us: number | null;
  intervals: number;
  gaps_over_25ms: number;
  callback_us: number | null;
}
export interface EncoderSample {
  revision: number;
  sent_fps_x10: number;
  target_fps: number;
  encode_us: number | null;
  bitrate_kbps: number;
  reason: DisplayPace;
  capture?: CaptureSample | null;
}
/** Native receiver breakdown for the same window as the presentation rate. */
export interface DeliverySample {
  receive_us: number | null;
  queue_us: number | null;
  queue_max_us: number | null;
  superseded: number;
  refresh_hz: number | null;
}
export interface ViewerSample {
  revision: number;
  presented_fps_x10: number;
  decode_us: number | null;
  present_us: number | null;
  receive_to_present_us: number | null;
  dropped: number;
  overloaded: boolean;
  delivery?: DeliverySample | null;
}
export interface InputLatency {
  revision: number;
  input_to_present_us: number;
  uncertainty_us: number;
  samples: number;
  source: WindowSession['direction'];
}
export type TimingStage = 'waiting_input' | 'outside_display' | 'waiting_delivery' | 'waiting_capture'
  | 'waiting_presentation' | 'clock_uncertain' | 'unmatched' | 'measuring' | 'waiting_peer' | 'waiting_anchor';
/** Recent activity only. A null counter is unavailable, not an observed zero. */
export interface TimingDiagnostics {
  revision: number;
  stage: TimingStage;
  mac_inputs: number | null;
  windows_inputs: number | null;
  delivered_inputs: number | null;
  fresh_frames: number | null;
  presented_frames: number | null;
  matched_samples: number | null;
}
export interface DisplayPerformance {
  latency?: InputLatency | null;
  timing?: TimingDiagnostics | null;
  encoder: EncoderSample | null;
  viewer: ViewerSample | null;
  rtt_ms: number | null;
}
export type WindowShareEvent = { type: 'window_share'; data: { session: WindowSession } };

/** Return the actual picture rectangle, excluding object-fit letterboxing. */
export function pictureRect(box: WindowRect, width: number, height: number): WindowRect | null {
  if (![box.x, box.y, box.width, box.height, width, height].every(Number.isFinite)
      || box.width <= 0 || box.height <= 0 || width <= 0 || height <= 0) return null;
  const scale = Math.min(box.width / width, box.height / height);
  const w = width * scale, h = height * scale;
  return { x: box.x + (box.width - w) / 2, y: box.y + (box.height - h) / 2, width: w, height: h };
}

/** RTP's 32-bit clock wraps; an older frame must not unlock new source geometry. */
export function frameMatchesGeometry(geometry: WindowGeometry, frame: { width: number; height: number; rtpTimestamp?: number }): boolean {
  const anchor = geometry.rtp_timestamp;
  const timestamp = frame.rtpTimestamp;
  if (anchor === null || anchor === undefined || timestamp === undefined
      || !Number.isInteger(anchor) || !Number.isInteger(timestamp)
      || anchor < 0 || anchor > 0xffffffff || timestamp < 0 || timestamp > 0xffffffff) return false;
  return frame.width === geometry.width && frame.height === geometry.height
    && ((timestamp - anchor) >>> 0) < 0x80000000;
}

/** The more recent of two native statuses. */
export function newerNativeStatus(current: NativeStatus | null, next: NativeStatus): NativeStatus {
  return current && current.sequence >= next.sequence ? current : next;
}
