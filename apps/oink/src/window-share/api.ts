import { call } from '../api/client';
import { transport } from '../api/transport';
import type { PresentedRate } from './presented';
import type { DisplayCommand, DisplayPerformance, NativeStatus, ViewerBounds, ViewerTransport, WindowSceneAction, WindowSceneReport, WindowSession, WindowTile, WindowTransfer } from './types';

export interface DisplayAccess { peer: string; scope: string; allowed: boolean }
export interface ResolutionRequest {
  session_id: string;
  generation: number;
  epoch: number;
  resolution: ViewerTransport;
}

export const windowShare = {
  access: () => call<DisplayAccess[]>('window_display_access'),
  setAccess: (peer: string, scope: string, allowed: boolean) =>
    call<DisplayAccess[]>('set_window_display_access', { peer, scope, allowed }),
  /** Paired devices that can show this Mac's extended display. */
  peers: () => call<string[]>('window_share_peers'),
  sources: () => call<string[]>('window_share_sources'),
  request: (peer: string) => call<WindowSession>('window_share_request', { peer }),
  /** Opens an empty extended display shown on `peer`. */
  start: (peer: string) => call<WindowSession>('window_share_start', { peer }),
  startSeparate: (peer: string) => call<WindowSession>('window_share_start_separate', { peer }),
  control: (sessionId: string, command: DisplayCommand) =>
    call<null>('window_display_control', { session_id: sessionId, command }),
  performance: (sessionId: string) => call<DisplayPerformance>('window_display_performance', { session_id: sessionId }),
  moveActive: (sessionId: string) => call<WindowTransfer>('window_move_active', { session_id: sessionId }),
  snapActive: (sessionId: string, tile: WindowTile) => call<{ adjusted: boolean }>('window_snap_active', { session_id: sessionId, tile }),
  scenes: (sessionId: string, action: WindowSceneAction) => call<WindowSceneReport>('window_scenes', { session_id: sessionId, action }),
  sessions: () => call<WindowSession[]>('window_share_sessions'),
  stop: (sessionId: string) => call<null>('window_share_stop', { session_id: sessionId }),
};

const generation = () => (window as Window & { __OINK_WINDOW_GENERATION__?: number }).__OINK_WINDOW_GENERATION__ ?? 0;
export const viewer = {
  /** `native` is set when the window shows the stream itself and has already answered the offer. */
  attach: (initialResolution?: ViewerTransport, transportEpoch?: number) => transport.shell<{
    session: WindowSession; language: string; native?: NativeStatus | null;
    pinned: boolean; fullscreen: boolean;
    control_epoch?: number;
    resolution_request?: ResolutionRequest | null;
  }>(
    'viewer_attach', { generation: generation(), initialResolution, transportEpoch }),
  answer: (sdp: string, transportEpoch?: number) => transport.shell<void>('viewer_answer', { generation: generation(), sdp, transportEpoch }),
  interrupted: (transportEpoch: number) => transport.shell<void>('viewer_interrupted', { generation: generation(), transportEpoch }),
  bounds: (bounds: ViewerBounds) => transport.shell<void>('viewer_bounds', { generation: generation(), bounds }),
  stop: (closeWindow = true, transportEpoch?: number) => transport.shell<void>('viewer_stop', { generation: generation(), closeWindow, transportEpoch }),
  minimize: () => transport.shell<void>('viewer_minimize', { generation: generation() }),
  restore: (sessionId: string) => transport.shell<void>('viewer_restore', { sessionId }),
  fullscreen: (fullscreen: boolean) => transport.shell<void>('viewer_fullscreen', { generation: generation(), fullscreen }),
  pin: (pinned: boolean, transportEpoch: number) =>
    transport.shell<boolean>('viewer_pin', { generation: generation(), transportEpoch, pinned }),
  stats: (rate: PresentedRate) => transport.shell<void>('viewer_stats', { generation: generation(), rate }),
  performance: () => transport.shell<DisplayPerformance>('viewer_performance', { generation: generation() }),
};
