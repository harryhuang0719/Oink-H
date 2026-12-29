// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, beforeAll, expect, it, vi } from 'vitest';
import { OinkProvider } from 'oink-ui';
import { setLanguage, tr } from '../i18n';
import { SideContextMenu } from './DeviceMenu';
import type { SideContextMenuProps } from './DeviceMenu';
import type { Device } from './types';

beforeAll(() => {
  Object.defineProperty(window, 'matchMedia', { value: () => ({ matches: false, addEventListener() {}, removeEventListener() {} }) });
});
afterEach(() => { cleanup(); setLanguage('en'); });

const tools = { moving: false, snapActive: vi.fn(), scenes: vi.fn() };
const remote: Device = {
  id: 'remote', name: 'Remote', os: 'win', group: 'online', ip: '', port: 0, latency: 3, lastSeen: null,
  cursor: 'remote', screen: 'shared', screenSharing: true, mouse: 'shared', keyboard: 'shared', clipboard: 'shared', canDisableMouse: true,
  speaker: { mode: 'unused', volume: 50, volumeKnown: true, muted: false, canMakeExit: true }, gameMode: 'auto',
};
function menu(props: Partial<SideContextMenuProps> & { target: string }) {
  const noop = () => {};
  const handlers = { onShare: vi.fn(), onScreensHidden: vi.fn(), onHideScreen: vi.fn() };
  render(<OinkProvider defaultMotion="reduced"><SideContextMenu
    devices={[remote]} requests={[]} nearby={[]}
    onGameMode={noop} onPause={noop} onLeave={noop} onEditAddress={noop}
    onSpeaker={noop}
    onAccept={noop} onReject={noop} onPair={noop} onBlock={noop} {...handlers} {...props}
  ><button data-ctx={props.target}>Target</button></SideContextMenu></OinkProvider>);
  fireEvent.contextMenu(screen.getByRole('button', { name: 'Target' }));
  return handlers;
}
const items = async () => [...(await screen.findByRole('menu')).querySelectorAll('[role^="menuitem"]')].map(i => i.textContent);

it.each(['request', 'nearby'] as const)('blocks the selected %s without starting or rejecting a pair', async kind => {
  const peer = { id: kind === 'request' ? 'pair-id' : 'peer-id', device: 'peer-id',
    compatible: true, name: 'Peer', os: 'win' as const, ip: '', port: 47470, deviceId: 'fingerprint',
    revision: '1', sourceCount: 1, targetCount: 1 };
  const onBlock = vi.fn(), onPair = vi.fn(), onAccept = vi.fn(), onReject = vi.fn();
  menu({ target: `${kind}:${peer.id}`, requests: kind === 'request' ? [peer] : [],
    nearby: kind === 'nearby' ? [peer] : [], onBlock, onPair, onAccept, onReject });
  fireEvent.click(await screen.findByRole('menuitem', { name: 'Block' }));
  expect(onBlock).toHaveBeenCalledExactlyOnceWith(peer);
  expect(onPair).not.toHaveBeenCalled();
  expect(onAccept).not.toHaveBeenCalled();
  expect(onReject).not.toHaveBeenCalled();
});

it.each([false, true])('can revoke an existing offline viewer grant but cannot add one (allowed=%s)', async allowed => {
  setLanguage('zh-Hans');
  const grant = { peer: remote.id, scope: 'a'.repeat(64), allowed };
  const setAccess = vi.fn();
  menu({ target: 'device:remote', devices: [{ ...remote, group: 'offline' }],
    display: { role: 'source', active: new Set(), status: new Map(), pending: null, paused: false, live: { sessions: [] }, control: vi.fn(),
      needsRecording: false, grants: [grant], saving: null, setAccess, start: vi.fn(), restore: vi.fn(), stop: vi.fn(), moveActive: vi.fn(), ...tools } });
  await screen.findByRole('menu');
  const item = screen.queryByRole('menuitemcheckbox', { name: '允许这台设备发起扩展屏并回传键鼠' });
  if (allowed) {
    expect(item?.getAttribute('aria-checked')).toBe('true');
    fireEvent.click(item!);
    expect(setAccess).toHaveBeenCalledExactlyOnceWith(grant);
  } else {
    expect(item).toBeNull();
    expect(setAccess).not.toHaveBeenCalled();
  }
});

const rect = { x: 0, y: 0, width: 2560, height: 1600 };
const live = {
  id: 'open', peer: remote.id, display: true, state: 'ready', source_display_key: 'desktop',
  geometry: { revision: 1, rect, width: rect.width, height: rect.height, rtp_timestamp: 1 }, offer_sdp: null, error: null,
  source_window: { id: 1, pid: 0, app_name: 'Mac', title: '', rect },
} as const;

it.each([
  ['移动前台窗口', null], ['将前台窗口移到扩展屏左半边', 'left'],
  ['将前台窗口移到扩展屏右半边', 'right'], ['让前台窗口填满扩展屏可用区域', 'fill'],
] as const)('performs %s only from the local Mac without a viewer command', async (name, tile) => {
  setLanguage('zh-Hans');
  const moveActive = vi.fn(), snapActive = vi.fn(), control = vi.fn();
  menu({ target: 'device:remote', display: {
    role: 'source', active: new Set([remote.id]), status: new Map(), pending: null, paused: false,
    needsRecording: false, grants: [], saving: null, setAccess: vi.fn(), start: vi.fn(), restore: vi.fn(), stop: vi.fn(),
    ...tools, sourceId: live.id, moveActive, snapActive, control, live: { sessions: [{
      ...live, direction: 'source', workspace: { visible: true, resolution: 'fixed_1600p', docked_to: null },
    }] },
  } });
  fireEvent.click(await screen.findByRole('menuitem', { name }));
  if (tile) {
    expect(snapActive).toHaveBeenCalledExactlyOnceWith(live.id, tile);
    expect(moveActive).not.toHaveBeenCalled();
  } else {
    expect(moveActive).toHaveBeenCalledExactlyOnceWith(live.id);
    expect(snapActive).not.toHaveBeenCalled();
  }
  expect(control).not.toHaveBeenCalled();
});

it('offers the confirmed mode and sends a new resolution to the live viewer from the peer menu', async () => {
  setLanguage('en');
  const control = vi.fn();
  menu({ target: 'device:remote', devices: [{ ...remote, os: 'mac' }], display: {
    role: 'viewer', active: new Set([remote.id]), status: new Map(), pending: null, paused: false,
    needsRecording: false, grants: [], saving: null, setAccess: vi.fn(), start: vi.fn(), restore: vi.fn(), stop: vi.fn(),
    ...tools, control, moveActive: vi.fn(), live: { sessions: [{
      ...live, direction: 'viewer',
      workspace: { visible: false, resolution: 'fixed_1600p', docked_to: null, enhanced: true },
    }] },
  } });
  const resolution = await screen.findByRole('menuitem', { name: 'Stream resolution' });
  expect(screen.getByRole('menuitem', { name: 'Return to extended display' })).toBeTruthy();
  resolution.focus();
  fireEvent.keyDown(resolution, { key: 'ArrowRight' });
  const current = await screen.findByRole('menuitemradio', { name: /2560 × 1600/ });
  expect(current.getAttribute('aria-checked')).toBe('true');
  expect(screen.getByRole('menuitemradio', { name: /2880 × 1800 · HiDPI · ≤ 60 fps/ })).toBeTruthy();
  fireEvent.click(screen.getByRole('menuitemradio', { name: /Follow window/ }));
  expect(control).toHaveBeenCalledExactlyOnceWith('open', { kind: 'resolution', resolution: 'follow' });
});

it('draws device glyphs at menu icon size, like the prototype', async () => {
  menu({ target: 'device:remote' });
  for (const name of ['Input devices', 'Game mode', 'Set as audio output']) {
    const svg = (await screen.findByRole('menuitem', { name })).querySelector('svg');
    expect(svg?.parentElement?.classList.contains('devmenu__glyph'), name).toBe(true);
  }
});

it('lists the online device items in prototype order with a danger kick', async () => {
  menu({ target: 'device:remote', screens: [{ id: 'remote:1', device: 'remote', name: 'Display 1', hidden: false }] });
  expect(await items()).toEqual(['Lock pointer', 'Hide all screens', 'Input devices', 'Game mode', 'Set as audio output', 'Pause sharing', 'Remove from group']);
  expect(screen.getByRole('menuitem', { name: 'Remove from group' }).className).toMatch(/danger/);
});

it('shows an open lock to unlock a locked pointer', async () => {
  menu({ target: 'device:remote', devices: [{ ...remote, cursor: 'locked' }] });
  const item = await screen.findByRole('menuitem', { name: 'Unlock pointer' });
  expect(item.querySelector('path')?.getAttribute('d')).toBe('M7.2 9V6.6a2.8 2.8 0 0 1 5.5-.7');
});

it('offers show all once any screen of the device is hidden', async () => {
  const handlers = menu({ target: 'device:remote', screens: [
    { id: 'remote:1', device: 'remote', name: 'Display 1', hidden: true },
    { id: 'remote:2', device: 'remote', name: 'Display 2', hidden: false },
  ] });
  expect(await items()).not.toContain('Show screen');
  fireEvent.click(screen.getByRole('menuitem', { name: 'Show all screens' }));
  expect(handlers.onScreensHidden).toHaveBeenCalledWith('remote', false);
});

it('hides all screens while none is hidden', async () => {
  const handlers = menu({ target: 'device:remote', screens: [{ id: 'remote:1', device: 'remote', name: 'Display 1', hidden: false }] });
  fireEvent.click(await screen.findByRole('menuitem', { name: 'Hide all screens' }));
  expect(handlers.onScreensHidden).toHaveBeenCalledWith('remote', true);
});

it('offers only hiding on a screen', async () => {
  const handlers = menu({ target: 'screen:remote:1', screens: [{ id: 'remote:1', device: 'remote', name: 'Display 1', hidden: false }] });
  expect(await items()).toEqual(['Hide this screen']);
  expect(screen.queryByRole('spinbutton')).toBeNull();
  fireEvent.click(screen.getByRole('menuitem', { name: 'Hide this screen' }));
  expect(handlers.onHideScreen).toHaveBeenCalledWith('remote:1');
});

it.each(['self','online'] as const)('permission actions stay on the owning device (%s)',async group=>{
  setLanguage('en');
  const grant=vi.fn();
  menu({target:'device:remote',devices:[{...remote,group,inputPermissionMissing:true,
    microphone:{mode:'idle',permissionGranted:false,virtualReady:true,volume:100,muted:false,canSetVolume:false}}],
    onGrantPermission:grant,onMicrophone:vi.fn()});
  const input=await screen.findByRole('menuitem',{name:'Input devices'});
  input.focus();
  fireEvent.keyDown(input,{key:'ArrowRight'});
  await screen.findByText('Microphone');
  if(group==='self') {
    expect(screen.getByRole('radio',{name:'Send'}).getAttribute('disabled')).not.toBeNull();
    expect(screen.getByRole('radio',{name:'Receive'}).getAttribute('disabled')).toBeNull();
    const inputGrant=screen.getAllByRole('button',{name:'Input Monitoring permission missing, grant access'});
    fireEvent.click(inputGrant[0]);
    expect(grant).toHaveBeenCalledWith('remote','input_monitoring');
  } else {
    expect(screen.queryByRole('button',{name:/permission missing, grant access/})).toBeNull();
    expect(grant).not.toHaveBeenCalled();
  }
});

it('keeps a failed source checked so it can stop forwarding', async () => {
  const source: Device = {...remote, speaker:{...remote.speaker, mode:'fault', configuredMode:'source'}, actionability:{speaker:'invoke'}};
  const exit: Device = {...remote, id:'exit', name:'Exit', speaker:{...remote.speaker, mode:'fault', configuredMode:'receiver'}};
  const handlers = menu({target:'device:remote', devices:[source,exit]});
  const item = await screen.findByRole('menuitemcheckbox', {name:'Forward audio to Exit'});
  expect(item.getAttribute('aria-checked')).toBe('true');
  fireEvent.click(item);
  expect(handlers.onShare).toHaveBeenCalledExactlyOnceWith('remote','speaker','unused');
});

it('can stop a failed source even while no exit is online', async () => {
  const source: Device = {...remote, speaker:{...remote.speaker, mode:'fault', configuredMode:'source'}, actionability:{speaker:'invoke'}};
  const handlers=menu({target:'device:remote',devices:[source]});
  fireEvent.click(await screen.findByRole('menuitem',{name:'Stop sharing'}));
  expect(handlers.onShare).toHaveBeenCalledExactlyOnceWith('remote','speaker','unused');
});

it.each([
  ['zh-Hans', '禁用该设备的鼠标（防误触）', '禁用该设备的键盘（防误触）'],
  ['en', 'Disable this device’s mouse (prevents accidental input)', 'Disable this device’s keyboard (prevents accidental input)'],
  ['ja', 'このデバイスのマウスを無効にする（誤操作防止）', 'このデバイスのキーボードを無効にします（誤操作防止）'],
  ['ko', '이 기기의 마우스 비활성화 (오조작 방지)', '이 기기의 키보드를 비활성화합니다 (오조작 방지)'],
] as const)('%s explains why mouse and keyboard can be disabled', async (language, mouse, keyboard) => {
  setLanguage(language);
  menu({ target: 'device:remote' });
  const input = await screen.findByRole('menuitem', { name: tr('输入设备') });
  input.focus();
  fireEvent.keyDown(input, { key: 'ArrowRight' });
  await screen.findByRole('radio', { name: `${tr('禁用')}：${mouse}` });
  const labels = [...document.querySelectorAll('[aria-label]')].map(el => el.getAttribute('aria-label'));
  expect(labels.some(label => label?.endsWith(mouse))).toBe(true);
  expect(labels.some(label => label?.endsWith(keyboard))).toBe(true);
});

it('offers whole-device hide for offline canvas screens and device rows', async () => {
  const handlers = menu({ target: 'screen:remote:1', devices: [{ ...remote, group: 'offline' }],
    screens: [{ id: 'remote:1', device: 'remote', name: 'One', hidden: false }] });
  fireEvent.click(await screen.findByRole('menuitem', { name: 'Hide all screens' }));
  expect(handlers.onScreensHidden).toHaveBeenCalledWith('remote', true);
  expect(handlers.onHideScreen).not.toHaveBeenCalled();
});
it('allows offline device rows to show hidden screens', async () => {
  const handlers = menu({ target: 'device:remote', devices: [{ ...remote, group: 'offline', screenSharing: false }] });
  fireEvent.click(await screen.findByRole('menuitem', { name: 'Show all screens' }));
  expect(handlers.onScreensHidden).toHaveBeenCalledWith('remote', false);
});

it('offers single-screen hide for an online rigid computer', async () => {
  const handlers = menu({ target: 'screen:remote:1',
    screens: [{ id: 'remote:1', device: 'remote', name: 'One', hidden: false }] });
  fireEvent.click(await screen.findByRole('menuitem', { name: 'Hide this screen' }));
  expect(handlers.onHideScreen).toHaveBeenCalledWith('remote:1');
  expect(handlers.onScreensHidden).not.toHaveBeenCalled();
});

it.each(['self', 'online'] as const)('disables unavailable resume for a paused %s device while keeping screen edits available', async group => {
  setLanguage('en');
  const onPause = vi.fn();
  menu({ target: 'device:remote', devices: [{ ...remote, group, paused: true, pauseReason: 'remote_desktop', canPause: false }], onPause,
    screens: [{ id: 'remote:1', device: 'remote', name: 'Display', hidden: false }] });
  const resume = await screen.findByRole('menuitem', { name: 'Resume sharing' });
  expect(resume.getAttribute('aria-disabled')).toBe('true');
  fireEvent.click(resume);
  expect(onPause).not.toHaveBeenCalled();
  expect((await screen.findByRole('menuitem', { name: 'Hide all screens' })).getAttribute('aria-disabled')).not.toBe('true');
});
