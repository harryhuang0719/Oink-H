import type { Device } from '../devices/types';
import { tr } from '../i18n';
import type { DisplayAccess } from './api';

export type ExtendScreenStatus = 'checking' | 'supported' | 'unsupported' | 'unavailable';
export interface DisplayControls {
  role: 'source' | 'viewer';
  status: ReadonlyMap<string, ExtendScreenStatus>;
  active: ReadonlySet<string>;
  pending: string | null;
  connecting?: string;
  needsRecording: boolean;
  paused: boolean;
  start(id: string): void;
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
  if (device.os !== (viewer ? 'mac' : 'win')) return null;
  if (display.active.has(id)) return {
    label: tr('停止扩展屏'), disabled: false, stop: true, run: () => display.stop(id),
    connecting: display.connecting === id,
    restore: viewer && display.connecting !== id ? () => display.restore(id) : undefined,
  };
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
  return { label, hint, disabled, stop: false, run: () => display.start(id) };
}
