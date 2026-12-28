// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { OinkProvider, toast } from 'oink-ui';
import { api } from '../api/client';
import { agent } from '../api/store';
import { DeviceList } from '../devices/DeviceList';
import type { Device } from '../devices/types';
import { setLanguage } from '../i18n';
import { viewer, windowShare } from './api';
import type { WindowSession } from './types';
import { useDisplayWorkspace } from './useDisplayWorkspace';

const mac: Device = {
  id: 'a'.repeat(64), name: 'Studio', os: 'mac', group: 'self', ip: '', port: 0, latency: null, lastSeen: null,
  cursor: 'local', screen: 'shared', mouse: 'shared', keyboard: 'shared', clipboard: 'shared',
  speaker: { mode: 'unused', muted: false, volume: 50 }, gameMode: null,
};
const win: Device = { ...mac, id: 'b'.repeat(64), group: 'online', os: 'win' };
const old: Device = { ...win, id: 'c'.repeat(64) };
const access = { peer: win.id, scope: 'd'.repeat(64), allowed: false };
const rect = { x: 0, y: 1080, width: 1920, height: 1200 };
const session: WindowSession = {
  id: '1'.repeat(32), direction: 'source', state: 'ready', peer: win.id, display: true, source_display_key: 'extra',
  source_window: { id: 1, pid: 0, app_name: mac.name, title: 'Desktop', rect },
  geometry: { revision: 1, rect, width: 1920, height: 1200 }, offer_sdp: null, error: null,
};
const incoming: WindowSession = { ...session, peer: mac.id, direction: 'viewer' };
function Cards({ windows = false, denied = false }) {
  const devices: Device[] = windows ? [{ ...mac, group: 'online' }, { ...win, group: 'self' }] : [mac, win, old];
  const display = useDisplayWorkspace(true, windows ? 'win' : 'mac', devices,
    [{ kind: 'screen_recording', state: denied ? 'NotGranted' : 'Granted', required: false }]);
  return <OinkProvider><DeviceList devices={devices} display={display} selectedId={windows ? mac.id : win.id}
    onSelect={vi.fn()} collapsed={false}/></OinkProvider>;
}
beforeEach(() => {
  setLanguage('zh-Hans');
  vi.stubGlobal('matchMedia', () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
  vi.spyOn(windowShare, 'peers').mockResolvedValue([win.id]);
  vi.spyOn(windowShare, 'sources').mockResolvedValue([mac.id]);
  vi.spyOn(windowShare, 'sessions').mockResolvedValue([]);
  vi.spyOn(windowShare, 'access').mockResolvedValue([access]);
  vi.spyOn(windowShare, 'setAccess').mockResolvedValue([{ ...access, allowed: true }]);
  vi.spyOn(windowShare, 'start').mockResolvedValue(session);
  vi.spyOn(windowShare, 'request').mockResolvedValue(incoming);
  vi.spyOn(windowShare, 'stop').mockResolvedValue(null);
  vi.spyOn(viewer, 'restore').mockResolvedValue();
  vi.spyOn(api, 'requestPermission').mockResolvedValue(null);
  vi.spyOn(agent, 'refresh').mockResolvedValue(undefined);
});
afterEach(() => { cleanup(); toast.dismiss(); vi.restoreAllMocks(); vi.unstubAllGlobals(); setLanguage('en'); });

it('starts only the targeted PC, keeps old versions disabled and stops by session without granting future requests', async () => {
  const { container } = render(<Cards/>);
  const card = within(container.querySelector<HTMLElement>(`[data-ctx="device:${win.id}"]`)!);
  const start = await card.findByRole('button', { name: '开启扩展屏' });
  const permission = card.getByRole('switch') as HTMLInputElement;
  expect(permission.checked).toBe(false);
  const update = screen.getByRole('button', { name: '请在 Windows 上更新 Oink-H' }) as HTMLButtonElement;
  expect(update.disabled).toBe(true);
  fireEvent.click(update);
  expect(windowShare.start).not.toHaveBeenCalled();
  await act(async () => { fireEvent.click(start); });
  expect(windowShare.start).toHaveBeenCalledExactlyOnceWith(win.id);
  act(() => agent.receive({ type: 'window_share', data: { session } }));
  await act(async () => { fireEvent.click(card.getByRole('button', { name: '停止扩展屏' })); });
  expect(windowShare.stop).toHaveBeenCalledExactlyOnceWith(session.id);
  expect(windowShare.setAccess).not.toHaveBeenCalled();
  fireEvent.click(permission);
  await waitFor(() => expect(permission.checked).toBe(true));
  expect(windowShare.setAccess).toHaveBeenCalledExactlyOnceWith(win.id, access.scope, true);
});

it('offers recording only after pressing start and never starts on a later permission refresh', async () => {
  const prompt = vi.spyOn(toast, 'warning');
  const { rerender } = render(<Cards denied/>);
  const start = await screen.findByRole('button', { name: '开启扩展屏' });
  expect(prompt).not.toHaveBeenCalled();
  fireEvent.click(start);
  expect(prompt).toHaveBeenCalledWith(expect.objectContaining({ title: '扩展屏需要屏幕录制权限' }));
  expect(api.requestPermission).not.toHaveBeenCalled();
  rerender(<Cards/>);
  expect(windowShare.start).not.toHaveBeenCalled();
});

it('requests on Windows, restores the same viewer without a new request and can stop from the card', async () => {
  render(<Cards windows/>);
  const request = await screen.findByRole('button', { name: '请求扩展屏' });
  expect(screen.queryByRole('switch')).toBeNull();
  expect(windowShare.request).not.toHaveBeenCalled();
  await act(async () => { fireEvent.click(request); });
  act(() => agent.receive({ type: 'window_share', data: { session: { ...incoming, state: 'connecting' } } }));
  expect(screen.queryByRole('button', { name: '返回扩展屏' })).toBeNull();
  expect(screen.getByRole('button', { name: '停止扩展屏' })).toBeTruthy();
  act(() => agent.receive({ type: 'window_share', data: { session: incoming } }));
  fireEvent.click(screen.getByRole('button', { name: '返回扩展屏' }));
  expect(viewer.restore).toHaveBeenCalledExactlyOnceWith(incoming.id);
  expect(windowShare.request).toHaveBeenCalledExactlyOnceWith(mac.id);
  expect(windowShare.start).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole('button', { name: '停止扩展屏' }));
  expect(windowShare.stop).toHaveBeenCalledExactlyOnceWith(incoming.id);
});
