// @vitest-environment jsdom
import { StrictMode } from 'react';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { OinkProvider } from 'oink-ui';
import { agent } from '../api/store';
import type { InputSettings, PauseStatus } from '../api/types';
import { setLanguage } from '../i18n';
import { ClipboardHistory, openClipboardHistory } from './ClipboardHistory';
import type { HistoryAction, HistoryEntry, HistoryState } from './types';

const text: HistoryEntry = { id: 'one', kind: 'text', preview: 'Project notes', at_ms: 1000, from_name: 'Desk', bytes: 16, available: true };
const image: HistoryEntry = { ...text, id: 'two', kind: 'image', preview: '1280 × 720', from_name: 'Studio', bytes: 2500 };
const files: HistoryEntry = { ...text, id: 'three', kind: 'files', preview: 'Report.pdf', from_name: 'Notebook', available: false };
const full: HistoryState = { active: true, entries: [text, image, files] };
const empty: HistoryState = { active: true, entries: [] };
type Request = (action: HistoryAction) => Promise<HistoryState>;
function mount(request: Request) {
  render(<StrictMode><OinkProvider locale="en-US" defaultMotion="reduced"><ClipboardHistory container={null} request={request}/></OinkProvider></StrictMode>);
}

beforeEach(() => {
  setLanguage('en');
  vi.stubGlobal('ResizeObserver', class { observe() {} unobserve() {} disconnect() {} });
  vi.stubGlobal('matchMedia', () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
});
afterEach(() => { cleanup(); agent.reset(); vi.restoreAllMocks(); vi.unstubAllGlobals(); });

it('loads only on explicit open, navigates from search and copies precisely one item by id', async () => {
  let finish!: (state: HistoryState) => void;
  const request = vi.fn<Request>().mockResolvedValueOnce(full).mockImplementationOnce(() => new Promise<HistoryState>(resolve => { finish = resolve; }));
  mount(request);
  expect(request).not.toHaveBeenCalled();
  await act(async () => openClipboardHistory());
  const input = screen.getByRole('combobox');
  fireEvent.keyDown(input, { key: 'ArrowDown' });
  expect(screen.getByRole('option', { selected: true }).textContent).toContain('1280 × 720');
  fireEvent.keyDown(input, { key: 'Enter', isComposing: true });
  fireEvent.keyDown(input, { key: 'Enter', repeat: true });
  expect(request).toHaveBeenCalledExactlyOnceWith({ kind: 'list' });
  fireEvent.keyDown(input, { key: 'Enter' });
  fireEvent.keyDown(input, { key: 'Enter' });
  expect(request.mock.calls).toEqual([[{ kind: 'list' }], [{ kind: 'restore', id: 'two' }]]);
  await act(async () => finish(full));
  expect(screen.queryByText('Project notes')).toBeNull();
  expect(screen.queryByRole('dialog')).toBeNull();
});

it('searches names, type and source; unavailable files are removable but never restorable', async () => {
  const request = vi.fn<Request>().mockResolvedValueOnce(full).mockResolvedValueOnce({ active: true, entries: [text, image] });
  mount(request);
  await act(async () => openClipboardHistory());
  const input = screen.getByRole('combobox');
  for (const [query, preview] of [['NOTES', 'Project notes'], ['image', '1280 × 720'], ['studio', '1280 × 720'], ['pdf', 'Report.pdf']]) {
    fireEvent.change(input, { target: { value: query } });
    expect(screen.getByRole('option').textContent).toContain(preview);
  }
  expect((screen.getByRole('button', { name: 'Copy to clipboard' }) as HTMLButtonElement).disabled).toBe(true);
  fireEvent.keyDown(input, { key: 'Enter' });
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Remove selected item' })); });
  expect(request.mock.calls).toEqual([[{ kind: 'list' }], [{ kind: 'remove', id: 'three' }]]);
  expect(screen.getByText('No matching items')).toBeTruthy();
  fireEvent.change(input, { target: { value: '' } });
  expect(screen.getByText('Project notes')).toBeTruthy();
  expect(screen.queryByText('Report.pdf')).toBeNull();
});

it('requires confirmation and clears the whole history even from a filtered list', async () => {
  const request = vi.fn<Request>().mockResolvedValueOnce(full).mockResolvedValueOnce(empty);
  mount(request);
  await act(async () => openClipboardHistory());
  fireEvent.change(screen.getByRole('combobox'), { target: { value: 'Studio' } });
  fireEvent.click(screen.getByRole('button', { name: 'Clear history' }));
  fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
  expect(request).toHaveBeenCalledOnce();
  expect(screen.getByText('1280 × 720')).toBeTruthy();
  fireEvent.click(screen.getByRole('button', { name: 'Clear history' }));
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Clear history' })); });
  expect(request.mock.calls).toEqual([[{ kind: 'list' }], [{ kind: 'clear' }]]);
  expect(screen.getByText('No clipboard history yet')).toBeTruthy();
  expect(screen.queryByRole('option')).toBeNull();
});

it.each(['result', 'error'])('discards a late %s after Escape, including when the same host reopens', async outcome => {
  let finish!: () => void;
  const request = vi.fn<Request>().mockImplementationOnce(() => new Promise<HistoryState>((resolve, reject) => {
    finish = () => outcome === 'result' ? resolve(full) : reject({ detail: 'clipboard_history_busy' });
  })).mockResolvedValueOnce(empty);
  mount(request);
  act(openClipboardHistory);
  expect(screen.getByText('Loading…')).toBeTruthy();
  fireEvent.keyDown(screen.getByRole('combobox'), { key: 'Escape' });
  await act(async () => openClipboardHistory());
  await act(async () => finish());
  expect(screen.getByText('No clipboard history yet')).toBeTruthy();
  expect(screen.queryByRole('alert')).toBeNull();
  expect(screen.queryByText('Project notes')).toBeNull();
});

it('does not retry a failed restore or echo the backend detail', async () => {
  const request = vi.fn<Request>().mockResolvedValueOnce(full)
    .mockRejectedValueOnce({ detail: 'clipboard_history_expired:private-detail' }).mockResolvedValueOnce(empty);
  mount(request);
  await act(async () => openClipboardHistory());
  await act(async () => { fireEvent.keyDown(screen.getByRole('combobox'), { key: 'Enter' }); });
  expect(screen.getByRole('alert').textContent).toBe('This item expired. Refresh the list.');
  expect(screen.queryByText('Project notes')).toBeNull();
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Retry' })); });
  expect(request.mock.calls).toEqual([[{ kind: 'list' }], [{ kind: 'restore', id: 'one' }], [{ kind: 'list' }]]);
  expect(screen.getByText('No clipboard history yet')).toBeTruthy();
});

it('accepts only a fresh enabled local activation, forgets it after dismissal and drops previews on pause', async () => {
  const request = vi.fn<Request>().mockResolvedValue(full);
  mount(request);
  const now = 1_800_000_000_000;
  vi.spyOn(Date, 'now').mockReturnValue(now);
  const trigger = (at_ms: number) => agent.receive({ type: 'open_clipboard_history', data: { at_ms } });
  const binding = { action: 'open_clipboard_history', keys: ['Ctrl', 'Alt', 'V'] };
  agent.adopt('input', { hotkeys: [{ ...binding, enabled: false }] } as InputSettings);
  trigger(now - 5);
  agent.adopt('input', { hotkeys: [{ ...binding, enabled: true }] } as InputSettings);
  agent.receive({ type: 'show_window' });
  trigger(now - 10_000);
  trigger(now + 1);
  expect(request).not.toHaveBeenCalled();
  await act(async () => trigger(now - 1));
  expect(screen.getByText('Project notes')).toBeTruthy();
  fireEvent.keyDown(screen.getByRole('combobox'), { key: 'Escape' });
  act(() => trigger(now - 1));
  expect(request).toHaveBeenCalledOnce();
  await act(async () => trigger(now));
  expect(screen.getByText('Project notes')).toBeTruthy();
  act(() => agent.receive({ type: 'pause', data: { paused: true } as PauseStatus }));
  expect(screen.queryByText('Project notes')).toBeNull();
  expect(screen.queryByRole('combobox')).toBeNull();
});

it('waits for native visibility without replaying an expired hotkey on a later reveal', async () => {
  const request = vi.fn<Request>().mockResolvedValue(full);
  mount(request);
  const now = 1_800_000_000_000;
  const clock = vi.spyOn(Date, 'now').mockReturnValue(now);
  const hidden = vi.spyOn(document, 'hidden', 'get').mockReturnValue(true);
  agent.adopt('input', { hotkeys: [{ action: 'open_clipboard_history', keys: ['Alt', 'V'], enabled: true }] } as InputSettings);
  agent.receive({ type: 'open_clipboard_history', data: { at_ms: now } });
  expect(request).not.toHaveBeenCalled();
  clock.mockReturnValue(now + 20_000);
  hidden.mockReturnValue(false);
  fireEvent(document, new Event('visibilitychange'));
  expect(request).not.toHaveBeenCalled();
  hidden.mockReturnValue(true);
  agent.receive({ type: 'open_clipboard_history', data: { at_ms: now + 20_000 } });
  hidden.mockReturnValue(false);
  await act(async () => { fireEvent(document, new Event('visibilitychange')); });
  expect(screen.getByText('Project notes')).toBeTruthy();
  hidden.mockReturnValue(true);
  fireEvent(document, new Event('visibilitychange'));
  expect(screen.queryByText('Project notes')).toBeNull();
});

it('does not show entries returned after clipboard sharing was disabled', async () => {
  let finish!: (state: HistoryState) => void;
  const request = vi.fn<Request>().mockImplementationOnce(() => new Promise<HistoryState>(resolve => { finish = resolve; }));
  mount(request);
  act(openClipboardHistory);
  act(() => agent.receive({ type: 'clipboard_settings', data: {
    send: false, receive: false, text: true, images: true, files: true, rich_text: true, custom: true,
  } }));
  await act(async () => finish(full));
  expect(screen.queryByRole('dialog')).toBeNull();
  expect(screen.queryByText('Project notes')).toBeNull();
});
