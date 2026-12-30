// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { OinkProvider } from 'oink-ui';
import { afterEach, beforeAll, it, expect, vi } from 'vitest';
import { DeviceList } from '../devices/DeviceList';
import type { Device } from '../devices/types';
import { setLanguage } from '../i18n';
import { LocalNetworkHelp } from './LocalNetworkHelp';

beforeAll(() => {
  Object.defineProperty(window, 'matchMedia', { value: () => ({ matches: false, addEventListener() {}, removeEventListener() {} }) });
});
afterEach(() => { cleanup(); vi.useRealTimers(); setLanguage('en'); });

const pc: Device = { id: 'remote', name: 'PC', os: 'win', group: 'offline', offlineReason: 'address_stale',
  ip: '', port: 0, latency: null, lastSeen: null, cursor: 'remote', screen: 'shared', mouse: 'shared', keyboard: 'shared',
  clipboard: 'shared', speaker: { mode: 'unused', muted: false, volume: 55 }, gameMode: 'auto' };

it('points a blocked Mac at System Settings, then clears guidance only when the PC comes online', async () => {
  setLanguage('en');
  const retry = vi.fn(async () => {});
  const settings = vi.fn(async () => {});
  const view = (device: Device) => <OinkProvider><DeviceList devices={[device]} collapsed={false} selectedId={null} onSelect={vi.fn()}
    offlineHelp={<LocalNetworkHelp state="denied" retry={retry} openSettings={settings}/>}/></OinkProvider>;
  const { rerender } = render(view(pc));
  await act(async () => fireEvent.click(screen.getByRole('button', {name:'Open Settings'})));
  expect(settings).toHaveBeenCalledOnce();
  expect(retry).not.toHaveBeenCalled();
  expect(screen.getByText(/without pairing again/)).toBeTruthy();
  rerender(view({...pc, group:'online', latency:7}));
  expect(screen.queryByText(/without pairing again/)).toBeNull();
  rerender(view({...pc, offlineReason:'protocol_incompatible'}));
  expect(screen.queryByRole('button',{name:'Open Settings'})).toBeNull();
});

it('does not treat a successful retry request as a live connection or a permission denial', async () => {
  setLanguage('en');
  vi.useFakeTimers();
  const retry = vi.fn(async () => {});
  render(<OinkProvider><LocalNetworkHelp state="granted" retry={retry}/></OinkProvider>);
  const button = screen.getByRole('button',{name:'Retry connection'});
  await act(async () => { fireEvent.click(button); fireEvent.click(button); });
  expect(retry).toHaveBeenCalledOnce();
  expect(screen.getByText(/Checking connection/).getAttribute('role')).toBe('status');
  act(() => vi.advanceTimersByTime(8000));
  expect(screen.getByText(/Still offline/).getAttribute('role')).toBe('status');
  expect(screen.queryByText('Open Settings')).toBeNull();
});

it('keeps the recovery action available after a failed check and never prompts on old macOS', async () => {
  setLanguage('zh-Hans');
  const retry = vi.fn().mockRejectedValueOnce(new Error('offline')).mockResolvedValue(null);
  const { rerender } = render(<OinkProvider><LocalNetworkHelp state="not_granted" retry={retry}/></OinkProvider>);
  expect(screen.getByText(/尚未确认/)).toBeTruthy();
  await act(async () => fireEvent.click(screen.getByRole('button', {name:'重试连接'})));
  expect(screen.getByRole('alert').textContent).toContain('无法检查连接');
  await act(async () => fireEvent.click(screen.getByRole('button', {name:'重试连接'})));
  expect(screen.queryByRole('alert')).toBeNull();
  expect(retry).toHaveBeenCalledTimes(2);
  rerender(<OinkProvider><LocalNetworkHelp state="not_required" retry={retry}/></OinkProvider>);
  expect(screen.queryByRole('button')).toBeNull();
});
