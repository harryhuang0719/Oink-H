// @vitest-environment jsdom
import type { ReactNode } from 'react';
import { act, cleanup, fireEvent, render } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { ViewerApp, ViewerPreview } from './ViewerApp';
import type { NativeStatus, WindowSession } from './types';
import type { ResolutionRequest } from './api';

const native = vi.hoisted(() => ({
  attach: vi.fn(), answer: vi.fn(), bounds: vi.fn(), stop: vi.fn(), fullscreen: vi.fn(), stats: vi.fn(),
  ready: vi.fn(), close: vi.fn(), unlisten: vi.fn(), minimize: vi.fn(), performance: vi.fn(),
  interrupted: vi.fn(), pin: vi.fn(),
  session: null as null | ((event: { payload: WindowSession }) => void),
  picture: null as null | ((event: { payload: NativeStatus }) => void),
  toolbar: null as null | ((event: { payload: boolean }) => void),
  resolution: null as null | ((event: { payload: ResolutionRequest }) => void),
  rate: null as null | ((event: { payload: [number, number, number] }) => void),
}));
vi.mock('./api', () => ({ viewer: native }));
vi.mock('../api/client', () => ({ shell: { ready: native.ready, close: native.close } }));
vi.mock('../window/ready', () => ({ revealWhenReady: () => () => {} }));
vi.mock('@tauri-apps/api/webviewWindow', () => ({
  getCurrentWebviewWindow: () => ({ listen: async (name: string, callback: (event: { payload: never }) => void) => {
    if (name === 'viewer-session') native.session = callback as (event: { payload: WindowSession }) => void;
    if (name === 'viewer-native') native.picture = callback as (event: { payload: NativeStatus }) => void;
    if (name === 'viewer-toolbar') native.toolbar = callback as (event: { payload: boolean }) => void;
    if (name === 'viewer-resolution') native.resolution = callback as (event: { payload: ResolutionRequest }) => void;
    if (name === 'viewer-rate') native.rate = callback as (event: { payload: [number, number, number] }) => void;
    return native.unlisten;
  } }),
}));
vi.mock('oink-ui', () => ({
  OinkProvider: ({ children }: { children: ReactNode }) => <>{children}</>,
  Button: ({ children, onClick }: { children: ReactNode; onClick: () => void }) =>
    <button onClick={onClick}>{children}</button>,
}));

class Peer extends EventTarget {
  static instances: Peer[] = [];
  iceGatheringState = 'complete';
  connectionState = 'new';
  localDescription: RTCSessionDescriptionInit | null = null;
  ontrack: ((event: { track: Pick<MediaStreamTrack, 'kind' | 'stop'>; streams: MediaStream[] }) => void) | null = null;
  onconnectionstatechange: (() => void) | null = null;
  close = vi.fn(() => { this.connectionState = 'closed'; });
  setRemoteDescription = vi.fn(async (_description: RTCSessionDescriptionInit) => {});
  constructor() { super(); Peer.instances.push(this); }
  async createAnswer(): Promise<RTCSessionDescriptionInit> { return { type: 'answer', sdp: 'receiver-answer' }; }
  async setLocalDescription(description: RTCSessionDescriptionInit) { this.localDescription = description; }
}

function session(id = 'a'.repeat(32), offer: string | null = 'source-offer'): WindowSession {
  return {
    id, peer: 'b'.repeat(64), direction: 'viewer', state: 'connecting', offer_sdp: offer, error: null, display: true,
    source_window: { id: 1, pid: 2, app_name: 'Studio Mac', title: 'Extended display', rect: { x: 0, y: 0, width: 800, height: 600 } },
    geometry: { revision: 1, rect: { x: 0, y: 0, width: 800, height: 600 }, width: 800, height: 600, rtp_timestamp: 1 },
  };
}

beforeEach(() => {
  vi.useFakeTimers();
  vi.clearAllMocks();
  Peer.instances = [];
  native.session = null;
  native.picture = null;
  native.toolbar = null;
  native.resolution = null;
  native.rate = null;
  localStorage.clear();
  vi.stubGlobal('__OINK_WINDOW_GENERATION__', 7);
  sequence = 0;
  native.attach.mockReset().mockResolvedValue({ session: session(), language: 'en' });
  native.answer.mockImplementation(async () => {
    native.session?.({ payload: { ...session(), state: 'ready', offer_sdp: null } });
  });
  native.bounds.mockResolvedValue(undefined);
  native.stop.mockResolvedValue(undefined);
  native.interrupted.mockResolvedValue(undefined);
  native.fullscreen.mockResolvedValue(undefined);
  native.pin.mockReset().mockImplementation(async (value: boolean) => value);
  native.minimize.mockResolvedValue(undefined);
  native.stats.mockResolvedValue(undefined);
  native.performance.mockResolvedValue({ viewer: null, encoder: null, rtt_ms: null });
  vi.stubGlobal('RTCPeerConnection', Peer);
  vi.stubGlobal('ResizeObserver', class { observe() {} disconnect() {} });
  vi.spyOn(HTMLMediaElement.prototype, 'play').mockResolvedValue();
});
afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

async function openViewer() {
  let view: ReturnType<typeof render>;
  await act(async () => {
    view = render(<ViewerApp />);
  });
  return view!;
}

async function publishSession(next: WindowSession) {
  await act(async () => { native.session?.({ payload: next }); });
}

it('keeps the answered receiver and its deadline alive when the native session clears the offer', async () => {
  const view = await openViewer();
  expect(native.answer).toHaveBeenCalledExactlyOnceWith('receiver-answer');
  expect(Peer.instances).toHaveLength(1);
  const peer = Peer.instances[0];
  expect(peer.close).not.toHaveBeenCalled();
  await act(async () => { await vi.advanceTimersByTimeAsync(29_999); });
  expect(native.stop).not.toHaveBeenCalled();
  await act(async () => { await vi.advanceTimersByTimeAsync(1); });
  expect(native.stop).toHaveBeenCalledExactlyOnceWith(false);
  expect(peer.close).toHaveBeenCalledOnce();
  const failure = view.getByRole('alert').textContent;
  await publishSession({ ...session(), state: 'closed', offer_sdp: null });
  expect(view.getByRole('alert').textContent).toBe(failure);
});

it('can receive and play video after the answer acknowledgement removes the offer', async () => {
  const view = await openViewer();
  const peer = Peer.instances[0];
  expect(peer.ontrack).not.toBeNull();
  const stream = { id: 'window-video' } as MediaStream;
  const element = view.container.querySelector('video')!;
  await act(async () => {
    peer.ontrack?.({ track: { kind: 'video', stop: vi.fn() }, streams: [stream] });
  });
  expect(element.srcObject).toBe(stream);
  fireEvent.playing(element);
  await act(async () => { await vi.advanceTimersByTimeAsync(30_000); });
  expect(native.stop).not.toHaveBeenCalled();
  expect(peer.close).not.toHaveBeenCalled();
  view.unmount();
  expect(peer.close).toHaveBeenCalledOnce();
  expect(element.srcObject).toBeNull();
});

it('does not start another desktop when a stale offer targets this viewer', async () => {
  native.answer.mockResolvedValue(undefined);
  const view = await openViewer();
  const first = Peer.instances[0];
  const element = view.container.querySelector('video')!;
  fireEvent.playing(element);
  await publishSession({ ...session(undefined, 'replacement-offer'), state: 'ready' });
  expect(Peer.instances).toHaveLength(1);
  expect(first.setRemoteDescription).toHaveBeenCalledExactlyOnceWith({ type: 'offer', sdp: 'source-offer' });
  expect(first.close).not.toHaveBeenCalled();

  const next = session('c'.repeat(32), null);
  await publishSession(next);
  await publishSession({ ...next, offer_sdp: 'next-session-offer' });
  await publishSession({ ...session(), peer: 'd'.repeat(64), state: 'closed' });
  expect(first.close).not.toHaveBeenCalled();
  expect(Peer.instances).toHaveLength(1);
  expect(native.answer).toHaveBeenCalledOnce();
  expect(view.container.querySelector('.window-viewer__status')).toBeNull();
  view.unmount();
  expect(first.close).toHaveBeenCalledOnce();
});

it.each(['closed', 'failed'] as const)('closes the receiver and its deadline when the session becomes %s', async state => {
  await openViewer();
  const peer = Peer.instances[0];
  await publishSession({ ...session(), state, offer_sdp: null });
  expect(peer.close).toHaveBeenCalledOnce();
  await publishSession({ ...session(), state, offer_sdp: 'late-offer' });
  expect(Peer.instances).toHaveLength(1);
  await act(async () => { await vi.advanceTimersByTimeAsync(30_000); });
  expect(native.stop).not.toHaveBeenCalled();
});

it.each([true, false])('keeps the attach offer and ignores pending sessions from another viewer (%s)', async sameSession => {
  let attached!: (value: { session: WindowSession; language: string }) => void;
  native.attach.mockReturnValue(new Promise(resolve => { attached = resolve; }));
  native.answer.mockResolvedValue(undefined);
  await openViewer();
  const pending = session(sameSession ? 'a'.repeat(32) : 'c'.repeat(32), null);
  await publishSession({ ...pending, state: 'ready' });
  expect(Peer.instances).toHaveLength(0);
  await act(async () => { attached({ session: session(), language: 'en' }); });
  expect(Peer.instances).toHaveLength(1);
  expect(Peer.instances[0].setRemoteDescription).toHaveBeenCalledExactlyOnceWith({ type: 'offer', sdp: 'source-offer' });
});

it('reports the whole stage so the Mac extended display can match the picture area', async () => {
  vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockReturnValue({ x: 0, y: 0, width: 1280, height: 676 } as DOMRect);
  await openViewer();
  const last = native.bounds.mock.calls.at(-1)?.[0];
  expect(last).toMatchObject({ stage_width: 1280, stage_height: 676 });
});

it('toggles native full screen from the toolbar', async () => {
  const view = await openViewer();
  await act(async () => { fireEvent.click(view.getByText('Full screen')); });
  expect(native.fullscreen).toHaveBeenCalledExactlyOnceWith(true);
  expect(view.queryByRole('button', { name: 'Exit full screen' })).toBeNull();
  fireEvent(window, new MouseEvent('pointermove', { clientY: window.innerHeight - 2, buttons: 1 }));
  expect(view.queryByRole('button', { name: 'Exit full screen' })).toBeNull();
  fireEvent(window, new MouseEvent('pointermove', { clientY: window.innerHeight - 2 }));
  expect(view.getByRole('button', { name: 'Exit full screen' })).toBeTruthy();
  fireEvent(window, new MouseEvent('pointermove', { clientY: window.innerHeight - 64 }));
  expect(view.queryByRole('button', { name: 'Exit full screen' })).toBeNull();
  fireEvent(window, new MouseEvent('pointermove', { clientY: window.innerHeight - 2 }));
  await act(async () => { fireEvent.click(view.getByText('Exit full screen')); });
  expect(native.fullscreen).toHaveBeenLastCalledWith(false);
});

it('reveals controls above native video without resizing the stream or forwarding control clicks', async () => {
  const current = { ...session(), state: 'ready' as const };
  native.attach.mockResolvedValue({ session: current, language: 'en',
    native: { sequence: 1, playing: true, presented_revision: 1, error: null } });
  vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockImplementation(function (this: HTMLElement) {
    return { x: 0, y: 0, width: 1706.67, height: this.tagName === 'FOOTER' ? 44 : 960 } as DOMRect;
  });
  const view = await openViewer();
  const latest = () => native.bounds.mock.calls.at(-1)?.[0];
  await act(async () => { fireEvent.click(view.getByText('Full screen')); });
  expect(view.container.querySelector('main')?.dataset.fullscreen).toBe('true');
  const size = { viewport_width: 1706.67, viewport_height: 960, stage_width: 1706.67, stage_height: 960 };
  expect(latest()).toMatchObject({ ...size, overlay_height: 0, media_ready: true });
  // The page cannot see the pointer leave across the bottom edge; the window can.
  fireEvent(window, new MouseEvent('pointermove', { clientY: window.innerHeight - 2 }));
  expect(view.queryByRole('button', { name: 'Exit full screen' })).toBeNull();
  act(() => native.toolbar?.({ payload: true }));
  expect(view.getByRole('button', { name: 'Exit full screen' })).toBeTruthy();
  expect(latest()).toMatchObject({ ...size, overlay_height: 44, media_ready: false });
  act(() => native.toolbar?.({ payload: false }));
  expect(latest()).toMatchObject({ ...size, overlay_height: 0, media_ready: true });
  await act(async () => { fireEvent.keyDown(window, { key: 'Escape' }); });
  expect(native.fullscreen).toHaveBeenLastCalledWith(false);
  expect(view.getByRole('button', { name: 'Full screen' })).toBeTruthy();
});

it('logs the frames the page actually presented per window and stops with the session', async () => {
  let frameCallback: ((now: number, metadata: VideoFrameCallbackMetadata) => void) | null = null;
  Object.defineProperty(HTMLVideoElement.prototype, 'requestVideoFrameCallback', {
    configurable: true, value: (callback: typeof frameCallback) => { frameCallback = callback; return 1; },
  });
  Object.defineProperty(HTMLVideoElement.prototype, 'cancelVideoFrameCallback', { configurable: true, value: () => {} });
  try {
    await openViewer();
    const start = performance.now();
    const metadata = (presentedFrames: number) =>
      ({ presentedFrames, width: 1920, height: 1080, rtpTimestamp: presentedFrames * 1500 } as VideoFrameCallbackMetadata);
    expect(frameCallback).not.toBeNull();
    act(() => { frameCallback?.(start, metadata(1)); });
    let presented = 0;
    while (performance.now() + 1000 / 60 < start + 10_000) {
      vi.advanceTimersByTime(1000 / 60);
      presented += 1;
      act(() => { frameCallback?.(performance.now(), metadata(1 + presented)); });
    }
    expect(native.stats).not.toHaveBeenCalled();
    await act(async () => { vi.advanceTimersByTime(50); });
    expect(native.stats).toHaveBeenCalledOnce();
    const rate = native.stats.mock.calls[0][0];
    expect(rate).toMatchObject({ presented_frames: presented, dropped_frames: 0, width: 1920, height: 1080 });
    expect(Math.abs(rate.window_ms - 10_000)).toBeLessThan(20);
    expect(rate.presented_frames * 1000 / rate.window_ms).toBeGreaterThan(59);
    await publishSession({ ...session(), state: 'closed', offer_sdp: null });
    await act(async () => { vi.advanceTimersByTime(30_000); });
    expect(native.stats).toHaveBeenCalledOnce();
  } finally {
    cleanup();
    delete (HTMLVideoElement.prototype as Partial<HTMLVideoElement>).requestVideoFrameCallback;
    delete (HTMLVideoElement.prototype as Partial<HTMLVideoElement>).cancelVideoFrameCallback;
  }
});

it('switches to Windows without ending the stream, even with the full-screen toolbar hidden', async () => {
  const view = await openViewer();
  fireEvent.click(view.getByText('Switch to Windows'));
  expect(native.minimize).toHaveBeenCalledTimes(1);
  await act(async () => { fireEvent.click(view.getByText('Full screen')); });
  fireEvent.keyDown(window, { key: 'F8', ctrlKey: true });
  fireEvent.keyDown(window, { key: 'F8', repeat: true });
  expect(native.minimize).toHaveBeenCalledTimes(1);
  fireEvent.keyDown(window, { key: 'F8' });
  expect(native.minimize).toHaveBeenCalledTimes(2);
  expect(native.stop).not.toHaveBeenCalled();
  expect(Peer.instances[0].close).not.toHaveBeenCalled();
  await publishSession({ ...session(), state: 'closed', offer_sdp: null });
  fireEvent.keyDown(window, { key: 'F8' });
  expect(native.minimize).toHaveBeenCalledTimes(2);
});

it('starts fixed at 1200p and follows the window only after the viewer opts in', async () => {
  vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockReturnValue({ x: 0, y: 0, width: 1600, height: 856 } as DOMRect);
  const view = await openViewer();
  const transport = () => native.bounds.mock.calls.at(-1)?.[0].transport;
  const select = view.getByRole('combobox') as HTMLSelectElement;
  expect(select.value).toBe('fixed_1200p');
  expect(Array.from(select.options, option => [option.value, option.label])).toEqual([
    ['fixed_800p', '1280 × 800 · 30 fps'], ['fixed_1000p', '1600 × 1000 · 30 fps'],
    ['fixed_1200p', '1920 × 1200 · 30 fps'], ['fixed_1600p', '2560 × 1600 · HiDPI · 30 fps'],
    ['fixed_1800p', '2880 × 1800 · HiDPI · 30 fps'], ['follow', 'Follow window · ≤ 60 fps'],
  ]);
  expect(transport()).toBe('fixed_1200p');
  // Resizing the window and entering full screen keep the fixed stream.
  await act(async () => { window.dispatchEvent(new Event('resize')); });
  expect(transport()).toBe('fixed_1200p');
  await act(async () => { fireEvent.click(view.getByText('Full screen')); });
  expect(native.fullscreen).toHaveBeenCalledExactlyOnceWith(true);
  await act(async () => { window.dispatchEvent(new Event('resize')); });
  expect(transport()).toBe('fixed_1200p');

  fireEvent(window, new MouseEvent('pointermove', { clientY: window.innerHeight - 2 }));
  fireEvent.change(select, { target: { value: 'follow' } });
  expect(transport()).toBe('follow');
  fireEvent.change(select, { target: { value: 'fixed_1200p' } });
  expect(transport()).toBe('fixed_1200p');

  await publishSession({ ...session(), state: 'closed', offer_sdp: null });
  expect(select.disabled).toBe(true);
});

it('names the Mac whose extended display it shows and stops the whole display', async () => {
  const view = await openViewer();
  expect(view.getByText("Studio Mac's extended display")).toBeTruthy();
  await act(async () => { fireEvent.click(view.getByText('Stop extended display')); });
  expect(native.stop).toHaveBeenCalledOnce();
});

it('shows one window from an older Mac without offering a size it would reject', async () => {
  const legacy = { ...session(), display: false,
    source_window: { id: 1, pid: 2, app_name: 'Editor', title: 'Notes', rect: { x: 0, y: 0, width: 800, height: 600 } } };
  native.attach.mockResolvedValue({ session: legacy, language: 'en' });
  native.answer.mockImplementation(async () => {
    native.session?.({ payload: { ...legacy, state: 'ready', offer_sdp: null } });
  });
  const view = await openViewer();
  expect(view.getByText('Editor')).toBeTruthy();
  expect(view.queryByRole('combobox')).toBeNull();
  expect(view.getByText('Stop sharing window')).toBeTruthy();
});

const waiting: NativeStatus = { sequence: 0, playing: false, presented_revision: 0, error: null };

const workspace = { visible: true, resolution: 'fixed_1200p' as const, docked_to: null };
const request: ResolutionRequest = { session_id: session().id, generation: 7, epoch: 3, resolution: 'fixed_1800p' };

function capable(epoch: number, state: WindowSession['state'], visible = true): WindowSession {
  const base = session();
  return { ...base, state, offer_sdp: state === 'connecting' ? `offer-${epoch}` : null,
    geometry: { ...base.geometry, revision: epoch },
    workspace: { ...workspace, enhanced: true, transport_epoch: epoch, visible } };
}

it('pins only the current viewer, waits for confirmation and clears pin on full screen', async () => {
  const current = capable(1, 'ready');
  native.attach.mockResolvedValueOnce({ session: current, language: 'en', native: { ...waiting, playing: true, presented_revision: 1, transport_epoch: 1 } });
  let confirm!: (pinned: boolean) => void;
  native.pin.mockImplementationOnce(() => new Promise<boolean>(resolve => { confirm = resolve; }));
  const view = await openViewer();
  const button = view.getByRole('button', { name: 'Always on top' }) as HTMLButtonElement;
  fireEvent.click(button);
  fireEvent.click(button);
  expect(button.disabled).toBe(true);
  expect(button.getAttribute('aria-pressed')).toBe('false');
  expect(native.pin).toHaveBeenCalledExactlyOnceWith(true, 1);
  await act(async () => confirm(true));
  expect(button.getAttribute('aria-pressed')).toBe('true');
  await act(async () => fireEvent.click(view.getByText('Full screen')));
  fireEvent.keyDown(window, { key: 'Tab' });
  expect(view.queryByRole('button', { name: 'Always on top' })).toBeNull();
  await act(async () => fireEvent.click(view.getByText('Exit full screen')));
  expect(view.getByRole('button', { name: 'Always on top' }).getAttribute('aria-pressed')).toBe('false');
  expect(native.stop).not.toHaveBeenCalled();
});

it('uses native pin state on reload and preserves it on a rejected change', async () => {
  native.attach.mockResolvedValueOnce({ session: capable(1, 'ready'), language: 'en', pinned: true, native: waiting });
  const view = await openViewer();
  const button = view.getByRole('button', { name: 'Always on top' }) as HTMLButtonElement;
  native.pin.mockRejectedValueOnce(new Error('refused'));
  await act(async () => fireEvent.click(button));
  expect(native.pin).toHaveBeenCalledExactlyOnceWith(false, 1);
  expect(button.getAttribute('aria-pressed')).toBe('true');
  expect(view.getByRole('alert').textContent).toContain('Could not change pin');
  await act(async () => fireEvent.click(button));
  expect(button.getAttribute('aria-pressed')).toBe('false');
  expect(view.queryByRole('alert')).toBeNull();
  await publishSession(capable(2, 'reconnecting'));
  expect(button.disabled).toBe(true);
  await publishSession(capable(2, 'closed'));
  expect(view.queryByRole('button', { name: 'Always on top' })).toBeNull();
});

it('retires the native picture and ignores stale status, deadlines and offers through a fast restore', async () => {
  vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockReturnValue({ x: 0, y: 0, width: 800, height: 600 } as DOMRect);
  native.attach.mockResolvedValueOnce({ session: capable(1, 'ready'), language: 'en', control_epoch: 1,
    native: { ...waiting, transport_epoch: 1, playing: true, presented_revision: 1 } });
  native.attach.mockResolvedValueOnce({ session: capable(2, 'connecting'), language: 'en', control_epoch: 3,
    native: { ...waiting, transport_epoch: 2 } });
  const view = await openViewer();
  const latest = () => native.bounds.mock.calls.at(-1)?.[0];
  expect(latest().media_ready).toBe(true);
  const select = view.getByRole('combobox') as HTMLSelectElement;
  fireEvent.change(select, { target: { value: 'follow' } });
  await act(async () => fireEvent.click(view.getByText('Full screen')));
  await publishSession(capable(2, 'reconnecting'));
  expect(latest().media_ready).toBe(false);
  expect(view.queryByRole('status')).toBeNull();
  expect(select.disabled).toBe(true);
  expect(view.getByRole('button', { name: 'Exit full screen' })).toBeTruthy();
  fireEvent.keyDown(window, { key: 'F8' });
  expect(native.minimize).toHaveBeenCalledOnce();
  await publishSession(capable(1, 'ready'));
  await publishSession(capable(2, 'connecting'));
  await publishSession(capable(2, 'connecting'));
  await publishSession(capable(2, 'ready', false));
  await publishSession(capable(2, 'reconnecting'));
  await publishPicture({ transport_epoch: 1, sequence: 99, playing: true, presented_revision: 2, error: 'retired decoder' });
  await act(async () => { await vi.advanceTimersByTimeAsync(40_000); });
  expect(native.attach).toHaveBeenCalledTimes(2);
  expect(native.attach).toHaveBeenLastCalledWith('follow', 2);
  expect(native.stop).not.toHaveBeenCalled();
  expect(native.fullscreen).toHaveBeenCalledOnce();
  expect(latest().media_ready).toBe(false);
  await publishSession(capable(2, 'ready'));
  await publishPicture({ transport_epoch: 2, sequence: 1, playing: true, presented_revision: 2, error: null });
  expect(latest()).toMatchObject({ media_ready: true, geometry_revision: 2, control_epoch: 3, transport: 'follow' });
  expect(select.disabled).toBe(false);
  expect(Peer.instances).toHaveLength(0);
});

it('rejoins an already answered native epoch after missing both the hold and the offer while minimized', async () => {
  vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockReturnValue({ x: 0, y: 0, width: 800, height: 600 } as DOMRect);
  native.attach.mockResolvedValueOnce({ session: capable(1, 'ready'), language: 'en', control_epoch: 1,
    native: { ...waiting, transport_epoch: 1, playing: true, presented_revision: 1 } });
  native.attach.mockResolvedValueOnce({ session: capable(3, 'ready', false), language: 'en', control_epoch: 5,
    native: { ...waiting, transport_epoch: 3, playing: true, presented_revision: 0 } });
  const view = await openViewer();
  const latest = () => native.bounds.mock.calls.at(-1)?.[0];
  fireEvent.keyDown(window, { key: 'F8' });
  await publishPicture({ transport_epoch: 1, transport_error: true, playing: false, presented_revision: 0, error: 'ice' });
  await publishSession(capable(3, 'ready', false));
  await publishSession(capable(3, 'connecting'));
  await publishSession(capable(2, 'failed'));
  await publishPicture({ transport_epoch: 1, sequence: 99, playing: true, presented_revision: 3, error: null });
  await act(async () => { await vi.advanceTimersByTimeAsync(35_000); });
  expect(native.attach).toHaveBeenCalledTimes(2);
  expect(native.minimize).toHaveBeenCalledOnce();
  expect(native.fullscreen).not.toHaveBeenCalled();
  expect(native.stop).not.toHaveBeenCalled();
  expect(Peer.instances).toHaveLength(0);
  expect(latest().media_ready).toBe(false);
  await publishSession(capable(3, 'ready'));
  expect(latest().media_ready).toBe(false);
  await publishPicture({ transport_epoch: 3, playing: true, presented_revision: 3, error: null });
  expect(latest()).toMatchObject({ media_ready: true, geometry_revision: 3, control_epoch: 5 });
  const stale = capable(3, 'ready');
  await publishSession({ ...stale, geometry: { ...stale.geometry, rtp_timestamp: null } });
  act(() => native.rate?.({ payload: [3, 9, 1] }));
  expect(view.queryByText('9 fps')).toBeNull();
  act(() => native.rate?.({ payload: [3, 59, 3] }));
  expect(view.getByText('59 fps')).toBeTruthy();
  expect(latest().media_ready).toBe(true);
});

it('does not stop the retained window for an ungranted attachment and can still take the next offer', async () => {
  native.attach.mockResolvedValueOnce({ session: capable(1, 'ready'), language: 'en', control_epoch: 1,
    native: { ...waiting, transport_epoch: 1, playing: true, presented_revision: 1 } });
  native.attach.mockRejectedValueOnce(new Error('superseded'));
  native.attach.mockResolvedValueOnce({ session: capable(3, 'connecting'), language: 'en', control_epoch: 5 });
  native.answer.mockResolvedValue(undefined);
  await openViewer();
  await publishSession(capable(2, 'connecting'));
  expect(native.stop).not.toHaveBeenCalled();
  await publishSession({ ...capable(3, 'connecting'), offer_sdp: null });
  await publishSession(capable(3, 'connecting'));
  await publishSession(capable(3, 'connecting'));
  expect(native.attach).toHaveBeenCalledTimes(3);
  expect(native.answer).toHaveBeenCalledExactlyOnceWith('receiver-answer', 3);
  expect(Peer.instances).toHaveLength(1);
});

it('lets a fresh snapshot reclaim an ungranted offer once without a second answer while joining', async () => {
  native.attach.mockResolvedValueOnce({ session: capable(1, 'ready'), language: 'en', control_epoch: 1,
    native: { ...waiting, transport_epoch: 1, playing: true, presented_revision: 1 } });
  native.attach.mockRejectedValueOnce(new Error('attachment superseded'));
  native.attach.mockImplementationOnce(async () => {
    native.session?.({ payload: capable(2, 'connecting') });
    return { session: capable(2, 'connecting'), language: 'en', control_epoch: 4 };
  });
  native.answer.mockResolvedValue(undefined);
  const view = await openViewer();
  await publishSession(capable(2, 'connecting'));
  await publishSession(capable(2, 'connecting'));
  await publishSession(capable(2, 'ready'));
  expect(view.queryByRole('alert')).toBeNull();
  expect(native.stop).not.toHaveBeenCalled();
  expect(native.attach).toHaveBeenCalledTimes(3);
  expect(native.answer).toHaveBeenCalledExactlyOnceWith('receiver-answer', 2);
});

it('consumes a fresh snapshot that overtook a rejected attach, without replaying a granted answer', async () => {
  native.attach.mockResolvedValueOnce({ session: capable(1, 'ready'), language: 'en',
    native: { ...waiting, transport_epoch: 1, playing: true, presented_revision: 1 } });
  native.attach.mockImplementationOnce(async () => {
    native.session?.({ payload: capable(2, 'connecting') });
    throw new Error('superseded attachment');
  });
  native.attach.mockResolvedValueOnce({ session: capable(2, 'connecting'), language: 'en', control_epoch: 3 });
  native.answer.mockResolvedValue(undefined);
  const view = await openViewer();
  await publishSession(capable(2, 'connecting'));
  await publishSession(capable(2, 'ready'));
  expect(view.queryByRole('alert')).toBeNull();
  expect(native.attach).toHaveBeenCalledTimes(3);
  expect(native.answer).toHaveBeenCalledExactlyOnceWith('receiver-answer', 2);
  expect(native.stop).not.toHaveBeenCalled();
});

it('keeps control paused through a short flap without flashing a notice or relabeling later resizes as losses', async () => {
  vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockReturnValue({ x: 0, y: 0, width: 800, height: 600 } as DOMRect);
  for (const epoch of [1, 2]) native.attach.mockResolvedValueOnce({
    session: capable(epoch, 'ready'), language: 'en', control_epoch: epoch,
    native: { ...waiting, transport_epoch: epoch, playing: true, presented_revision: epoch },
  });
  const view = await openViewer();
  const ready = () => native.bounds.mock.calls.at(-1)?.[0].media_ready;
  expect(ready()).toBe(true);
  await publishSession(capable(2, 'reconnecting'));
  expect(ready()).toBe(false);
  expect(view.getByText('Stop extended display')).toBeTruthy();
  await act(async () => { await vi.advanceTimersByTimeAsync(150); });
  expect(view.queryByRole('status')).toBeNull();
  await publishSession(capable(2, 'ready'));
  expect(ready()).toBe(true);
  const current = capable(2, 'ready');
  await publishSession({ ...current, geometry: { ...current.geometry, revision: 3, rtp_timestamp: null } });
  await act(async () => { await vi.advanceTimersByTimeAsync(1_500); });
  expect(ready()).toBe(false);
  expect(view.queryByRole('status')).toBeNull();
  expect(native.attach).toHaveBeenCalledTimes(2);
  expect(native.stop).not.toHaveBeenCalled();
});

it('never lets a late attach or an old frame claim a newer page receiver', async () => {
  native.attach.mockResolvedValueOnce({ session: capable(1, 'connecting'), language: 'en', control_epoch: 1 });
  native.answer.mockResolvedValue(undefined);
  native.attach.mockImplementationOnce(async () => {
    native.session?.({ payload: capable(3, 'reconnecting') });
    native.session?.({ payload: capable(3, 'connecting') });
    return { session: capable(2, 'connecting'), language: 'en',
      native: { ...waiting, transport_epoch: 2, error: 'old decoder' } };
  });
  native.attach.mockResolvedValueOnce({ session: capable(3, 'connecting'), language: 'en', control_epoch: 5 });
  const view = await openViewer();
  expect(native.answer).toHaveBeenCalledExactlyOnceWith('receiver-answer', 1);
  const old = view.container.querySelector('video')!;
  const first = Peer.instances[0];
  const stop = vi.fn();
  act(() => first.ontrack?.({ track: { kind: 'video', stop }, streams: [{} as MediaStream] }));
  await publishSession(capable(1, 'ready'));
  await publishSession(capable(2, 'reconnecting'));
  expect(first.close).toHaveBeenCalledOnce();
  expect(stop).toHaveBeenCalledOnce();
  expect(old.srcObject).toBeNull();
  await publishSession(capable(2, 'connecting'));
  await publishSession(capable(3, 'ready'));
  fireEvent.playing(old);
  await act(async () => { await vi.advanceTimersByTimeAsync(400); });
  expect(view.getByRole('status').textContent).toContain('Restoring the extended display picture');
  expect(native.answer).toHaveBeenCalledTimes(2);
  expect(native.answer).toHaveBeenLastCalledWith('receiver-answer', 3);
  expect(Peer.instances[1].setRemoteDescription).toHaveBeenCalledExactlyOnceWith({ type: 'offer', sdp: 'offer-3' });
  expect(Peer.instances[1].close).not.toHaveBeenCalled();
  expect(native.stop).not.toHaveBeenCalled();
  await act(async () => { await vi.advanceTimersByTimeAsync(30_000); });
  expect(native.stop).toHaveBeenCalledExactlyOnceWith(false, 3);
});

it('withdraws page input until the replacement actually presents its own first matching frame', async () => {
  vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockReturnValue({ x: 0, y: 0, width: 800, height: 600 } as DOMRect);
  native.attach.mockResolvedValueOnce({ session: capable(1, 'connecting'), language: 'en', control_epoch: 1 });
  native.attach.mockResolvedValueOnce({ session: capable(2, 'connecting'), language: 'en', control_epoch: 3 });
  native.answer.mockResolvedValue(undefined);
  let frame!: VideoFrameRequestCallback;
  Object.defineProperty(HTMLVideoElement.prototype, 'requestVideoFrameCallback', {
    configurable: true, value: (callback: VideoFrameRequestCallback) => { frame = callback; return 1; },
  });
  Object.defineProperty(HTMLVideoElement.prototype, 'cancelVideoFrameCallback', { configurable: true, value: () => {} });
  try {
    const view = await openViewer();
    const play = () => {
      const video = view.container.querySelector('video')!;
      Object.defineProperties(video, { videoWidth: { value: 800 }, videoHeight: { value: 600 } });
      fireEvent.playing(video);
    };
    const latest = () => native.bounds.mock.calls.at(-1)?.[0];
    const picture = { presentedFrames: 1, width: 800, height: 600, rtpTimestamp: 1 } as VideoFrameCallbackMetadata;
    await publishSession(capable(1, 'ready'));
    play();
    act(() => frame(0, picture));
    expect(latest().media_ready).toBe(true);
    const retired = frame;
    await publishSession(capable(2, 'reconnecting'));
    expect(latest().media_ready).toBe(false);
    await publishSession(capable(2, 'connecting'));
    await publishSession(capable(2, 'ready'));
    play();
    act(() => retired(1, picture));
    expect(latest().media_ready).toBe(false);
    act(() => frame(2, picture));
    expect(latest()).toMatchObject({ geometry_revision: 2, control_epoch: 3, media_ready: true });
    await publishSession(capable(2, 'ready', false));
    act(() => frame(3, picture));
    await publishSession(capable(2, 'ready'));
    expect(latest().media_ready).toBe(false);
    act(() => frame(4, { ...picture, presentedFrames: 3, rtpTimestamp: 3 }));
    expect(latest().media_ready).toBe(true);
  } finally {
    cleanup();
    delete (HTMLVideoElement.prototype as Partial<HTMLVideoElement>).requestVideoFrameCallback;
    delete (HTMLVideoElement.prototype as Partial<HTMLVideoElement>).cancelVideoFrameCallback;
  }
});

it('handles a fast replacement that overtakes the very first attachment', async () => {
  native.attach.mockImplementationOnce(async () => {
    native.session?.({ payload: capable(2, 'reconnecting') });
    native.session?.({ payload: capable(2, 'connecting') });
    return { session: capable(1, 'connecting'), language: 'en', control_epoch: 1 };
  });
  native.attach.mockResolvedValueOnce({ session: capable(2, 'connecting'), language: 'en', control_epoch: 3 });
  native.answer.mockResolvedValue(undefined);
  await openViewer();
  expect(native.answer).toHaveBeenCalledExactlyOnceWith('receiver-answer', 2);
  expect(native.attach).toHaveBeenCalledTimes(2);
  expect(Peer.instances).toHaveLength(1);
  expect(Peer.instances[0].setRemoteDescription).toHaveBeenCalledExactlyOnceWith({ type: 'offer', sdp: 'offer-2' });
});

it('lets the agent arbitrate a page transport loss and respects an explicit close during retention', async () => {
  native.attach.mockResolvedValueOnce({ session: capable(1, 'connecting'), language: 'en', control_epoch: 1 });
  native.answer.mockResolvedValue(undefined);
  const view = await openViewer();
  await publishSession(capable(1, 'ready'));
  const peer = Peer.instances[0];
  peer.connectionState = 'failed';
  act(() => peer.onconnectionstatechange?.());
  expect(native.interrupted).toHaveBeenCalledExactlyOnceWith(1);
  expect(native.stop).not.toHaveBeenCalled();
  await publishSession(capable(2, 'reconnecting'));
  fireEvent.click(view.getByText('Stop extended display'));
  await publishSession(capable(2, 'connecting'));
  expect(native.stop).toHaveBeenCalledExactlyOnceWith();
  expect(native.attach).toHaveBeenCalledOnce();
  expect(Peer.instances).toHaveLength(1);
});

it('does not turn a native transport loss into a terminal stop, but stops for a decoder failure', async () => {
  native.attach.mockResolvedValueOnce({ session: capable(1, 'ready'), language: 'en', native: { ...waiting, transport_epoch: 1 } });
  const view = await openViewer();
  await publishPicture({ ...waiting, sequence: 1, transport_epoch: 1, transport_error: true, error: 'ice' });
  expect(view.queryByRole('alert')).toBeNull();
  expect(native.stop).not.toHaveBeenCalled();
  expect(native.interrupted).not.toHaveBeenCalled();
  await publishPicture({ ...waiting, sequence: 2, transport_epoch: 1, transport_error: false, error: 'decoder' });
  expect(native.stop).toHaveBeenCalledExactlyOnceWith(false, 1);
  expect(view.getByRole('alert')).toBeTruthy();
});

it('retires an old deadline while the agent owns the grace period and never reopens after expiry', async () => {
  native.attach.mockResolvedValueOnce({ session: capable(1, 'ready'), language: 'en',
    native: { ...waiting, transport_epoch: 1 } });
  const view = await openViewer();
  await act(async () => { await vi.advanceTimersByTimeAsync(29_999); });
  await publishSession(capable(2, 'reconnecting'));
  await act(async () => { await vi.advanceTimersByTimeAsync(15_960); });
  const notice = view.getByRole('status').textContent;
  expect(notice).toContain('Reconnecting extended display…');
  expect(notice).toContain('up to 30 seconds');
  expect(notice).toContain('Older versions may stop sooner');
  await publishSession(capable(3, 'reconnecting'));
  await act(async () => { await vi.advanceTimersByTimeAsync(14_040); });
  expect(view.getByRole('status').textContent).toBe(notice);
  expect(native.stop).not.toHaveBeenCalled();
  await publishSession({ ...capable(3, 'failed'), workspace: null, error: 'display_reconnect_timeout' });
  await publishSession(capable(3, 'connecting'));
  expect(view.getByRole('alert').textContent).toContain('Check your network');
  expect(native.attach).toHaveBeenCalledOnce();
  expect(native.stop).not.toHaveBeenCalled();
});

it('keeps a legacy page transport failure terminal', async () => {
  await openViewer();
  const peer = Peer.instances[0];
  peer.connectionState = 'failed';
  act(() => peer.onconnectionstatechange?.());
  expect(native.stop).toHaveBeenCalledExactlyOnceWith(false);
  expect(native.interrupted).not.toHaveBeenCalled();
});

it.each(['fixed_1600p', 'fixed_1800p', 'follow'] as const)('primes %s before the native answer without a transient default', async mode => {
  const current = { ...session(), workspace: { ...workspace, enhanced: true }, state: 'ready' as const };
  vi.stubGlobal('__OINK_VIEWER_PEER__', current.peer);
  localStorage.setItem(`oink.viewer.resolution.${current.peer}`, mode);
  vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockReturnValue({ x: 0, y: 0, width: 1280, height: 720 } as DOMRect);
  native.attach.mockResolvedValue({ session: current, language: 'en', native: waiting, control_epoch: 1 });
  const view = await openViewer();
  expect(native.attach).toHaveBeenCalledExactlyOnceWith(mode);
  expect(native.bounds.mock.calls[0][0].transport).toBe(mode);
  expect(view.getByRole('option', { name: '2880 × 1800 · HiDPI · ≤ 60 fps' })).toBeTruthy();
  expect(view.getByRole('option', { name: '2560 × 1600 · HiDPI · ≤ 60 fps' })).toBeTruthy();
  await publishSession({ ...current, workspace });
  expect(view.getByRole('option', { name: '2560 × 1600 · HiDPI · 30 fps' })).toBeTruthy();
  expect(view.getByRole('option', { name: '2880 × 1800 · HiDPI · 30 fps' })).toBeTruthy();
  expect(view.queryByRole('button', { name: 'Display performance' })).toBeNull();
});

it('polls only the visible performance disclosure and keeps full-screen controls off the input surface', async () => {
  const current = { ...session(), workspace: { ...workspace, enhanced: true }, state: 'ready' as const };
  native.attach.mockResolvedValue({ session: current, language: 'en',
    native: { sequence: 1, playing: true, presented_revision: 1, error: null }, control_epoch: 2 });
  vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockImplementation(function (this: HTMLElement) {
    return { x: 0, y: 0, width: 1280, height: this.tagName === 'FOOTER' ? 96 : 720 } as DOMRect;
  });
  const view = await openViewer();
  await act(async () => fireEvent.click(view.getByText('Full screen')));
  expect(native.performance).not.toHaveBeenCalled();
  act(() => native.toolbar?.({ payload: true }));
  const label = { name: 'Display performance' };
  await act(async () => fireEvent.click(view.getByRole('button', label)));
  expect(native.performance).toHaveBeenCalledExactlyOnceWith();
  expect(view.getByRole('region', label).textContent).toContain('—');
  expect(native.bounds.mock.calls.at(-1)?.[0]).toMatchObject({ media_ready: false, overlay_height: 96 });
  act(() => native.toolbar?.({ payload: false }));
  expect(view.queryByRole('region', label)).toBeNull();
  expect(native.bounds.mock.calls.at(-1)?.[0]).toMatchObject({ media_ready: true, overlay_height: 0 });
  await act(async () => { await vi.advanceTimersByTimeAsync(5000); });
  expect(native.performance).toHaveBeenCalledOnce();
});

it('exercises the real disclosure in the enhanced viewer fixture without IPC', async () => {
  const view = render(<ViewerPreview />);
  const toggle = view.container.querySelector<HTMLButtonElement>('.display-monitor')!;
  fireEvent.click(toggle);
  expect(view.getByRole('region').textContent).toContain('58.9 fps');
  fireEvent.change(view.getByRole('combobox'), { target: { value: 'fixed_1200p' } });
  expect(view.getByRole('region').textContent).toContain('29.8 fps');
  expect(native.performance).not.toHaveBeenCalled();
  expect(native.attach).not.toHaveBeenCalled();
});

it('reports only actually presented page frames from the current visible geometry and control epoch', async () => {
  const current = { ...session(), workspace: { ...workspace, enhanced: true }, state: 'ready' as const };
  native.attach.mockResolvedValue({ session: current, language: 'en', control_epoch: 3 });
  native.answer.mockResolvedValue(undefined);
  let frame!: (now: number, metadata: VideoFrameCallbackMetadata) => void;
  const present = (presentedFrames: number, rtpTimestamp: number) => act(() => {
    frame(performance.now(), { presentedFrames, width: 800, height: 600, rtpTimestamp } as VideoFrameCallbackMetadata);
  });
  Object.defineProperty(HTMLVideoElement.prototype, 'requestVideoFrameCallback', {
    configurable: true, value: (callback: typeof frame) => { frame = callback; return 1; },
  });
  Object.defineProperty(HTMLVideoElement.prototype, 'cancelVideoFrameCallback', { configurable: true, value: () => {} });
  try {
    const view = await openViewer();
    fireEvent.playing(view.container.querySelector('video')!);
    present(1, 12);
    const resized = { ...current, geometry: { ...current.geometry, revision: 2, rtp_timestamp: 6000 } };
    await publishSession(resized);
    present(20, 5999);
    await act(async () => { await vi.advanceTimersByTimeAsync(2000); });
    expect(native.stats).not.toHaveBeenCalled();
    present(21, 6000);
    vi.advanceTimersByTime(1900);
    present(100, 6400);
    await act(async () => { await vi.advanceTimersByTimeAsync(100); });
    expect(native.stats).toHaveBeenCalledExactlyOnceWith({
      revision: 2, control_epoch: 3, presented_frames: 79, dropped_frames: 0,
      window_ms: 2000, width: 800, height: 600,
    });
    await publishSession({ ...resized, workspace: { ...resized.workspace, visible: false } });
    await act(async () => { await vi.advanceTimersByTimeAsync(4000); });
    expect(native.stats).toHaveBeenCalledOnce();
  } finally {
    cleanup();
    delete (HTMLVideoElement.prototype as Partial<HTMLVideoElement>).requestVideoFrameCallback;
    delete (HTMLVideoElement.prototype as Partial<HTMLVideoElement>).cancelVideoFrameCallback;
  }
});

it('waits for attachment, remembers only explicit choices per Mac and preserves them across minimize', async () => {
  vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockReturnValue({ x: 0, y: 0, width: 1280, height: 720 } as DOMRect);
  const write = vi.spyOn(Storage.prototype, 'setItem');
  const current = { ...session(), workspace, state: 'ready' as const };
  native.attach.mockResolvedValue({ session: current, language: 'en', native: waiting, control_epoch: 2 });
  const first = await openViewer();
  expect(write).not.toHaveBeenCalled();
  fireEvent.change(first.getByRole('combobox'), { target: { value: 'fixed_1600p' } });
  expect(write).toHaveBeenCalledTimes(1);
  await publishSession({ ...current, workspace: { ...workspace, visible: false } });
  await publishSession(current);
  expect((first.getByRole('combobox') as HTMLSelectElement).value).toBe('fixed_1600p');
  first.unmount();
  native.bounds.mockClear();
  const second = await openViewer();
  expect(native.bounds.mock.calls[0][0]).toMatchObject({ transport: 'fixed_1600p', control_epoch: 2 });
  second.unmount();
  native.attach.mockResolvedValue({ session: { ...current, peer: 'e'.repeat(64) }, language: 'en', native: waiting });
  const other = await openViewer();
  expect((other.getByRole('combobox') as HTMLSelectElement).value).toBe('fixed_1200p');
  expect(write).toHaveBeenCalledTimes(1);
});

it('lets a legacy display change size locally without accepting remote controls or requiring storage', async () => {
  vi.spyOn(Storage.prototype, 'getItem').mockImplementation(() => { throw new DOMException('Blocked', 'SecurityError'); });
  vi.spyOn(Storage.prototype, 'setItem').mockImplementation(() => { throw new DOMException('Blocked', 'SecurityError'); });
  const view = await openViewer();
  const select = view.getByRole('combobox') as HTMLSelectElement;
  expect(select.value).toBe('fixed_1200p');
  fireEvent.change(select, { target: { value: 'fixed_800p' } });
  act(() => native.resolution?.({ payload: request }));
  expect(select.value).toBe('fixed_800p');
  expect(native.answer).toHaveBeenCalledOnce();
});

it.each([true, false])('applies an early source request once, ignoring old epochs, generations and ended sessions (%s)', async early => {
  vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockReturnValue({ x: 0, y: 0, width: 1280, height: 720 } as DOMRect);
  const current = { ...session(), workspace, state: 'ready' as const };
  const write = vi.spyOn(Storage.prototype, 'setItem');
  native.attach.mockImplementationOnce(async () => {
    native.session?.({ payload: current });
    if (early) native.resolution?.({ payload: request });
    return { session: current, language: 'en', native: waiting,
      control_epoch: early ? 2 : 3, resolution_request: early ? null : request };
  });
  const view = await openViewer();
  expect(native.bounds.mock.calls[0][0]).toMatchObject({ transport: 'fixed_1800p', control_epoch: 3 });
  const select = view.getByRole('combobox') as HTMLSelectElement;
  expect(select.value).toBe('fixed_1800p');
  fireEvent.change(select, { target: { value: 'follow' } });
  for (const stale of [request, { ...request, epoch: 2 }, { ...request, epoch: 4, generation: 6 },
    { ...request, epoch: 5, session_id: 'd'.repeat(32) }]) {
    act(() => native.resolution?.({ payload: stale }));
  }
  expect(select.value).toBe('follow');
  act(() => native.resolution?.({ payload: { ...request, epoch: 6, resolution: 'fixed_800p' } }));
  expect(select.value).toBe('fixed_800p');
  expect(native.bounds.mock.calls.at(-1)?.[0]).toMatchObject({ transport: 'fixed_800p', control_epoch: 6 });
  await publishSession({ ...current, state: 'closed' });
  act(() => native.resolution?.({ payload: { ...request, epoch: 7 } }));
  expect(write).toHaveBeenCalledTimes(3);
  expect(write.mock.calls.at(-1)?.[1]).toBe('fixed_800p');
});

it('keeps focused full-screen controls open while the pointer or a native popup moves above the edge', async () => {
  const view = await openViewer();
  await act(async () => fireEvent.click(view.getByText('Full screen')));
  fireEvent(window, new MouseEvent('pointermove', { clientY: window.innerHeight - 22 }));
  const select = view.getByRole('combobox');
  act(() => select.focus());
  fireEvent(window, new MouseEvent('pointermove', { clientY: window.innerHeight - 250 }));
  act(() => native.toolbar?.({ payload: false }));
  expect(view.getByRole('combobox')).toBe(select);
  fireEvent.change(select, { target: { value: 'fixed_1000p' } });
  expect(view.getByRole('combobox')).toBe(select);
  fireEvent.keyDown(select, { key: 'Escape' });
  expect(view.queryByRole('combobox')).toBeNull();
  fireEvent.keyDown(window, { key: 'Tab' });
  expect(document.activeElement).toBe(select);
  expect(native.fullscreen).toHaveBeenCalledOnce();
});

it.each(['native', 'page'])('excludes the minimized wait for the first picture on the %s receiver', async receiver => {
  const current = { ...session(), workspace, state: 'ready' as const };
  native.answer.mockResolvedValue(undefined);
  native.attach.mockResolvedValue({ session: current, language: 'en', native: receiver === 'native' ? waiting : null });
  await openViewer();
  await publishSession({ ...current, workspace: { ...workspace, visible: false } });
  await act(async () => { await vi.advanceTimersByTimeAsync(60_000); });
  expect(native.stop).not.toHaveBeenCalled();
  await publishSession(current);
  await act(async () => { await vi.advanceTimersByTimeAsync(30_000); });
  expect(native.stop).toHaveBeenCalledExactlyOnceWith(false);
});
let sequence = 0;
/** Publishes a native status as the next change, or with an explicit sequence. */
async function publishPicture(status: Omit<NativeStatus, 'sequence'> & { sequence?: number }) {
  sequence += 1;
  await act(async () => { native.picture?.({ payload: { sequence, ...status } }); });
}

it('leaves a natively presented stream to the window: no page receiver, no second answer', async () => {
  native.attach.mockResolvedValue({ session: session(), language: 'en', native: waiting });
  vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockReturnValue({ x: 0, y: 0, width: 800, height: 600 } as DOMRect);
  const view = await openViewer();
  expect(Peer.instances).toHaveLength(0);
  expect(native.answer).not.toHaveBeenCalled();
  expect(view.getByRole('status').textContent).toBe('Connecting to the extended display…');
  expect(view.queryByText('800 × 600')).toBeNull();
  // The window answered: the session is ready, and its picture arrives.
  await publishSession({ ...session(), state: 'ready', offer_sdp: null });
  expect(Peer.instances).toHaveLength(0);
  expect(native.bounds.mock.calls.at(-1)?.[0].media_ready).toBe(false);
  await publishPicture({ playing: true, presented_revision: 0, error: null });
  expect(view.container.querySelector('.window-viewer__status')).toBeNull();
  expect(native.bounds.mock.calls.at(-1)?.[0].media_ready).toBe(false);
  await publishPicture({ playing: true, presented_revision: 1, error: null });
  expect(native.bounds.mock.calls.at(-1)?.[0]).toMatchObject({
    media_ready: true, geometry_revision: 1, rect: { x: 0, y: 0, width: 800, height: 600 },
  });
  expect(view.getByText('800 × 600')).toBeTruthy();
  act(() => native.rate?.({ payload: [1, 28, 0] }));
  expect(view.getByText('28 fps')).toBeTruthy();
  // The source resized: the picture of the previous geometry no longer admits input.
  const resized = { ...session().geometry, revision: 2, width: 1600, height: 900, rtp_timestamp: 9000 };
  await publishSession({ ...session(), state: 'ready', offer_sdp: null, geometry: resized });
  expect(native.bounds.mock.calls.at(-1)?.[0]).toMatchObject({ media_ready: false, geometry_revision: 2 });
  await publishPicture({ playing: true, presented_revision: 2, error: null });
  act(() => native.rate?.({ payload: [1, 28, 0] }));
  expect(view.queryByText('28 fps')).toBeNull();
  expect(native.bounds.mock.calls.at(-1)?.[0]).toMatchObject({ media_ready: true, geometry_revision: 2 });
  await act(async () => { await vi.advanceTimersByTimeAsync(60_000); });
  expect(native.stop).not.toHaveBeenCalled();
  expect(native.stats).not.toHaveBeenCalled();
});

it('keeps a native status that overtook the attach reply', async () => {
  let attached!: (value: { session: WindowSession; language: string; native: NativeStatus }) => void;
  native.attach.mockReturnValue(new Promise(resolve => { attached = resolve; }));
  vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockReturnValue({ x: 0, y: 0, width: 800, height: 600 } as DOMRect);
  const view = await openViewer();
  await publishPicture({ playing: true, presented_revision: 1, error: null });
  await act(async () => { attached({ session: { ...session(), state: 'ready', offer_sdp: null }, language: 'en', native: waiting }); });
  expect(view.container.querySelector('.window-viewer__status')).toBeNull();
  expect(native.bounds.mock.calls.at(-1)?.[0].media_ready).toBe(true);
  expect(Peer.instances).toHaveLength(0);
});

it('keeps the newest native status when an older one arrives after it', async () => {
  native.attach.mockResolvedValue({ session: session(), language: 'en', native: waiting });
  vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockReturnValue({ x: 0, y: 0, width: 800, height: 600 } as DOMRect);
  await openViewer();
  await publishSession({ ...session(), state: 'ready', offer_sdp: null });
  // The geometry change (no picture of it yet) was computed first but is delivered last.
  await publishPicture({ sequence: 3, playing: true, presented_revision: 1, error: null });
  await publishPicture({ sequence: 2, playing: true, presented_revision: 0, error: null });
  expect(native.bounds.mock.calls.at(-1)?.[0].media_ready).toBe(true);
});

it('ends the session when the native picture fails or never appears', async () => {
  native.attach.mockResolvedValue({ session: session(), language: 'en', native: waiting });
  vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockReturnValue({ x: 0, y: 0, width: 800, height: 600 } as DOMRect);
  const view = await openViewer();
  await publishSession({ ...session(), state: 'ready', offer_sdp: null });
  await publishPicture({ playing: true, presented_revision: 1, error: null });
  expect(native.bounds.mock.calls.at(-1)?.[0].media_ready).toBe(true);
  await publishPicture({ playing: true, presented_revision: 1, error: 'the H.264 decoder keeps failing' });
  expect(native.stop).toHaveBeenCalledExactlyOnceWith(false);
  expect(view.getByRole('alert').textContent).toBe('The window connection was lost');
  expect(native.bounds.mock.calls.at(-1)?.[0].media_ready).toBe(false);
  cleanup();

  native.stop.mockClear();
  const silent = await openViewer();
  await act(async () => { await vi.advanceTimersByTimeAsync(29_999); });
  expect(native.stop).not.toHaveBeenCalled();
  await act(async () => { await vi.advanceTimersByTimeAsync(1); });
  expect(native.stop).toHaveBeenCalledExactlyOnceWith(false);
  expect(silent.getByRole('alert')).toBeTruthy();
});
