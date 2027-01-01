// @vitest-environment jsdom
import { StrictMode } from 'react';
import { act, cleanup, fireEvent, render, screen, within } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { OinkProvider } from 'oink-ui';
import { agent } from '../api/store';
import { setLanguage } from '../i18n';
import { DeviceTools } from './DeviceTools';
import type { DropSnapshot, ToolsApi } from './requests';
import { sampleTools } from './tools.fixture';

beforeEach(() => {
  vi.useFakeTimers();
  vi.stubGlobal('ResizeObserver', class { observe() {} unobserve() {} disconnect() {} });
  vi.stubGlobal('matchMedia', () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
  setLanguage('en');
});
afterEach(() => { cleanup(); agent.reset(); vi.useRealTimers(); vi.restoreAllMocks(); vi.unstubAllGlobals(); setLanguage('en'); });

async function mount(api: ToolsApi, paused = false) {
  await act(async () => {
    render(<StrictMode><OinkProvider locale="en-US" defaultMotion="reduced">
      <DeviceTools container={null} api={api} expanded devices={[]} paused={paused}/>
    </OinkProvider></StrictMode>);
  });
}
const button = (name: string) => screen.getByRole('button', { name }) as HTMLButtonElement;
async function click(name: string) {
  await act(async () => { fireEvent.click(button(name)); });
}
async function target(value: string) {
  await act(async () => { fireEvent.change(screen.getByRole('combobox'), { target: { value } }); });
}

it('shows staged batches and offers without revealing names or stealing focus on a notification', async () => {
  const api = sampleTools(new URLSearchParams('empty'));
  const drop = vi.spyOn(api, 'drop');
  await mount(api);
  button('Oink Doctor').focus();
  await api.pick(false);
  await act(async () => agent.receive({ type: 'oink_drop_changed' }));
  expect(document.activeElement).toBe(button('Oink Doctor'));
  expect(screen.queryByRole('dialog')).toBeNull();
  expect(screen.queryByText('Planning.xlsx')).toBeNull();
  expect(button('Oink Drop').textContent).toContain('1');
  await click('Oink Drop');
  expect(screen.getByText('Planning.xlsx')).toBeTruthy();
  expect(button('Send').disabled).toBe(true);
  expect((screen.getByRole('option', { name: /Update required/ }) as HTMLOptionElement).disabled).toBe(true);
  expect((screen.getByRole('option', { name: /Offline/ }) as HTMLOptionElement).disabled).toBe(true);
  await target('remote');
  expect(drop.mock.calls.every(([command]) => command.kind === 'list')).toBe(true);
  await click('Send');
  expect(drop).toHaveBeenCalledWith({ kind: 'send', peer: 'remote', selection: 'item-1' });
  expect(screen.getByText('Waiting for recipient')).toBeTruthy();
  await click('Cancel');
  expect(screen.getByText('Cancelled')).toBeTruthy();
  await click('Clear finished');
  expect(screen.queryByText('Planning.xlsx')).toBeNull();
});

it('uses the native selection boundary, handles cancellation, and dismisses without transmission', async () => {
  const api = sampleTools(new URLSearchParams('empty'));
  const pick = vi.spyOn(api, 'pick').mockResolvedValueOnce(false);
  const drop = vi.spyOn(api, 'drop');
  await mount(api);
  await click('Oink Drop');
  await click('Choose files');
  expect(pick).toHaveBeenCalledExactlyOnceWith(false);
  expect(screen.queryByRole('combobox')).toBeNull();
  await click('Choose folders');
  expect(pick).toHaveBeenLastCalledWith(true);
  expect(screen.getByText('Project notes')).toBeTruthy();
  await click('Remove selection');
  expect(screen.queryByText('Project notes')).toBeNull();
  expect(drop.mock.calls.filter(([cmd]) => cmd.kind !== 'list')).toEqual([[{ kind: 'dismiss', selection: 'item-1' }]]);
});

it('keeps incoming consent available with sending disabled but blocks selection and probing', async () => {
  const api = sampleTools(new URLSearchParams('receive-only'));
  await mount(api);
  await click('Oink Drop');
  expect(button('Choose files').disabled).toBe(true);
  expect(button('Choose folders').disabled).toBe(true);
  await click('Accept files');
  expect(screen.queryByRole('button', { name: 'Accept files' })).toBeNull();
  await click('Close');
  await click('Oink Doctor');
  await target('remote');
  expect(button('Two-way file test').disabled).toBe(true);
});

it('does not approve an expired or replaced offer, and retry only lists', async () => {
  const api = sampleTools(new URLSearchParams());
  const drop = vi.spyOn(api, 'drop');
  const queue = await api.drop({ kind: 'list' });
  await mount(api);
  await click('Oink Drop');
  const progress = screen.getByRole('progressbar') as HTMLProgressElement;
  expect(progress.position).toBe(0.5);
  expect(screen.getByText('50%')).toBeTruthy();
  drop.mockResolvedValueOnce({ ...queue, entries: [{ ...queue.entries[0], names: ['Other.txt'] }] });
  await click('Accept files');
  expect(screen.getByRole('alert').textContent).toMatch(/changed/);
  expect(screen.queryByText('Q4 Review.pdf')).toBeNull();
  await click('Retry');
  expect(drop.mock.calls.every(([cmd]) => cmd.kind === 'list')).toBe(true);
  await click('Decline');
  expect(drop).toHaveBeenCalledWith({ kind: 'decline', id: 'offer' });
  expect(screen.queryByRole('button', { name: 'Accept files' })).toBeNull();
});

it('sends a single approval for a double activation, and reveals only the completed incoming batch', async () => {
  const reveal = vi.fn();
  const api = sampleTools(new URLSearchParams(), 'Windows PC', reveal);
  const drop = vi.spyOn(api, 'drop');
  await mount(api);
  await click('Oink Drop');
  const accept = button('Accept files');
  await act(async () => { fireEvent.click(accept); fireEvent.click(accept); });
  expect(drop.mock.calls.filter(([cmd]) => cmd.kind === 'accept')).toEqual([[{ kind: 'accept', id: 'offer' }]]);
  const row = screen.getByText('Q4 Review.pdf').closest('[data-phase="ready"]') as HTMLElement;
  await act(async () => { fireEvent.click(within(row).getByRole('button', { name: 'Show in folder' })); });
  expect(drop).toHaveBeenCalledWith({ kind: 'reveal', id: 'offer' });
  expect(reveal).toHaveBeenCalledExactlyOnceWith('Q4 Review.pdf');
});

it('cancels pending approval and clears private data when hidden, with no hidden polls', async () => {
  const api = sampleTools(new URLSearchParams());
  const queue = await api.drop({ kind: 'list' });
  const drop = vi.spyOn(api, 'drop');
  await mount(api);
  await click('Oink Drop');
  let finish!: (q: DropSnapshot) => void;
  drop.mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
  await click('Accept files');
  vi.spyOn(document, 'hidden', 'get').mockReturnValue(true);
  await act(async () => { document.dispatchEvent(new Event('visibilitychange')); finish(queue); });
  expect(screen.queryByRole('dialog')).toBeNull();
  expect(drop.mock.calls.every(([cmd]) => cmd.kind === 'list')).toBe(true);
  drop.mockClear();
  await act(async () => { agent.receive({ type: 'oink_drop_changed' }); await vi.advanceTimersByTimeAsync(5000); });
  expect(drop).not.toHaveBeenCalled();
});

it('invalidates an otherwise matching approval when a notification races the preflight', async () => {
  const api = sampleTools(new URLSearchParams());
  const queue = await api.drop({ kind: 'list' });
  const drop = vi.spyOn(api, 'drop');
  await mount(api);
  await click('Oink Drop');
  let finish!: (q: DropSnapshot) => void;
  drop.mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
  await click('Accept files');
  await act(async () => { agent.receive({ type: 'oink_drop_changed' }); finish(queue); });
  expect(drop.mock.calls.every(([cmd]) => cmd.kind === 'list')).toBe(true);
  expect(screen.getByRole('alert').textContent).toMatch(/changed/);
});

it('will not switch a staged selection to a different peer on a fresh snapshot', async () => {
  const api = sampleTools(new URLSearchParams());
  const queue = await api.drop({ kind: 'list' });
  const drop = vi.spyOn(api, 'drop');
  await mount(api);
  await click('Oink Drop');
  await target('remote');
  drop.mockResolvedValueOnce({ ...queue, peers: [{ ...queue.peers[0], device: 'replacement' }] });
  await click('Send');
  expect(drop.mock.calls.every(([cmd]) => cmd.kind === 'list')).toBe(true);
  expect(screen.getByRole('alert').textContent).toMatch(/changed/);
});

it('does not expose paused offers or allow a paused self-test or restore', async () => {
  const api = sampleTools(new URLSearchParams('inactive'));
  await mount(api, true);
  await click('Oink Drop');
  expect(button('Choose files').disabled).toBe(true);
  expect(screen.queryByText('Q4 Review.pdf')).toBeNull();
  await click('Close');
  await click('Oink Doctor');
  await target('remote');
  expect(button('Two-way file test').disabled).toBe(true);
  await click('Close');
  await click('Physical display protection');
  expect(screen.queryByRole('button', { name: 'Restore saved layout' })).toBeNull();
});

it('opens a local health check, distinguishes missing permission, and never runs a probe as part of recent analysis', async () => {
  const api = sampleTools(new URLSearchParams('blocked'));
  const doctor = vi.spyOn(api, 'doctor');
  const drop = vi.spyOn(api, 'drop');
  await mount(api);
  expect(doctor).not.toHaveBeenCalled();
  await click('Oink Doctor');
  expect(doctor).toHaveBeenCalledWith({ kind: 'check' });
  expect(screen.getByText('Denied · Required')).toBeTruthy();
  expect(button('Two-way file test').disabled).toBe(true);
  await target('legacy');
  expect(button('Two-way file test').disabled).toBe(true);
  await target('remote');
  await click('Analyze last 30s');
  expect(doctor).toHaveBeenLastCalledWith({ kind: 'recent', peer: 'remote' });
  expect(screen.getByText('Round trip (latest) 6 ms')).toBeTruthy();
  expect(screen.getByText('Round trip (max) 14 ms')).toBeTruthy();
  expect(screen.getByText(/Slow encoding/)).toBeTruthy();
  expect(drop.mock.calls.every(([cmd]) => cmd.kind === 'list')).toBe(true);
  await click('Two-way file test');
  expect(screen.getByRole('alert').textContent).toMatch(/permissions/);
});

it('only tests the selected peer and never offers to reveal synthetic results', async () => {
  const api = sampleTools(new URLSearchParams('empty'));
  const drop = vi.spyOn(api, 'drop');
  await mount(api);
  await click('Oink Doctor');
  await target('remote');
  await click('Two-way file test');
  expect(drop).toHaveBeenCalledWith({ kind: 'probe', peer: 'remote' });
  expect(screen.getByText('Verified both ways')).toBeTruthy();
  expect(screen.queryByRole('button', { name: 'Show in folder' })).toBeNull();
});

it('discards an older health result when changing the selected device', async () => {
  const api = sampleTools(new URLSearchParams('empty'));
  const old = await api.doctor({ kind: 'check', peer: 'remote' });
  const doctor = vi.spyOn(api, 'doctor');
  await mount(api);
  await click('Oink Doctor');
  let finish!: (result: typeof old) => void;
  doctor.mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
  await target('remote');
  await target('away');
  await act(async () => finish(old));
  expect(screen.getByText(/Peer offline/)).toBeTruthy();
  expect(button('Two-way file test').disabled).toBe(true);
});

it('shows drift without applying it and confirms only the reviewed revision', async () => {
  const api = sampleTools(new URLSearchParams());
  const guard = vi.spyOn(api, 'guard');
  await mount(api);
  expect(screen.queryByRole('dialog')).toBeNull();
  await click('Local display layout changed');
  expect(screen.getByText('Position: -2560, -180')).toBeTruthy();
  expect(screen.getByText('Position: 1728, 0')).toBeTruthy();
  expect(screen.getByText('90°')).toBeTruthy();
  await click('Restore saved layout');
  await click('Cancel');
  await click('Restore saved layout');
  expect(guard.mock.calls.every(([cmd]) => cmd.kind === 'list')).toBe(true);
  await click('Confirm restore');
  expect(guard.mock.calls.filter(([cmd]) => cmd.kind !== 'list')).toEqual([[{ kind: 'restore', revision: 'example-A' }]]);
  expect(screen.getByText('Local display layout restored.')).toBeTruthy();
});

it('rejects a new screen revision between confirmation and restore without issuing a write', async () => {
  const api = sampleTools(new URLSearchParams());
  const latest = await api.guard({ kind: 'list' });
  const guard = vi.spyOn(api, 'guard');
  await mount(api);
  await click('Physical display protection');
  await click('Restore saved layout');
  guard.mockResolvedValueOnce({ ...latest, revision: 'another-layout' });
  await click('Confirm restore');
  expect(guard.mock.calls.every(([cmd]) => cmd.kind === 'list')).toBe(true);
  expect(screen.getByText(/layout changed again/)).toBeTruthy();
  expect(screen.queryByRole('button', { name: 'Confirm restore' })).toBeNull();
});

it('allows a first baseline only by explicit save and requires confirmation to replace one', async () => {
  const api = sampleTools(new URLSearchParams('empty'));
  const guard = vi.spyOn(api, 'guard');
  await mount(api);
  await click('Physical display protection');
  expect(guard.mock.calls.every(([cmd]) => cmd.kind === 'list')).toBe(true);
  await click('Save current layout');
  expect(guard).toHaveBeenCalledWith({ kind: 'save', revision: 'example-A' });
  cleanup();
  const next = sampleTools(new URLSearchParams());
  const replace = vi.spyOn(next, 'guard');
  await mount(next);
  await click('Physical display protection');
  await click('Keep changes');
  expect(replace.mock.calls.every(([cmd]) => cmd.kind === 'list')).toBe(true);
  await click('Confirm replacement');
  expect(replace).toHaveBeenCalledWith({ kind: 'keep', revision: 'example-A' });
});

it('surfaces a permission denial even when the screen API returned a snapshot', async () => {
  await mount(sampleTools(new URLSearchParams('blocked')));
  await click('Physical display protection');
  expect(screen.getByRole('alert').textContent).toMatch(/Permission/);
  expect(screen.queryByRole('button', { name: 'Restore saved layout' })).toBeNull();
});

it.each(['Oink Drop', 'Oink Doctor', 'Physical display protection'])('fails closed on an older backend for %s', async name => {
  await mount(sampleTools(new URLSearchParams('error')));
  await click(name);
  expect(screen.getByRole('alert').textContent).toMatch(/update Oink-H/);
  expect(screen.queryByRole('button', { name: 'Accept files' })).toBeNull();
  expect(screen.queryByRole('button', { name: 'Restore saved layout' })).toBeNull();
  expect(screen.queryByRole('button', { name: 'Two-way file test' })).toBeNull();
});
