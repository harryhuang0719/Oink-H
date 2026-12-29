import { isReconnecting, type DisplaySession } from '../arrange/extensions';
import type { Device } from '../devices/types';
import { tr } from '../i18n';
import type { DisplayAccess } from './api';
import type { DisplayCommand, ViewerTransport, WindowSceneAction, WindowTile } from './types';
import { sourceGeneration, usableSource, type WindowTools } from './useWindowTools';

export const fixedResolutions = {
  fixed_800p: { width: 1280, height: 800, scale: 1 },
  fixed_1000p: { width: 1600, height: 1000, scale: 1 },
  fixed_1200p: { width: 1920, height: 1200, scale: 1 },
  fixed_1600p: { width: 2560, height: 1600, scale: 2 },
  fixed_1800p: { width: 2880, height: 1800, scale: 2 },
} as const satisfies Record<Exclude<ViewerTransport, 'follow'>, { width: number; height: number; scale: number }>;

type ResolutionOption = { value: ViewerTransport; label: string };
const fixedOptions: ResolutionOption[] = [];
const enhancedOptions: ResolutionOption[] = [];
for (const value of Object.keys(fixedResolutions) as Array<keyof typeof fixedResolutions>) {
  const { width, height, scale } = fixedResolutions[value];
  const size = `${width} × ${height}${scale === 2 ? ' · HiDPI' : ''}`;
  const standard = { value, label: `${size} · 30 fps` };
  fixedOptions.push(standard);
  enhancedOptions.push(scale === 2 ? { value, label: `${size} · ≤ 60 fps` } : standard);
}

export function adaptiveResolution(value: ViewerTransport) {
  return value === 'follow' || fixedResolutions[value].scale === 2;
}

export function resolutionOptions(enhanced = false): ResolutionOption[] {
  return [...(enhanced ? enhancedOptions : fixedOptions), { value: 'follow', label: `${tr('跟随窗口')} · ≤ 60 fps` }];
}

export function dockHint() {
  return tr('扩展屏正在使用 Windows 的位置。如需调整布局，请先停止扩展屏，再在 Mac 的设备菜单中选择“作为独立屏幕开启”。');
}

export type ExtendScreenStatus = 'checking' | 'supported' | 'unsupported' | 'unavailable';
export interface DisplayControls extends WindowTools {
  role: 'source' | 'viewer';
  status: ReadonlyMap<string, ExtendScreenStatus>;
  active: ReadonlySet<string>;
  pending: string | null;
  needsRecording: boolean;
  paused: boolean;
  live: { localDeviceId?: string; sessions: readonly DisplaySession[] };
  preview?: boolean;
  sourceId?: string;
  start(id: string, separate?: boolean): void;
  control(sessionId: string, command: DisplayCommand): void;
  stop(id: string): void;
  restore(id: string): void;
  grants: readonly DisplayAccess[];
  saving: string | null;
  setAccess(row: DisplayAccess): void;
}

/** Cards and context menus must agree about direction, peer, and active session. */
export function displayAction(device: Device, display?: DisplayControls) {
  if (!display || device.group === 'self') return null;
  const { id, name } = device;
  const viewer = display.role === 'viewer';
  if (display.active.has(id)) {
    const current = display.live.sessions.find(s => s.display && s.peer === id && s.direction === display.role);
    const reconnecting = current && isReconnecting(current, device);
    const session = device.group === 'online' && current?.state === 'ready' ? current : undefined;
    const workspace = session?.workspace;
    const switchDesktop = session && workspace ? {
      label: workspace.visible ? tr('切回 Windows') : tr('返回扩展屏'),
      run: () => display.control(session.id, { kind: 'show', visible: !workspace.visible }),
    } : viewer && session ? { label: tr('返回扩展屏'), run: () => display.restore(id) } : undefined;
    const resolution = session && workspace ? {
      value: workspace.resolution,
      enhanced: workspace.enhanced,
      change: (value: ViewerTransport) => display.control(session.id, { kind: 'resolution', resolution: value }),
    } : undefined;
    const move = !viewer && session && session.id === display.sourceId && !display.paused && usableSource(session, device) ? {
      label: tr('移动前台窗口'), disabled: display.moving, generation: sourceGeneration(session),
      run: () => display.moveActive(session.id),
      snap: (tile: WindowTile) => display.snapActive(session.id, tile),
      scenes: (action: WindowSceneAction) => display.scenes(session.id, action),
    } : undefined;
    return {
      label: tr('停止扩展屏'), disabled: false, stop: true, run: () => display.stop(id),
      reconnecting, connecting: current?.state === 'connecting', switchDesktop, resolution, session, move,
    };
  }
  if (device.os !== (viewer ? 'mac' : 'win')) return null;
  if (device.group === 'offline' && device.offlineReason !== 'protocol_incompatible') return null;
  const status = device.group === 'offline' ? 'unsupported' : display.status.get(id);
  const label = status === 'unsupported' ? (viewer ? tr('请在 Mac 上更新 Oink-H') : tr('请在 Windows 上更新 Oink-H'))
    : status === 'unavailable' ? tr('扩展屏暂不可用')
    : status !== 'supported' ? tr('正在检查扩展屏支持…')
    : device.paused || display.paused ? tr('共享已暂停')
    : display.pending === id ? tr('正在连接扩展屏…')
    : viewer ? tr('请求扩展屏') : tr('开启扩展屏');
  const disabled = status !== 'supported' || !!device.paused || display.paused || !!display.pending || !!display.active.size;
  const hint = display.active.size ? tr('已有扩展屏正在使用，请先停止当前扩展。')
    : disabled ? label : viewer ? tr('显示「{0}」的扩展桌面', name)
    : display.needsRecording ? tr('扩展屏需要屏幕录制权限')
    : tr('当前只有 Mac 能提供扩展桌面。拖入的窗口会显示在「{0}」上。', name);
  return { label, hint, disabled, stop: false, run: () => display.start(id),
    separate: !viewer && !disabled ? () => display.start(id, true) : undefined };
}
