// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { OinkProvider, toast } from 'oink-ui';
import { api, ApiFailure } from '../api/client';
import { agent } from '../api/store';
import { DeviceList } from '../devices/DeviceList';
import type { Device } from '../devices/types';
import { setLanguage } from '../i18n';
import { viewer, windowShare } from './api';
import { DisplayMonitor } from './DisplayMonitor';
import { DisplayPreview } from './DisplayPreview';
import type { DisplayPerformance, TimingDiagnostics, WindowSceneReport, WindowSession } from './types';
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
  geometry: { revision: 1, rect, width: 1920, height: 1200, rtp_timestamp: 0 }, offer_sdp: null, error: null,
};
const incoming: WindowSession = { ...session, peer: mac.id, direction: 'viewer' };
function Cards({ windows = false, denied = false, offline = false, paused = '', collapsed = false }) {
  const group = offline ? 'offline' : 'online';
  const devices: Device[] = windows ? [{ ...mac, group }, { ...win, group: 'self' }]
    : [{ ...mac, paused: paused === 'mac' }, { ...win, group, paused: paused === 'win' }, old];
  const display = useDisplayWorkspace(true, windows ? 'win' : 'mac', devices,
    [{ kind: 'screen_recording', state: denied ? 'NotGranted' : 'Granted', required: false }]);
  return <OinkProvider><DeviceList devices={devices} display={display} selectedId={windows ? mac.id : win.id}
    onSelect={vi.fn()} collapsed={collapsed}/></OinkProvider>;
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
  vi.spyOn(windowShare, 'control').mockResolvedValue(null);
  vi.spyOn(windowShare, 'request').mockResolvedValue(incoming);
  vi.spyOn(windowShare, 'stop').mockResolvedValue(null);
  vi.spyOn(viewer, 'restore').mockResolvedValue();
  vi.spyOn(api, 'requestPermission').mockResolvedValue(null);
  vi.spyOn(agent, 'refresh').mockResolvedValue(undefined);
});
afterEach(() => { cleanup(); toast.dismiss(); vi.useRealTimers(); vi.restoreAllMocks(); vi.unstubAllGlobals(); setLanguage('en'); });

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
  expect(card.queryByRole('combobox')).toBeNull();
  expect(card.queryByRole('button', { name: '移动前台窗口' })).toBeNull();
  expect(card.queryByRole('button', { name: '扩展屏性能' })).toBeNull();
  expect(card.queryByRole('button', { name: '切回 Windows' })).toBeNull();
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
  expect(windowShare.control).not.toHaveBeenCalled();
  expect(screen.queryByRole('combobox')).toBeNull();
  expect(windowShare.request).toHaveBeenCalledExactlyOnceWith(mac.id);
  expect(windowShare.start).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole('button', { name: '停止扩展屏' }));
  expect(windowShare.stop).toHaveBeenCalledExactlyOnceWith(incoming.id);
});

it.each([false, true])('controls the existing display only from reported viewer state (Windows=%s)', async windows => {
  const current = windows ? incoming : session;
  const workspace = { visible: true, resolution: 'fixed_1200p', docked_to: 'main' } as const;
  vi.mocked(windowShare.sessions).mockResolvedValue([{ ...current, workspace }]);
  render(<Cards windows={windows}/>);
  const picker = await screen.findByRole('combobox', { name: '传输分辨率' }) as HTMLSelectElement;
  expect(Array.from(picker.options, o => o.text)).toEqual([
    '1280 × 800 · 30 fps', '1600 × 1000 · 30 fps', '1920 × 1200 · 30 fps',
    '2560 × 1600 · HiDPI · 30 fps', '2880 × 1800 · HiDPI · 30 fps', '跟随窗口 · ≤ 60 fps',
  ]);
  expect(screen.queryByRole('button', { name: '扩展屏性能' })).toBeNull();
  const hide = screen.getByRole('button', { name: '切回 Windows' });
  await act(async () => {
    fireEvent.click(hide);
    fireEvent.change(picker, { target: { value: 'fixed_1800p' } });
  });
  expect(windowShare.control).toHaveBeenNthCalledWith(1, current.id, { kind: 'show', visible: false });
  expect(windowShare.control).toHaveBeenNthCalledWith(2, current.id, { kind: 'resolution', resolution: 'fixed_1800p' });
  // A successful IPC send isn't a report that the viewer has applied it.
  expect(picker.value).toBe('fixed_1200p');
  expect(screen.queryByRole('button', { name: '返回扩展屏' })).toBeNull();
  act(() => agent.receive({ type: 'window_share', data: { session: {
    ...current, workspace: { ...workspace, visible: false, resolution: 'fixed_1800p' },
  } } }));
  expect(picker.value).toBe('fixed_1800p');
  const error = vi.spyOn(toast, 'danger');
  vi.mocked(windowShare.control).mockRejectedValueOnce(new Error('viewer unavailable'));
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: '返回扩展屏' })); });
  expect(windowShare.control).toHaveBeenLastCalledWith(current.id, { kind: 'show', visible: true });
  expect(error).toHaveBeenCalledWith(expect.objectContaining({ title: '操作失败' }));
  expect(screen.queryByRole('button', { name: '切回 Windows' })).toBeNull();
  act(() => agent.receive({ type: 'window_share', data: { session: { ...current, workspace, state: 'closed' } } }));
  expect(screen.queryByRole('combobox')).toBeNull();
  expect(screen.queryByRole('button', { name: '返回扩展屏' })).toBeNull();
  expect(windowShare.start).not.toHaveBeenCalled();
  expect(windowShare.request).not.toHaveBeenCalled();
  expect(windowShare.setAccess).not.toHaveBeenCalled();
  expect(viewer.restore).not.toHaveBeenCalled();
});

const workspace = { visible: true, resolution: 'fixed_1800p', docked_to: 'main', enhanced: true } as const;
const sample: DisplayPerformance = {
  encoder: { revision: 1, sent_fps_x10: 439, target_fps: 45, encode_us: 3250, bitrate_kbps: 17080, reason: 'network' },
  viewer: { revision: 1, presented_fps_x10: 428, decode_us: null, present_us: 800, receive_to_present_us: 11100, dropped: 1, overloaded: false },
  rtt_ms: 3,
};

const capable = { ...workspace, transport_epoch: 1 };
const measured: DisplayPerformance = {
  ...sample, latency: { revision: 1, source: 'source', samples: 23, input_to_present_us: 24700, uncertainty_us: 1246 },
};

const cadence = {
  panel_hz: 60, fresh_fps_x10: 597, submitted_fps_x10: 436, repeat_fps_x10: 3,
  interval_us: 16750, intervals: 119, gaps_over_25ms: 2, callback_us: 1240,
};
const withCapture = { ...measured, encoder: { ...sample.encoder!, capture: cadence } };

const progress: TimingDiagnostics = {
  revision: 1, stage: 'waiting_presentation', mac_inputs: 0, windows_inputs: 27, delivered_inputs: 25,
  fresh_frames: 38, presented_frames: null, matched_samples: 0,
};

it('separates fresh capture, encoding submissions, sent and displayed rates on the source card', async () => {
  // The source can measure capture even when the viewer predates timing support.
  vi.mocked(windowShare.sessions).mockResolvedValue([{ ...session, workspace }]);
  const query = vi.spyOn(windowShare, 'performance').mockResolvedValue(withCapture);
  render(<Cards/>);
  fireEvent.click(await screen.findByRole('button', { name: '扩展屏性能' }));
  const summary = (await screen.findByText('59.7 fps')).closest('summary')!;
  expect(summary.textContent).toContain('SCK 新帧');
  const details = summary.closest('details')!;
  expect(details.open).toBe(false);
  fireEvent.click(summary);
  expect(details.open).toBe(true);
  for (const [label, value] of [
    ['虚拟屏刷新率', '60 Hz'], ['平均新帧间隔', '16.8 ms'], ['间隔 > 25 ms / 总数', '2 / 119'],
    ['平均回调延迟', '1.2 ms'], ['提交编码的新帧', '43.6 fps'], ['提交编码的重复帧', '0.3 fps'],
    ['显示帧率', '42.8 fps'], ['发送帧率 / 上限', '43.9 / 45 fps'],
  ]) expect(screen.getByText(label).nextElementSibling?.textContent).toBe(value);
  fireEvent.keyDown(summary, { key: 'Escape' });
  expect(details.open).toBe(false);
  expect(query).toHaveBeenCalledExactlyOnceWith(session.id);
});

it('separates Windows arrival, queue and replacement without retaining an older revision', async () => {
  vi.useFakeTimers();
  const current = { ...incoming, workspace: capable };
  const delivery = { refresh_hz: 144, receive_us: 7340, queue_us: 0, queue_max_us: 12, superseded: 4 };
  const query = vi.spyOn(viewer, 'performance').mockResolvedValue({ ...sample, viewer: { ...sample.viewer!, delivery, dropped: 7 } });
  const { rerender } = render(<DisplayMonitor session={current} viewer/>);
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: '扩展屏性能' })); });
  const summary = screen.getByText('Windows 接收详情');
  expect(summary.textContent).toContain('未呈现 7 帧');
  fireEvent.click(summary);
  for (const [label, value] of [
    ['显示器刷新率', '144 Hz'], ['收齐一帧（平均）', '7.3 ms'], ['排队（平均）', '0.0 ms'],
    ['排队（最长）', '0.012 ms'], ['解码后被替换', '4'], ['解码前丢弃', '3'],
  ]) expect(screen.getByText(label).nextElementSibling?.textContent).toBe(value);
  await act(async () => { rerender(<DisplayMonitor session={{ ...current, geometry: { ...current.geometry, revision: 2 } }} viewer/>); });
  expect(screen.queryByText('144 Hz')).toBeNull();
  expect(summary.textContent).toContain('—');
  query.mockResolvedValueOnce({ ...sample, viewer: { ...sample.viewer!, revision: 2, dropped: 0,
    delivery: { ...delivery, refresh_hz: null, superseded: 0 } } }).mockResolvedValue({ ...sample, viewer: { ...sample.viewer!, revision: 2 } });
  await act(() => vi.advanceTimersByTimeAsync(1000));
  expect(summary.textContent).toContain('未呈现 0 帧');
  expect(screen.getByText('显示器刷新率').nextElementSibling?.textContent).toBe('—');
  await act(() => vi.advanceTimersByTimeAsync(1000));
  expect(screen.queryByText('显示器刷新率')).toBeNull();
  expect(summary.textContent).toContain('—');
  fireEvent.keyDown(summary, { key: 'Escape' });
  expect(summary.closest('details')?.open).toBe(false);
});

it('keeps the Follow disclosure open without carrying data across stale, idle and missing samples', async () => {
  vi.useFakeTimers();
  const current = { ...incoming, workspace: { ...capable, resolution: 'follow' as const } };
  const query = vi.spyOn(viewer, 'performance').mockResolvedValue(withCapture);
  const { rerender } = render(<DisplayMonitor session={current} viewer/>);
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: '扩展屏性能' })); });
  const summary = screen.getByText('SCK 新帧');
  fireEvent.click(summary);
  const resized = { ...current, geometry: { ...current.geometry, revision: 2 } };
  await act(async () => { rerender(<DisplayMonitor session={resized} viewer/>); });
  expect(summary.textContent).not.toContain('59.7 fps');
  expect(screen.queryByText('60 Hz')).toBeNull();
  const idle = { ...cadence, panel_hz: null, fresh_fps_x10: 0, submitted_fps_x10: 0, repeat_fps_x10: 40,
    interval_us: null, intervals: 0, gaps_over_25ms: 0, callback_us: null };
  query.mockResolvedValueOnce({ ...sample, encoder: { ...sample.encoder!, revision: 2, capture: idle, sent_fps_x10: 40, reason: 'idle' } })
    .mockResolvedValueOnce({ ...sample, encoder: { ...sample.encoder!, revision: 2 } });
  await act(() => vi.advanceTimersByTimeAsync(1000));
  expect(summary.closest('details')?.open).toBe(true);
  expect(summary.textContent).toContain('0.0 fps');
  for (const [label, value] of [
    ['虚拟屏刷新率', '—'], ['平均新帧间隔', '—'], ['间隔 > 25 ms / 总数', '—'], ['平均回调延迟', '—'],
    ['提交编码的新帧', '0.0 fps'], ['提交编码的重复帧', '4.0 fps'],
  ]) expect(screen.getByText(label).nextElementSibling?.textContent).toBe(value);
  await act(() => vi.advanceTimersByTimeAsync(1000));
  expect(screen.queryByText('4.0 fps')).toBeNull();
  expect(screen.queryByText('提交编码的新帧')).toBeNull();
  expect(screen.getByText('43.9 / 45 fps')).toBeTruthy();
});

it.each([false, true])('shows the measured input origin and clock uncertainty on a 0.9.1 device card (Windows=%s)', async windows => {
  const current = { ...(windows ? incoming : session), workspace: capable };
  vi.mocked(windowShare.sessions).mockResolvedValue([current]);
  vi.spyOn(windowShare, 'performance').mockResolvedValue(measured);
  render(<Cards windows={windows}/>);
  fireEvent.click(await screen.findByRole('button', { name: '扩展屏性能' }));
  const latency = await screen.findByText('24.7 ms');
  expect(latency.previousElementSibling?.textContent).toBe('输入到下一帧呈现（平均）');
  fireEvent.click(screen.getByText('测量详情'));
  expect(screen.getByText(/不含屏幕发光时间/).textContent).toContain('不记录输入内容');
  expect(screen.queryByText('匹配的样本')).toBeNull();
  expect(screen.getByText('Mac · 23')).toBeTruthy();
  expect(screen.getByText('±1.246 ms')).toBeTruthy();
});

it('shows actionable stage guidance on the paired card and distinguishes unavailable counters from zero', async () => {
  vi.mocked(windowShare.sessions).mockResolvedValue([{ ...session, workspace: capable }]);
  const query = vi.spyOn(windowShare, 'performance').mockResolvedValue({ ...sample, timing: progress });
  render(<Cards/>);
  fireEvent.click(await screen.findByRole('button', { name: '扩展屏性能' }));
  const panel = within(await screen.findByRole('region', { name: '扩展屏性能' }));
  await panel.findByText('暂无样本');
  expect(panel.getByRole('status').textContent).toContain('请检查扩展屏是否在更新');
  const summary = panel.getByText('测量详情');
  expect(summary.closest('details')?.open).toBe(false);
  fireEvent.click(summary);
  expect(summary.closest('details')?.open).toBe(true);
  for (const [label, value] of [
    ['Mac 输入', '0'], ['Windows 输入', '27'], ['Mac 已注入的 Windows 输入', '25'],
    ['Mac 捕获的新帧', '38'], ['Windows 呈现帧', '—'], ['匹配的样本', '0'],
  ]) expect(panel.getByText(label).nextElementSibling?.textContent).toBe(value);
  fireEvent.keyDown(summary, { key: 'Escape' });
  expect(summary.closest('details')?.open).toBe(false);
  expect(query).toHaveBeenCalledExactlyOnceWith(session.id);
});

it('updates toolbar guidance in place, without inventing a sample from a stage or reusing stale counts', async () => {
  vi.useFakeTimers();
  const current = { ...incoming, workspace: capable };
  const query = vi.spyOn(viewer, 'performance').mockResolvedValue({ ...sample, timing: progress });
  const { rerender } = render(<DisplayMonitor session={current} viewer/>);
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: '扩展屏性能' })); });
  fireEvent.click(screen.getByText('测量详情'));
  const stages = [
    ['waiting_input', '还没检测到输入'], ['outside_display', '移入扩展屏'], ['waiting_delivery', '输入送达 Mac'],
    ['waiting_capture', '输入后的新帧'], ['clock_uncertain', '时钟偏差'], ['unmatched', '未匹配'],
    ['waiting_peer', '另一台设备'], ['waiting_anchor', '首帧'], ['measuring', '正在匹配'],
  ] as const;
  for (const [stage, text] of stages) {
    query.mockResolvedValueOnce({ ...sample, timing: { ...progress, stage } });
    await act(() => vi.advanceTimersByTimeAsync(1000));
    expect(screen.getByRole('status').textContent).toContain(text);
    expect(screen.getByText('暂无样本')).toBeTruthy();
    expect(screen.queryByText('同一时钟')).toBeNull();
  }
  expect(query).toHaveBeenCalledTimes(stages.length + 1);
  const resized = { ...current, geometry: { ...current.geometry, revision: 2 } };
  await act(async () => { rerender(<DisplayMonitor session={resized} viewer/>); });
  expect(screen.getByRole('status').textContent).toContain('画面尺寸已变');
  expect(screen.queryByText('Windows 输入')).toBeNull();
  expect(screen.getByText('测量详情').closest('details')?.open).toBe(true);
  query.mockResolvedValueOnce({ ...sample, timing: { ...progress, revision: 2, matched_samples: 7, stage: 'measuring' },
    latency: { revision: 2, source: 'viewer', samples: 7, input_to_present_us: 36400, uncertainty_us: 0 } });
  await act(() => vi.advanceTimersByTimeAsync(1000));
  expect(screen.getByText('36.4 ms')).toBeTruthy();
  expect(screen.getByText('匹配的样本').nextElementSibling?.textContent).toBe('7');
  expect(screen.queryByRole('status')).toBeNull();
});

it('does not restart polling for a closed request after reopening', async () => {
  vi.useFakeTimers();
  const query = vi.spyOn(viewer, 'performance')
    .mockResolvedValueOnce({ ...measured, timing: progress })
    .mockResolvedValue({ ...sample, timing: { ...progress, windows_inputs: 0, stage: 'waiting_input' } });
  render(<DisplayMonitor session={{ ...incoming, workspace: capable }} viewer/>);
  const button = screen.getByRole('button', { name: '扩展屏性能' });
  fireEvent.click(button);
  expect(screen.getByRole('status').textContent).toContain('正在读取');
  fireEvent.click(button);
  await act(async () => { fireEvent.click(button); });
  fireEvent.click(screen.getByText('测量详情'));
  await act(() => vi.advanceTimersByTimeAsync(1000));
  expect(screen.getByRole('status').textContent).toContain('还没检测到输入');
  expect(screen.getByText('Windows 输入').nextElementSibling?.textContent).toBe('0');
  expect(screen.queryByText('24.7 ms')).toBeNull();
  expect(query).toHaveBeenCalledTimes(3);
});

it('discards late toolbar measurements across reconnect, revision, and idle periods', async () => {
  vi.useFakeTimers();
  const current = { ...incoming, workspace: capable };
  const resumed = { ...current, workspace: { ...capable, transport_epoch: 2 } };
  const query = vi.spyOn(viewer, 'performance')
    .mockImplementationOnce(() => new Promise(resolve => setTimeout(() => resolve(measured), 500)))
    .mockResolvedValueOnce({ ...sample, latency: { revision: 1, source: 'viewer', samples: 7, input_to_present_us: 36400, uncertainty_us: 0 } })
    .mockResolvedValue({ ...sample, latency: null });
  const { rerender } = render(<DisplayMonitor session={current} viewer/>);
  fireEvent.click(screen.getByRole('button', { name: '扩展屏性能' }));
  await act(async () => { rerender(<DisplayMonitor session={resumed} viewer/>); });
  await act(() => vi.advanceTimersByTimeAsync(500));
  expect(screen.getByText('36.4 ms')).toBeTruthy();
  expect(screen.getByText('Windows · 7')).toBeTruthy();
  expect(screen.getByText('同一时钟')).toBeTruthy();
  expect(screen.queryByText('24.7 ms')).toBeNull();
  await act(() => vi.advanceTimersByTimeAsync(500));
  expect(screen.getByRole('status').textContent).toContain('滚动页面');
  expect(screen.queryByText('36.4 ms')).toBeNull();
  expect(screen.queryByText('同一时钟')).toBeNull();
  query.mockResolvedValueOnce(measured);
  await act(async () => { rerender(<DisplayMonitor session={{ ...resumed, geometry: { ...resumed.geometry, revision: 2 } }} viewer/>); });
  expect(screen.getByText('暂无样本')).toBeTruthy();
  expect(screen.queryByText('24.7 ms')).toBeNull();
});

it('retires a stale measurement even if a refresh stalls in local IPC', async () => {
  vi.useFakeTimers();
  vi.spyOn(viewer, 'performance').mockResolvedValueOnce(withCapture)
    .mockImplementationOnce(() => new Promise(resolve => setTimeout(() => resolve(withCapture), 1500)))
    .mockResolvedValue({ ...sample, latency: null });
  render(<DisplayMonitor session={{ ...incoming, workspace: capable }} viewer/>);
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: '扩展屏性能' })); });
  expect(screen.getByText('24.7 ms')).toBeTruthy();
  expect(screen.getByText('59.7 fps')).toBeTruthy();
  await act(() => vi.advanceTimersByTimeAsync(2500));
  expect(screen.queryByText('59.7 fps')).toBeNull();
  expect(screen.queryByText('24.7 ms')).toBeNull();
  expect(screen.getByRole('status').textContent).toBe('性能数据暂不可用');
  await act(() => vi.advanceTimersByTimeAsync(1000));
  expect(screen.getByText('暂无样本')).toBeTruthy();
});

it.each([false, true])('keeps Stop while offline without making a new request (Windows=%s)', async windows => {
  const current = { ...(windows ? incoming : session), workspace: capable };
  vi.mocked(windowShare.sessions).mockResolvedValue([current]);
  vi.spyOn(windowShare, 'performance').mockResolvedValue(measured);
  const { rerender } = render(<Cards windows={windows}/>);
  fireEvent.click(await screen.findByRole('button', { name: '扩展屏性能' }));
  await screen.findByText('24.7 ms');
  const interrupted = { ...current, state: 'reconnecting', source_display_key: null, workspace: { ...capable, transport_epoch: 2 } } as const;
  rerender(<Cards windows={windows} offline/>);
  expect(screen.getByText('正在重连，桌面最多保留 30 秒。')).toBeTruthy();
  act(() => agent.receive({ type: 'window_share', data: { session: interrupted } }));
  expect(screen.getByText('正在重连，桌面最多保留 30 秒。')).toBeTruthy();
  expect(screen.queryByRole('combobox')).toBeNull();
  expect(screen.queryByText('24.7 ms')).toBeNull();
  expect(screen.queryByRole('switch')).toBeNull();
  expect(screen.queryByRole('button', { name: '切回 Windows' })).toBeNull();
  expect(screen.queryByRole('button', { name: '移动前台窗口' })).toBeNull();
  fireEvent.click(screen.getByRole('button', { name: '停止扩展屏' }));
  expect(windowShare.stop).toHaveBeenCalledExactlyOnceWith(current.id);
  expect(windowShare.setAccess).not.toHaveBeenCalled();
  expect(windowShare.start).not.toHaveBeenCalled();
  expect(windowShare.request).not.toHaveBeenCalled();
  expect(viewer.restore).not.toHaveBeenCalled();
});

it('keeps the existing card locked until the replacement transport is ready', async () => {
  const current = { ...incoming, workspace: { ...capable, visible: false } };
  vi.mocked(windowShare.sessions).mockResolvedValue([current]);
  render(<Cards windows/>);
  await screen.findByRole('button', { name: '返回扩展屏' });
  const workspace = { ...current.workspace, transport_epoch: 2 };
  act(() => agent.receive({ type: 'window_share', data: { session: {
    ...current, workspace, state: 'connecting', source_display_key: null, offer_sdp: 'new',
  } } }));
  act(() => agent.receive({ type: 'window_share', data: { session: current } }));
  expect(screen.getByText('正在重连，桌面最多保留 30 秒。')).toBeTruthy();
  expect(screen.queryByRole('button', { name: '返回扩展屏' })).toBeNull();
  expect(screen.queryByRole('combobox')).toBeNull();
  act(() => agent.receive({ type: 'window_share', data: { session: { ...current, workspace } } }));
  expect(screen.getByRole('button', { name: '返回扩展屏' })).toBeTruthy();
  expect(screen.queryByRole('button', { name: '扩展屏性能' })).toBeNull();
  expect(windowShare.request).not.toHaveBeenCalled();
  expect(viewer.restore).not.toHaveBeenCalled();
  expect(windowShare.control).not.toHaveBeenCalled();
});

function previewViewport() {
  vi.stubGlobal('ResizeObserver', class { observe() {} disconnect() {} unobserve() {} });
  vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockReturnValue(new DOMRect(0, 0, 900, 600));
}

it.each([false, true])('keeps a single docked preview slot and never touches IPC (reconnect=%s)', async reconnect => {
  previewViewport();
  const query = new URLSearchParams(`fixture=display&active&dock${reconnect ? '&reconnect' : ''}`);
  const metrics = vi.spyOn(windowShare, 'performance');
  const { container } = render(<DisplayPreview query={query}/>);
  expect(container.querySelectorAll('.scr[role="button"]')).toHaveLength(4);
  const slot = container.querySelector('[data-screen-kind="extension"]')!;
  expect(slot.textContent).toContain('MacBook Pro');
  expect(slot.textContent).toContain('Windows PC');
  if (reconnect) {
    expect(screen.queryByRole('combobox')).toBeNull();
    expect(screen.queryByRole('button', { name: '扩展屏性能' })).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: '停止扩展屏' }));
    expect(slot.getAttribute('data-screen-kind')).not.toBe('extension');
    expect(screen.getByRole('button', { name: '开启扩展屏' })).toBeTruthy();
  } else {
    fireEvent.click(screen.getByRole('button', { name: '扩展屏性能' }));
    expect(screen.getByText('41.3 ms')).toBeTruthy();
    fireEvent.change(screen.getByRole('combobox'), { target: { value: 'fixed_1800p' } });
    expect(screen.getByText('24.8 ms')).toBeTruthy();
  }
  expect(metrics).not.toHaveBeenCalled();
  expect(windowShare.stop).not.toHaveBeenCalled();
});

it.each([false, true])('samples only an expanded, visible, enhanced device session (Windows=%s)', async windows => {
  const current = { ...(windows ? incoming : session), workspace };
  const query = vi.spyOn(windowShare, 'performance').mockResolvedValue(sample);
  const localViewer = vi.spyOn(viewer, 'performance');
  vi.mocked(windowShare.sessions).mockResolvedValue([current]);
  render(<Cards windows={windows}/>);
  const toggle = await screen.findByRole('button', { name: '扩展屏性能' });
  expect(screen.getByRole('option', { name: '2560 × 1600 · HiDPI · ≤ 60 fps' })).toBeTruthy();
  expect(screen.getByRole('option', { name: '2880 × 1800 · HiDPI · ≤ 60 fps' })).toBeTruthy();
  if (windows) expect(screen.queryByRole('button', { name: '移动前台窗口' })).toBeNull();
  expect(query).not.toHaveBeenCalled();
  await act(async () => { fireEvent.click(toggle); });
  expect(query).toHaveBeenCalledExactlyOnceWith(current.id);
  expect(localViewer).not.toHaveBeenCalled();
  const panel = within(screen.getByRole('region', { name: '扩展屏性能' }));
  for (const text of ['42.8 fps', '43.9 / 45 fps', '17.08 Mbps', '3.3 ms', '0.8 ms', '11.1 ms', '3 ms', '网络受限']) {
    expect(panel.getByText(text)).toBeTruthy();
  }
  expect(panel.getByText('平均解码').nextElementSibling?.textContent).toBe('—');
  expect(panel.queryByText(/输入到下一帧呈现/)).toBeNull();
  expect(panel.queryByText('测量详情')).toBeNull();
  act(() => agent.receive({ type: 'window_share', data: { session: { ...current, workspace: { ...workspace, visible: false } } } }));
  expect(screen.queryByRole('button', { name: '扩展屏性能' })).toBeNull();
  expect(screen.queryByRole('button', { name: '移动前台窗口' })).toBeNull();
  expect(screen.queryByText('42.8 fps')).toBeNull();
});

it('moves only a bound visible Mac display, with actionable permission errors and no remote commands', async () => {
  const current = { ...session, workspace: { ...workspace, enhanced: false } };
  vi.mocked(windowShare.sessions).mockResolvedValue([{ ...current, source_display_key: null }]);
  const move = vi.spyOn(windowShare, 'moveActive').mockRejectedValueOnce(new ApiFailure({
    code: 'unavailable', message: 'accessibility_permission_required',
    problem: { code: 'local_service_unavailable', unknownCode: null, nativeCode: null, retryAfterMs: null },
  })).mockResolvedValueOnce('sent').mockResolvedValueOnce('returned');
  const failure = vi.spyOn(toast, 'danger'), success = vi.spyOn(toast, 'success');
  render(<Cards/>);
  await screen.findByRole('button', { name: '切回 Windows' });
  expect(screen.queryByRole('button', { name: '移动前台窗口' })).toBeNull();
  act(() => agent.receive({ type: 'window_share', data: { session: current } }));
  const button = screen.getByRole('button', { name: '移动前台窗口' });
  await act(async () => { fireEvent.click(button); });
  expect(move).toHaveBeenCalledExactlyOnceWith(current.id);
  expect(failure).toHaveBeenCalledWith(expect.objectContaining({ description: '缺少辅助功能权限' }));
  expect(success).not.toHaveBeenCalled();
  await act(async () => { fireEvent.click(button); });
  expect(success).toHaveBeenLastCalledWith(expect.objectContaining({ title: '窗口已移到扩展屏', description: expect.stringContaining('仍打开且位置未变') }));
  await act(async () => { fireEvent.click(button); });
  expect(success).toHaveBeenLastCalledWith(expect.objectContaining({ title: '窗口已移回 Mac' }));
  expect(windowShare.control).not.toHaveBeenCalled();
  expect(windowShare.setAccess).not.toHaveBeenCalled();
});

const scene = { id: 'a'.repeat(32), name: 'Office', windows: 7, screens: 4 };
const saved: WindowSceneReport = { available: true, scenes: [scene], can_undo: false, applied: 0, adjusted: 0, skipped: 0 };
const button = (name: string) => screen.getByRole('button', { name }) as HTMLButtonElement;
const sceneToggle = '工作场景';
const left = '将前台窗口移到扩展屏左半边';
const send = async (name: string) => act(async () => { fireEvent.click(button(name)); });

it('never exposes Mac actions on a viewer, unbound, old, hidden, paused, offline or collapsed card', async () => {
  vi.mocked(windowShare.sessions).mockResolvedValue([{ ...session, workspace: capable }]);
  const list = vi.spyOn(windowShare, 'scenes');
  const { rerender, unmount } = render(<Cards/>);
  await screen.findByRole('button', { name: left });
  function absent() {
    for (const name of [left, '移动前台窗口', sceneToggle]) expect(screen.queryByRole('button', { name })).toBeNull();
  }
  for (const props of [{ paused: 'mac' }, { paused: 'win' }, { collapsed: true }, { offline: true }]) {
    rerender(<Cards {...props}/>);
    absent();
  }
  rerender(<Cards/>);
  const current = { ...session, workspace: capable };
  for (const update of [{ source_display_key: '  ' }, { workspace: { ...capable, visible: false } },
    { geometry: { ...session.geometry, rtp_timestamp: null } },
    { state: 'reconnecting' as const, source_display_key: null }, { workspace: null }]) {
    act(() => agent.receive({ type: 'window_share', data: { session: current } }));
    expect(button(left).disabled).toBe(false);
    act(() => agent.receive({ type: 'window_share', data: { session: { ...current, ...update } } }));
    absent();
  }
  // Even an old Ready event arriving after the withdrawal cannot rearm it.
  act(() => agent.receive({ type: 'window_share', data: { session: current } }));
  absent();
  unmount();
  vi.mocked(windowShare.sessions).mockResolvedValue([{ ...incoming, workspace: capable }]);
  render(<Cards windows/>);
  await screen.findByRole('button', { name: '切回 Windows' });
  absent();
  expect(list).not.toHaveBeenCalled();
});

it('serializes local tiles and moves and ignores replies from an earlier connection', async () => {
  const current = { ...session, workspace: capable };
  vi.mocked(windowShare.sessions).mockResolvedValue([current]);
  let finish!: (value: { adjusted: boolean }) => void;
  const snap = vi.spyOn(windowShare, 'snapActive').mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }))
    .mockResolvedValue({ adjusted: true });
  const moved = vi.spyOn(windowShare, 'moveActive');
  const success = vi.spyOn(toast, 'success');
  render(<Cards/>);
  fireEvent.click(await screen.findByRole('button', { name: left }));
  expect(snap).toHaveBeenCalledExactlyOnceWith(session.id, 'left');
  for (const name of [left, '移动前台窗口', sceneToggle]) expect(button(name).disabled).toBe(true);
  fireEvent.click(button('移动前台窗口'));
  expect(moved).not.toHaveBeenCalled();
  act(() => agent.receive({ type: 'window_share', data: { session: { ...current, workspace: { ...capable, transport_epoch: 2 } } } }));
  expect(button(left).disabled).toBe(false);
  await act(async () => finish({ adjusted: false }));
  expect(success).not.toHaveBeenCalled();
  await send('将前台窗口移到扩展屏右半边');
  expect(snap).toHaveBeenLastCalledWith(session.id, 'right');
  expect(success).toHaveBeenCalledWith(expect.objectContaining({ description: expect.stringContaining('调整') }));
  await send('让前台窗口填满扩展屏可用区域');
  expect(snap).toHaveBeenLastCalledWith(session.id, 'fill');
  expect(windowShare.control).not.toHaveBeenCalled();
});

it('reads only on demand, keeps unavailable sessions read-only, and does not reissue stale commands', async () => {
  const current = { ...session, workspace: capable };
  vi.mocked(windowShare.sessions).mockResolvedValue([current]);
  let finish!: (value: WindowSceneReport) => void;
  const scenes = vi.spyOn(windowShare, 'scenes')
    .mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }))
    .mockResolvedValueOnce({ ...saved, available: false });
  render(<Cards/>);
  const toggle = await screen.findByRole('button', { name: sceneToggle });
  expect(scenes).not.toHaveBeenCalled();
  fireEvent.click(toggle);
  expect(scenes).toHaveBeenCalledExactlyOnceWith(session.id, { kind: 'list' });
  expect(button(left).disabled).toBe(true);
  act(() => agent.receive({ type: 'window_share', data: { session: { ...current, workspace: { ...capable, visible: false } } } }));
  act(() => agent.receive({ type: 'window_share', data: { session: current } }));
  expect(button(sceneToggle).getAttribute('aria-expanded')).toBe('false');
  await send(sceneToggle);
  await act(async () => finish(saved));
  expect(screen.getByText(/此扩展由 Windows 发起/)).toBeTruthy();
  expect(screen.queryByText('Office')).toBeNull();
  expect(screen.queryByText('保存当前场景')).toBeNull();
  expect(scenes).toHaveBeenCalledTimes(2);
});

it('reports busy and partial results, applies by ID, and offers undo only on confirmation', async () => {
  vi.mocked(windowShare.sessions).mockResolvedValue([{ ...session, workspace: capable }]);
  const scenes = vi.spyOn(windowShare, 'scenes').mockRejectedValueOnce(new ApiFailure({ code: 'unavailable',
    message: 'window_scene_busy: pending', problem: { code: 'local_service_unavailable', unknownCode: null, nativeCode: null, retryAfterMs: null } }))
    .mockResolvedValueOnce(saved).mockResolvedValueOnce({ ...saved, can_undo: true, applied: 5, adjusted: 1, skipped: 2 })
    .mockResolvedValueOnce({ ...saved, skipped: 5 });
  render(<Cards/>);
  await screen.findByRole('button', { name: sceneToggle });
  await send(sceneToggle);
  expect(screen.getByRole('alert').textContent).toMatch(/请稍后重试/);
  await send('重试');
  expect(screen.queryByText('撤销上次排列')).toBeNull();
  expect(screen.getByText('7 个窗口 · 4 块屏幕')).toBeTruthy();
  await send('应用场景「Office」');
  expect(scenes).toHaveBeenLastCalledWith(session.id, { kind: 'apply', id: scene.id });
  expect(screen.getByText('已排列 5，其中调整 1，跳过 2。')).toBeTruthy();
  await send('撤销上次排列');
  expect(scenes).toHaveBeenLastCalledWith(session.id, { kind: 'undo' });
  expect(screen.getByText('没有匹配的窗口。已跳过 5 个。')).toBeTruthy();
  expect(screen.queryByText('撤销上次排列')).toBeNull();
  expect(windowShare.control).not.toHaveBeenCalled();
  expect(windowShare.setAccess).not.toHaveBeenCalled();
});

it('requires a per-scene confirmation before matching by app, and never changes the regular apply action', async () => {
  vi.mocked(windowShare.sessions).mockResolvedValue([{ ...session, workspace: capable }]);
  const scenes = vi.spyOn(windowShare, 'scenes').mockResolvedValueOnce(saved)
    .mockResolvedValueOnce({ ...saved, applied: 6, adjusted: 1, skipped: 1, matched_by_app: 2, can_undo: true })
    .mockResolvedValueOnce({ ...saved, applied: 6 }).mockResolvedValueOnce({ ...saved, applied: 5, skipped: 2 });
  render(<Cards/>);
  await screen.findByRole('button', { name: sceneToggle });
  await send(sceneToggle);
  const manage = '管理场景「Office」';
  await send(manage);
  await send('按应用匹配…');
  expect(screen.getByText(/其他可见窗口移到已配对的 Windows 电脑/)).toBeTruthy();
  expect(document.activeElement).toBe(button('取消'));
  fireEvent.keyDown(button('取消'), { key: 'Escape' });
  expect(document.activeElement).toBe(button(manage));
  await send(manage);
  await send('按应用匹配…');
  expect(scenes).toHaveBeenCalledExactlyOnceWith(session.id, { kind: 'list' });
  await send('按应用匹配并应用');
  expect(scenes).toHaveBeenLastCalledWith(session.id, { kind: 'apply_by_app', id: scene.id });
  expect(screen.getByText(/已排列 6，其中调整 1，跳过 1。 按应用匹配：2。/)).toBeTruthy();
  await send('撤销上次排列');
  expect(scenes).toHaveBeenLastCalledWith(session.id, { kind: 'undo' });
  expect(screen.getByText(/已撤销上次排列/)).toBeTruthy();
  await send('应用场景「Office」');
  expect(scenes).toHaveBeenLastCalledWith(session.id, { kind: 'apply', id: scene.id });
  expect(screen.getByText('已排列 5，其中调整 0，跳过 2。')).toBeTruthy();
});

const choices = [
  { app: 'Safari', ordinal: 1, token: 's1' }, { app: 'Finder', ordinal: 1, token: 'f1' },
  { app: 'Safari', ordinal: 2, token: 's2' }, { app: 'Notes', ordinal: 1, token: 'n1' },
  { app: 'Calendar', ordinal: 1, token: 'c1' },
];
const arrange = '排列到扩展屏';

it('selects in click order, enforces layout counts, submits only opaque tokens and undoes a partial placement', async () => {
  vi.mocked(windowShare.sessions).mockResolvedValue([{ ...session, workspace: capable }]);
  const scenes = vi.spyOn(windowShare, 'scenes').mockResolvedValueOnce(saved).mockResolvedValueOnce({ ...saved, candidates: choices })
    .mockResolvedValueOnce({ ...saved, applied: 3, adjusted: 1, skipped: 1, can_undo: true })
    .mockResolvedValueOnce({ ...saved, applied: 3 });
  render(<Cards/>);
  await screen.findByRole('button', { name: sceneToggle });
  await send(sceneToggle);
  expect(scenes).toHaveBeenCalledTimes(1);
  await send('智能排列');
  expect(scenes).toHaveBeenLastCalledWith(session.id, { kind: 'candidates' });
  await send('左右平分');
  await send('Safari #2');
  expect(button(arrange).disabled).toBe(true);
  await send('Finder #1');
  expect(button(arrange).disabled).toBe(false);
  expect(button('Safari #1').disabled).toBe(true);
  await send('四宫格');
  await send('Notes #1');
  expect(button(arrange).disabled).toBe(true);
  await send('Safari #1');
  expect(button('Calendar #1').disabled).toBe(true);
  await send('Finder #1');
  await send('Finder #1');
  const order = within(screen.getByRole('list', { name: '排列顺序' })).getAllByRole('listitem');
  expect(order.map(item => item.textContent)).toEqual(['1. Safari #2', '2. Notes #1', '3. Safari #1', '4. Finder #1']);
  expect(scenes).toHaveBeenCalledTimes(2);
  await send(arrange);
  expect(scenes).toHaveBeenLastCalledWith(session.id, { kind: 'arrange', layout: 'grid', tokens: ['s2', 'n1', 's1', 'f1'] });
  expect(screen.getByText('已排列 3，其中调整 1，跳过 1。')).toBeTruthy();
  expect(screen.queryByRole('group', { name: '可见窗口' })).toBeNull();
  await send('撤销上次排列');
  expect(scenes).toHaveBeenLastCalledWith(session.id, { kind: 'undo' });
  expect(screen.queryByText('撤销上次排列')).toBeNull();
  expect(windowShare.control).not.toHaveBeenCalled();
});

it('discards an expired selection and retries only on demand, including after a permission error and an empty list', async () => {
  vi.mocked(windowShare.sessions).mockResolvedValue([{ ...session, workspace: capable }]);
  const failure = (message: string) => new ApiFailure({ code: 'unavailable', message,
    problem: { code: 'local_service_unavailable', unknownCode: null, nativeCode: null, retryAfterMs: null } });
  const scenes = vi.spyOn(windowShare, 'scenes').mockResolvedValueOnce(saved).mockResolvedValueOnce({ ...saved, candidates: choices })
    .mockRejectedValueOnce(failure('window_scene_selection: private native detail'))
    .mockRejectedValueOnce(failure('accessibility_permission_required: private native detail'))
    .mockResolvedValueOnce({ ...saved, candidates: [] })
    .mockResolvedValueOnce({ ...saved, candidates: choices.slice(0, 2).map(c => ({ ...c, token: `new-${c.token}` })) })
    .mockResolvedValueOnce({ ...saved, skipped: 2 });
  render(<Cards/>);
  await screen.findByRole('button', { name: sceneToggle });
  await send(sceneToggle);
  await send('智能排列');
  await send('Safari #2');
  await send('Finder #1');
  await send(arrange);
  expect(scenes).toHaveBeenLastCalledWith(session.id, { kind: 'arrange', layout: 'primary', tokens: ['s2', 'f1'] });
  expect(screen.getByRole('alert').textContent).toBe('窗口列表已失效。请刷新后重新选择。');
  expect(screen.queryByText('Safari')).toBeNull();
  expect(screen.queryByText(arrange)).toBeNull();
  await send('刷新');
  expect(screen.getByRole('alert').textContent).toMatch(/缺少辅助功能权限/);
  expect(screen.queryByText(/private native detail/)).toBeNull();
  expect(api.requestPermission).not.toHaveBeenCalled();
  await send('刷新');
  expect(screen.getByText(/打开至少两个可移动的普通窗口/)).toBeTruthy();
  await send('刷新');
  expect(button(arrange).disabled).toBe(true);
  expect(button('四宫格').disabled).toBe(true);
  await send('左右平分');
  await send('Finder #1');
  await send('Safari #1');
  await send(arrange);
  expect(scenes).toHaveBeenLastCalledWith(session.id, { kind: 'arrange', layout: 'halves', tokens: ['new-f1', 'new-s1'] });
  expect(screen.getByText('未能排列窗口。已跳过 2 个。')).toBeTruthy();
  expect(screen.queryByText('撤销上次排列')).toBeNull();
});

it('drops the picker and late snapshots across a new transport and revocation without leaving the tools busy', async () => {
  const current = { ...session, workspace: capable };
  vi.mocked(windowShare.sessions).mockResolvedValue([current]);
  const scenes = vi.spyOn(windowShare, 'scenes').mockResolvedValueOnce(saved).mockResolvedValueOnce({ ...saved, candidates: choices })
    .mockResolvedValueOnce({ ...saved, candidates: choices }).mockResolvedValueOnce(saved);
  render(<Cards/>);
  await screen.findByRole('button', { name: sceneToggle });
  await send(sceneToggle);
  await send('智能排列');
  await send('Safari #2');
  // Replace the transport before the outstanding refresh can resolve in the next microtask.
  fireEvent.click(button('刷新'));
  expect(button(left).disabled).toBe(true);
  expect(screen.queryByText('Safari')).toBeNull();
  fireEvent.click(button('刷新'));
  expect(scenes).toHaveBeenCalledTimes(3);
  act(() => agent.receive({ type: 'window_share', data: { session: { ...current, workspace: { ...capable, transport_epoch: 2 } } } }));
  expect(button(sceneToggle).getAttribute('aria-expanded')).toBe('false');
  expect(button(left).disabled).toBe(false);
  await send(sceneToggle);
  expect(screen.queryByText('Safari')).toBeNull();
  expect(screen.queryByText('正在处理…')).toBeNull();
  await send('管理场景「Office」');
  await send('按应用匹配…');
  act(() => agent.receive({ type: 'window_share', data: { session: { ...current, workspace: null } } }));
  expect(screen.queryByText('按应用匹配并应用')).toBeNull();
  expect(scenes).toHaveBeenCalledTimes(4);
});

it('preserves failed drafts, checks names by Unicode scalar, and requires explicit replacement and deletion', async () => {
  vi.mocked(windowShare.sessions).mockResolvedValue([{ ...session, workspace: capable }]);
  const name = '𠮷'.repeat(32);
  const next = { ...scene, id: 'c'.repeat(32), name };
  const renamed = { ...saved, scenes: [scene, { ...next, name: 'Research' }] };
  const scenes = vi.spyOn(windowShare, 'scenes').mockResolvedValueOnce(saved)
    .mockRejectedValueOnce(new ApiFailure({ code: 'unavailable', message: 'window_scene_empty',
      problem: { code: 'local_service_unavailable', unknownCode: null, nativeCode: null, retryAfterMs: null } }))
    .mockResolvedValueOnce({ ...saved, scenes: [scene, next] }).mockResolvedValueOnce(renamed)
    .mockResolvedValueOnce(renamed).mockResolvedValueOnce(saved);
  render(<Cards/>);
  await screen.findByRole('button', { name: sceneToggle });
  await send(sceneToggle);
  await send('保存当前场景');
  const input = screen.getByRole('textbox') as HTMLInputElement;
  expect(document.activeElement).toBe(input);
  for (const value of ['   ', ' office ', 'a\u202eb', 'a\u200fb', '\u200b', name + 'a']) {
    fireEvent.change(input, { target: { value } });
    expect(button('保存').disabled).toBe(true);
  }
  fireEvent.change(input, { target: { value: ` ${name} ` } });
  await send('保存');
  expect(scenes).toHaveBeenLastCalledWith(session.id, { kind: 'save', name });
  expect(screen.getByRole('alert').textContent).toMatch(/没有可保存/);
  expect(input.value).toBe(` ${name} `);
  await send('保存');
  await send(`管理场景「${name}」`);
  await send('重命名');
  fireEvent.change(screen.getByRole('textbox'), { target: { value: 'Research' } });
  await send('保存');
  expect(scenes).toHaveBeenLastCalledWith(session.id, { kind: 'rename', id: next.id, name: 'Research' });
  const manage = '管理场景「Research」';
  await send(manage);
  await send('更新窗口位置');
  expect(scenes).toHaveBeenCalledTimes(4);
  await send('更新');
  expect(scenes).toHaveBeenLastCalledWith(session.id, { kind: 'update', id: next.id });
  await send(manage);
  await send('删除');
  expect(document.activeElement).toBe(button('取消'));
  fireEvent.keyDown(button('取消'), { key: 'Escape' });
  expect(document.activeElement).toBe(button(manage));
  expect(scenes).toHaveBeenCalledTimes(5);
  await send(manage);
  await send('删除');
  await send('删除');
  expect(scenes).toHaveBeenLastCalledWith(session.id, { kind: 'delete', id: next.id });
  expect(screen.queryByText('Research')).toBeNull();
  fireEvent.keyDown(button('保存当前场景'), { key: 'Escape' });
  expect(document.activeElement).toBe(button(sceneToggle));
  expect(screen.queryByText('Office')).toBeNull();
});

it('exercises isolated scene and tile fixtures without touching local IPC', async () => {
  previewViewport();
  const scenes = vi.spyOn(windowShare, 'scenes');
  const snap = vi.spyOn(windowShare, 'snapActive');
  render(<DisplayPreview query={new URLSearchParams('active&dock&scenes=sample')}/>);
  await send(left);
  await send(sceneToggle);
  await send('应用场景「Office」');
  expect(screen.getByText('已排列 5，其中调整 1，跳过 2。')).toBeTruthy();
  await send('管理场景「Office」');
  await send('按应用匹配…');
  await send('按应用匹配并应用');
  expect(screen.getByText(/按应用匹配：1。/)).toBeTruthy();
  await send('智能排列');
  await send('Safari #1');
  await send('Safari #2');
  await send(arrange);
  await send('撤销上次排列');
  expect(screen.getByText(/已撤销上次排列。 已排列 2/)).toBeTruthy();
  expect(scenes).not.toHaveBeenCalled();
  expect(snap).not.toHaveBeenCalled();
});

it('drops late viewer results, filters mismatched stages and stops timers on hide and close', async () => {
  vi.useFakeTimers();
  const hidden = vi.spyOn(document, 'hidden', 'get').mockReturnValue(false);
  const query = vi.spyOn(viewer, 'performance').mockImplementationOnce(() =>
    new Promise(resolve => setTimeout(() => resolve(sample), 3500)))
    .mockResolvedValue({ ...sample, viewer: { ...sample.viewer!, revision: 2, presented_fps_x10: 0 } });
  const current = { ...incoming, workspace };
  const { rerender } = render(<DisplayMonitor session={current} viewer/>);
  const button = screen.getByRole('button', { name: '扩展屏性能' });
  fireEvent.click(button);
  await act(() => vi.advanceTimersByTimeAsync(3000));
  expect(query).toHaveBeenCalledTimes(1);
  const resized = { ...current, geometry: { ...current.geometry, revision: 2 } };
  await act(async () => { rerender(<DisplayMonitor session={resized} viewer/>); });
  await act(() => vi.advanceTimersByTimeAsync(500));
  expect(screen.getByText('0.0 fps')).toBeTruthy();
  expect(screen.queryByText('42.8 fps')).toBeNull();
  expect(screen.getByText('实际码率').nextElementSibling?.textContent).toBe('—');
  hidden.mockReturnValue(true);
  fireEvent(document, new Event('visibilitychange'));
  expect(screen.queryByText('0.0 fps')).toBeNull();
  await act(() => vi.advanceTimersByTimeAsync(3000));
  expect(query).toHaveBeenCalledTimes(2);
  query.mockRejectedValueOnce(new Error('unavailable'));
  hidden.mockReturnValue(false);
  await act(async () => { fireEvent(document, new Event('visibilitychange')); });
  expect(screen.getByRole('status').textContent).toBe('性能数据暂不可用');
  await act(() => vi.advanceTimersByTimeAsync(1000));
  expect(screen.getByText('0.0 fps')).toBeTruthy();
  fireEvent.click(button);
  await act(() => vi.advanceTimersByTimeAsync(3000));
  expect(query).toHaveBeenCalledTimes(4);
  expect(screen.queryByRole('region')).toBeNull();
  fireEvent.click(button);
  rerender(<DisplayMonitor session={{ ...current, id: 'replacement' }} viewer/>);
  expect(screen.queryByRole('region')).toBeNull();
});
