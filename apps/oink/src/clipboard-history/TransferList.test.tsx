// @vitest-environment jsdom
import { StrictMode } from 'react';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { OinkProvider } from 'oink-ui';
import { agent } from '../api/store';
import type { PauseStatus } from '../api/types';
import { setLanguage } from '../i18n';
import { ClipboardHistory, openClipboardHistory } from './ClipboardHistory';
import type { TransferEntry, TransferQueue, TransferRequest } from './types';

const running: TransferEntry = {
  id: 'first-attempt', from_name: 'Studio', phase: 'downloading', done: 3000, total: 12000,
  files_done: 1, files: 3, files_known: true, can_cancel: true, can_fetch: false,
};
const waiting: TransferEntry = { ...running, id: 'waiting', from_name: 'Laptop', phase: 'queued', total: 0, done: 0, files_done: 0, files_known: false };
const offer: TransferEntry = { ...waiting, id: 'new-offer', from_name: 'Desk', phase: 'pending', can_cancel: false, can_fetch: true };
const ready: TransferEntry = { ...running, id: 'complete', from_name: 'Office', phase: 'ready', done: 12000, files_done: 3, can_cancel: false };
const full: TransferQueue = { active: true, entries: [running, waiting, offer, ready] };
const empty: TransferQueue = { active: true, entries: [] };

beforeEach(() => {
  setLanguage('en');
  vi.useFakeTimers();
  vi.stubGlobal('ResizeObserver', class { observe() {} unobserve() {} disconnect() {} });
  vi.stubGlobal('matchMedia', () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
});
afterEach(() => { cleanup(); agent.reset(); vi.useRealTimers(); vi.restoreAllMocks(); vi.unstubAllGlobals(); setLanguage('en'); });

async function history(request: TransferRequest) {
  render(<StrictMode><OinkProvider locale="en-US" defaultMotion="reduced">
    <ClipboardHistory container={null} request={async () => ({ active: true, entries: [] })} transferRequest={request}/>
  </OinkProvider></StrictMode>);
  await act(async () => openClipboardHistory());
}
async function click(name: string) {
  await act(async () => { fireEvent.click(screen.getByRole('button', { name })); });
}

it('opens on demand, keeps native order, distinguishes pending and queued, and never invents a total', async () => {
  const request = vi.fn<TransferRequest>().mockResolvedValue(full);
  await history(request);
  await act(() => vi.advanceTimersByTimeAsync(10000));
  expect(request).not.toHaveBeenCalled();
  fireEvent.change(screen.getByRole('combobox'), { target: { value: 'notes' } });
  await click('File transfers');
  expect(request).toHaveBeenCalledExactlyOnceWith({ kind: 'list' });
  const rows = screen.getAllByRole('listitem');
  expect(rows.map(row => row.querySelector('bdi')?.textContent)).toEqual(['Studio', 'Laptop', 'Desk', 'Office']);
  expect(rows[0].textContent).toContain('Items: 1/3');
  expect(rows[0].textContent).toContain('3.0 KB / 12.0 KB');
  expect(screen.getByRole('progressbar').getAttribute('aria-valuenow')).toBe('25');
  expect(rows[1].textContent).toContain('Queued');
  expect(rows[1].textContent).toContain('Size unknown');
  expect(rows[2].textContent).toContain('Waiting for paste');
  expect(rows[2].querySelector('button')?.textContent).toBe('Download');
  expect(rows[3].querySelector('button')).toBeNull();
  expect(screen.getAllByRole('button', { name: 'Cancel' })).toHaveLength(2);
  await click('Clipboard history');
  expect(screen.getByRole('combobox')).toBe(document.activeElement);
  expect((screen.getByRole('combobox') as HTMLInputElement).value).toBe('notes');
  await act(() => vi.advanceTimersByTimeAsync(10000));
  expect(request).toHaveBeenCalledOnce();
});

it('does not turn a folder root count into a file total or confuse a completed empty file with an unknown size', async () => {
  await history(async () => ({ active: true, entries: [
    { ...running, files_known: false, files: 1, files_done: 12, total: 0 },
    { ...ready, done: 0, total: 0, files: 1, files_done: 1 },
  ] }));
  await click('File transfers');
  expect(screen.getByText('Items completed: 12')).toBeTruthy();
  expect(screen.getByText('0 B')).toBeTruthy();
  expect(screen.queryByRole('progressbar')).toBeNull();
});

it('downloads only the eligible attempt, blocks duplicate clicks, cancels by id and clears only finished records', async () => {
  let finish!: (state: TransferQueue) => void;
  const request = vi.fn<TransferRequest>().mockResolvedValueOnce(full)
    .mockImplementationOnce(() => new Promise<TransferQueue>(resolve => { finish = resolve; }))
    .mockResolvedValueOnce({ active: true, entries: [waiting, { ...running, phase: 'cancelled', can_cancel: false }] })
    .mockResolvedValueOnce({ active: true, entries: [waiting] });
  await history(request);
  await click('File transfers');
  const download = screen.getByRole('button', { name: 'Download' });
  fireEvent.click(download);
  fireEvent.click(download);
  await act(() => vi.advanceTimersByTimeAsync(5000));
  expect(request.mock.calls).toEqual([[{ kind: 'list' }], [{ kind: 'fetch', id: offer.id }]]);
  await act(async () => finish({ active: true, entries: [running, { ...offer, phase: 'queued', can_fetch: false }] }));
  expect(screen.queryByRole('button', { name: 'Download' })).toBeNull();
  await click('Cancel');
  expect(screen.getByText('Cancelled')).toBeTruthy();
  await click('Clear finished');
  expect(request.mock.calls.slice(2)).toEqual([[{ kind: 'cancel', id: running.id }], [{ kind: 'clear_finished' }]]);
  expect(screen.queryByText('Cancelled')).toBeNull();
  expect(screen.getByText('Queued')).toBeTruthy();
  expect((screen.getByRole('button', { name: 'Clear finished' }) as HTMLButtonElement).disabled).toBe(true);
});

it('serializes focus, visibility and timer refreshes; never redirects a click during a poll to a replacement offer', async () => {
  let finish!: (queue: TransferQueue) => void;
  const replacement = { ...offer, id: 'replacement' };
  const request = vi.fn<TransferRequest>().mockResolvedValueOnce(full)
    .mockImplementationOnce(() => new Promise<TransferQueue>(resolve => { finish = resolve; }))
    .mockResolvedValue({ active: true, entries: [{ ...replacement, can_fetch: false }] });
  await history(request);
  await click('File transfers');
  await act(() => vi.advanceTimersByTimeAsync(1500));
  await click('Download');
  fireEvent(window, new Event('focus'));
  await act(() => vi.advanceTimersByTimeAsync(6000));
  expect(request).toHaveBeenCalledTimes(2);
  await act(async () => finish({ active: true, entries: [replacement] }));
  expect(request.mock.calls).toEqual([[{ kind: 'list' }], [{ kind: 'list' }]]);
  await act(async () => { fireEvent(document, new Event('visibilitychange')); });
  expect(screen.queryByRole('button', { name: 'Download' })).toBeNull();
  await act(async () => { fireEvent(window, new Event('focus')); });
  expect(request).toHaveBeenCalledTimes(4);
  vi.spyOn(document, 'hidden', 'get').mockReturnValue(true);
  fireEvent(document, new Event('visibilitychange'));
  await act(() => vi.advanceTimersByTimeAsync(10000));
  expect(screen.queryByRole('dialog')).toBeNull();
  expect(request).toHaveBeenCalledTimes(4);
});

it('discards ambiguous mutations and raw errors; manual and automatic retries only read', async () => {
  const request = vi.fn<TransferRequest>().mockResolvedValueOnce(full).mockRejectedValueOnce(new Error('private payload'))
    .mockRejectedValueOnce({ detail: 'sensitive path' }).mockResolvedValueOnce(empty);
  await history(request);
  await click('File transfers');
  await click('Download');
  expect(screen.getByRole('alert').textContent).toBe('Could not confirm the action. Refresh the queue.');
  expect(screen.queryByText('Desk')).toBeNull();
  await click('Retry');
  expect(screen.getByRole('alert').textContent).toBe('Could not load file transfers. Try again.');
  await act(() => vi.advanceTimersByTimeAsync(3500));
  expect(screen.getByText(/No transfers yet/)).toBeTruthy();
  expect(request.mock.calls).toEqual([[{ kind: 'list' }], [{ kind: 'fetch', id: offer.id }], [{ kind: 'list' }], [{ kind: 'list' }]]);
});

it.each(['result', 'error'])('does not paint a late %s or overlap a new visit after closing', async outcome => {
  let finish!: () => void;
  const request = vi.fn<TransferRequest>().mockImplementationOnce(() => new Promise<TransferQueue>((resolve, reject) => {
    finish = () => outcome === 'result' ? resolve(full) : reject(new Error('private'));
  })).mockResolvedValueOnce(empty);
  await history(request);
  await click('File transfers');
  fireEvent(window, new Event('pagehide'));
  await act(async () => openClipboardHistory());
  await click('File transfers');
  expect(request).toHaveBeenCalledOnce();
  await act(async () => finish());
  expect(screen.getByText(/No transfers yet/)).toBeTruthy();
  expect(screen.queryByRole('alert')).toBeNull();
  expect(screen.queryByText('Studio')).toBeNull();
});

it('hides inactive rows and polls again only when the window returns', async () => {
  const request = vi.fn<TransferRequest>().mockResolvedValueOnce({ ...full, active: false })
    .mockResolvedValueOnce({ active: true, entries: [{ ...running, phase: 'reconnecting', total: 0 }] });
  await history(request);
  await click('File transfers');
  expect(screen.getByText(/Receiving files is off/)).toBeTruthy();
  expect(screen.queryByText('Studio')).toBeNull();
  expect(screen.queryByRole('button', { name: 'Download' })).toBeNull();
  await act(() => vi.advanceTimersByTimeAsync(10000));
  expect(request).toHaveBeenCalledOnce();
  await act(async () => agent.receive({ type: 'show_window' }));
  expect(screen.getByText('Reconnecting')).toBeTruthy();
  expect(screen.getByText('3.0 KB received, size unknown')).toBeTruthy();
  expect(screen.queryByRole('progressbar')).toBeNull();
});

it.each(['pause', 'authority', 'group', 'shutdown'])('forgets queue data and stops reads on %s', async change => {
  const request = vi.fn<TransferRequest>().mockResolvedValue(full);
  await history(request);
  await click('File transfers');
  expect(screen.getByText('Studio')).toBeTruthy();
  act(() => {
    if (change === 'pause') agent.receive({ type: 'pause', data: { paused: true } as PauseStatus });
    if (change === 'authority') agent.receive({ type: 'clipboard_settings', data: {
      send: true, receive: false, text: true, images: true, files: true, rich_text: true, custom: true,
    } });
    if (change === 'group') agent.receive({ type: 'group', data: { id: 'another-group', members: [] } });
    if (change === 'shutdown') agent.receive({ type: 'exit_for_update' });
  });
  expect(screen.queryByRole('dialog')).toBeNull();
  await act(() => vi.advanceTimersByTimeAsync(5000));
  expect(request).toHaveBeenCalledOnce();
});
