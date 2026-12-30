import { useId, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { Button, Dialog, Icon, Input } from 'oink-ui';
import type { DialogProps } from 'oink-ui';
import type { RefObject } from 'react';
import { call } from '../api/client';
import { agent } from '../api/store';
import { inTauri } from '../api/transport';
import { tr, useLanguage } from '../i18n';
import type { MessageKey } from '../i18n';
import { TransferList } from './TransferList';
import { size } from './size';
import type { HistoryAction, HistoryEntry, HistoryState, TransferRequest } from './types';
import './history.css';

const contained = { contained: true } as Partial<DialogProps>;
const kinds = { text: '文本', image: '图片', files: '文件' } as const;
type Request = (action: HistoryAction) => Promise<HistoryState>;
const nativeRequest: Request = action => call<HistoryState>('clipboard_history', { action });

// Only the mounted main view installs this callback. No entries or search
// strings go through a UI event, global store or the application notice path.
let openMain: (() => void) | undefined;
export function openClipboardHistory() { openMain?.(); }

interface Visit {
  id: number;
  state: HistoryState | null;
  pending: HistoryAction['kind'] | null;
  error: MessageKey | null;
}

function failure(error: unknown): MessageKey {
  const detail = error && typeof error === 'object' && 'detail' in error ? error.detail : null;
  if (typeof detail === 'string') {
    if (detail.startsWith('clipboard_history_expired')) return '记录已过期，请刷新列表。';
    if (detail.startsWith('clipboard_history_unavailable')) return '这条记录已不可用，请刷新列表。';
    if (detail.startsWith('clipboard_history_busy')) return '剪贴板正忙，请稍后重试。';
  }
  return '无法访问剪贴板历史，请重试。';
}

export function ClipboardHistory({ container, request = nativeRequest, transferRequest }: {
  container: HTMLElement | null;
  request?: Request;
  transferRequest?: TransferRequest;
}) {
  const [visit, setVisit] = useState<Visit | null>(null);
  const transferFlight = useRef<Promise<void> | null>(null);
  const generation = useRef(0);
  const pending = useRef(false);
  const lastActivation = useRef(0);
  const awaitingVisibility = useRef<number | null>(null);
  function close() {
    ++generation.current;
    pending.current = false;
    awaitingVisibility.current = null;
    setVisit(null);
  }
  async function run(action: HistoryAction, opening = false) {
    if (pending.current) return;
    pending.current = true;
    const id = ++generation.current;
    setVisit(previous => ({
      id: opening ? id : previous?.id ?? id,
      state: action.kind === 'list' ? null : previous?.state ?? null,
      pending: action.kind, error: null,
    }));
    try {
      const state = await request(action);
      if (generation.current !== id) return;
      if (action.kind === 'restore' && state.active) { close(); return; }
      setVisit(previous => previous && { ...previous, state, pending: null });
    } catch (error) {
      if (generation.current !== id) return;
      // A failed mutation may already have committed. Discard the snapshot;
      // Retry only reads, never repeats a restore, remove or clear.
      const message = failure(error);
      setVisit(previous => previous && { ...previous, state: null, pending: null, error: message });
    } finally {
      if (generation.current === id) pending.current = false;
    }
  }

  useLayoutEffect(() => {
    if ((new URLSearchParams(location.search).get('view') ?? 'main') !== 'main' || (!inTauri && request === nativeRequest)) return;
    const open = () => {
      awaitingVisibility.current = null;
      const { overview, cards } = agent.get();
      if (!document.hidden && !overview?.pause?.paused && overview?.service !== 'stopped' &&
        !cards?.cards.some(card => card.isSelf && card.pause?.paused)) void run({ kind: 'list' }, true);
    };
    const activate = (at: number) => {
      const { input, overview } = agent.get();
      const enabled = input?.hotkeys.some(h => h.action === 'open_clipboard_history' && h.enabled && h.keys.length);
      const age = Date.now() - at;
      if (age < 0 || age >= 10_000 || overview?.pause?.paused || !enabled) return;
      // WebView visibility can lag the native reveal by one notification.
      if (document.hidden) awaitingVisibility.current = at;
      else open();
    };
    openMain = open;
    const off = agent.onEvent(event => {
      if (event.type === 'open_clipboard_history') {
        const at = event.data.at_ms;
        const age = Date.now() - at;
        if (!(at > lastActivation.current && age >= 0 && age < 10_000)) return;
        lastActivation.current = at;
        activate(at);
      } else if (event.type === 'emergency_stop' || event.type === 'clipboard_settings' ||
        event.type === 'exit_for_update' || (event.type === 'pause' && event.data.paused) ||
        (event.type === 'overview' && (event.data.pause?.paused || event.data.service === 'stopped')) ||
        (event.type === 'group' && event.data.id !== (agent.get().cards?.group ?? agent.get().overview?.group?.id ?? null))) {
        close();
      }
    });
    const visibility = () => {
      const at = awaitingVisibility.current;
      awaitingVisibility.current = null;
      if (document.hidden) close();
      else if (at !== null) activate(at);
    };
    document.addEventListener('visibilitychange', visibility);
    window.addEventListener('pagehide', close);
    return () => {
      if (openMain === open) openMain = undefined;
      off();
      document.removeEventListener('visibilitychange', visibility);
      window.removeEventListener('pagehide', close);
    };
  }, [request]);
  useLayoutEffect(() => () => {
    ++generation.current;
    pending.current = false;
    awaitingVisibility.current = null;
  }, []);
  useLayoutEffect(() => {
    if (!visit) return;
    const { cards, overview, clipboard } = agent.get();
    const self = cards?.cards.find(card => card.isSelf);
    // Applied card state is authoritative for the separate sharing switch.
    return agent.subscribe(() => {
      const next = agent.get();
      const local = next.cards?.cards.find(card => card.isSelf);
      if (cards?.stream !== next.cards?.stream || cards?.group !== next.cards?.group ||
        self?.device !== local?.device || overview?.group?.id !== next.overview?.group?.id ||
        overview?.this_device?.id !== next.overview?.this_device?.id || next.overview?.service === 'stopped' ||
        self?.status?.clipboard?.configuredMode !== local?.status?.clipboard?.configuredMode ||
        self?.pause?.paused !== local?.pause?.paused || overview?.pause?.paused !== next.overview?.pause?.paused ||
        clipboard?.send !== next.clipboard?.send || clipboard?.receive !== next.clipboard?.receive) close();
    });
  }, [visit?.id]);

  return visit && <Chooser key={visit.id} container={container} visit={visit} run={run} close={close}
    transferRequest={transferRequest} transferFlight={transferFlight}/>;
}

function Chooser({ container, visit, run, close, transferRequest, transferFlight }: {
  container: HTMLElement | null;
  transferRequest?: TransferRequest;
  transferFlight: RefObject<Promise<void> | null>;
  visit: Visit;
  run: (action: HistoryAction) => void;
  close: () => void;
}) {
  const { state, error, pending } = visit;
  const [query, setQuery] = useState('');
  const [selected, select] = useState<string | null>(null);
  const [confirming, confirm] = useState(false);
  const [transfers, showTransfers] = useState(false);
  const list = useId();
  const current = useRef<HTMLLIElement>(null);
  const tools = useRef<HTMLDivElement>(null);
  const language = useLanguage();
  const date = useMemo(() => new Intl.DateTimeFormat(language, { month: 'short', day: 'numeric', hour: 'numeric', minute: '2-digit' }), [language]);
  const rows = useMemo(() => {
    if (!state?.active) return [];
    const needle = query.trim().toLowerCase();
    return needle ? state.entries.filter(row => row.preview.toLowerCase().includes(needle) ||
      row.from_name.toLowerCase().includes(needle) || tr(kinds[row.kind]).toLowerCase().includes(needle)) : state.entries;
  }, [state, query, language]);
  const index = Math.max(0, rows.findIndex(row => row.id === selected));
  const item: HistoryEntry | undefined = rows[index];
  useLayoutEffect(() => { current.current?.scrollIntoView?.({ block: 'nearest' }); }, [item?.id, confirming, transfers]);
  const focusSearch = () => tools.current?.querySelector('input')?.focus();
  useLayoutEffect(() => { if (!pending && !confirming && !transfers) focusSearch(); }, [pending, confirming, transfers]);
  const restore = () => { if (item?.available && !pending) run({ kind: 'restore', id: item.id }); };
  const change = (text: string) => { setQuery(text); select(null); };
  const dismiss = (open: boolean) => { if (!open) close(); };
  if (transfers) return <Dialog {...contained} open container={container} onOpenChange={dismiss} size={496}
    title={tr('文件传输队列')} description={tr('查看从其他设备接收的文件。清除记录不会删除文件。')}
    actions={<><Button onClick={() => showTransfers(false)}><Icon name="arrow-left"/>{tr('剪贴板历史')}</Button>
      <Button onClick={close}>{tr('关闭')}</Button></>}>
    <TransferList request={transferRequest} flight={transferFlight}/>
  </Dialog>;
  if (confirming) return <Dialog {...contained} open container={container} onOpenChange={dismiss} size={400}
    title={tr('清空本机的剪贴板历史？')} description={tr('所有记录都将移除，当前剪贴板的内容不会改变。')}
    actions={<><Button onClick={() => confirm(false)}>{tr('取消')}</Button>
      <Button variant="danger" onClick={() => { confirm(false); change(''); run({ kind: 'clear' }); }}>{tr('清空历史')}</Button></>}/>;

  return <Dialog {...contained} open container={container} onOpenChange={dismiss} size={496}
    title={tr('剪贴板历史')} description={tr('用上下键选择，按回车复制到本机剪贴板，不会自动粘贴。')}
    actions={<><Button onClick={close}>{tr('关闭')}</Button>
      {error ? <Button variant="accent" onClick={() => run({ kind: 'list' })}>{tr('重试')}</Button> :
        <Button variant="accent" disabled={!!pending || !item?.available} loading={pending === 'restore'} onClick={restore}>{tr('复制到剪贴板')}</Button>}
    </>}>
    <div className="clip-history">
      <div className="clip-history__tools" ref={tools}>
        <Input role="combobox" aria-expanded={!!rows.length} aria-controls={rows.length ? list : undefined}
          aria-activedescendant={item ? `${list}-${index}` : undefined} aria-autocomplete="list"
          autoFocus autoComplete="off" spellCheck={false} autoCorrect="off" autoCapitalize="none"
          placeholder={tr('搜索文字、文件名或设备')} aria-label={tr('搜索文字、文件名或设备')} value={query} onChange={change}
          onKeyDown={event => {
            if (event.nativeEvent.isComposing || event.keyCode === 229 || event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return;
            if (!['ArrowDown', 'ArrowUp', 'Enter', 'Escape'].includes(event.key)) return;
            event.preventDefault(); event.stopPropagation();
            if (event.key === 'Escape') { close(); return; }
            if (pending || !rows.length) return;
            if (event.key === 'Enter') { if (!event.repeat) restore(); return; }
            select(rows[(index + (event.key === 'ArrowDown' ? 1 : -1) + rows.length) % rows.length].id);
          }}/>
        <Button size="sm" variant="ghost" iconOnly aria-label={tr('刷新')} title={tr('刷新')} disabled={!!pending}
          onClick={() => run({ kind: 'list' })}><Icon name="refresh"/></Button>
        <Button size="sm" disabled={!!pending} onClick={() => showTransfers(true)}><Icon name="download"/>{tr('文件传输队列')}</Button>
      </div>
      {error ? <p className="clip-history__message" role="alert">{tr(error)}</p> :
        !rows.length ? <p className="clip-history__message" role="status">{pending ? tr('正在读取…') : !state?.active
          ? tr('剪贴板共享未开启。开启共享后，历史记录只保存在本机内存中。')
          : state.entries.length ? tr('没有匹配的记录') : tr('还没有剪贴板记录')}</p> :
          <ul className="clip-history__items ok-scroll" role="listbox" id={list} aria-label={tr('剪贴板历史')}>
            {rows.map((row, i) => <li key={row.id} ref={i === index ? current : undefined} className="clip-history__item"
              role="option" id={`${list}-${i}`} aria-selected={i === index} onClick={() => { select(row.id); focusSearch(); }}>
              <bdi className="clip-history__preview">{row.preview || tr(kinds[row.kind])}</bdi>
              <span className="clip-history__source">{!row.available && <span className="clip-history__unavailable">{tr('不可用')} · </span>}
                {tr(kinds[row.kind])} · {size(row.bytes)} · <bdi>{row.from_name}</bdi></span>
              <time>{date.format(row.at_ms)}</time>
            </li>)}
          </ul>}
      {state?.active && state.entries.length > 0 && <div className="clip-history__manage">
        <Button size="sm" variant="ghost" disabled={!!pending} onClick={() => confirm(true)}>{tr('清空历史')}</Button>
        <Button size="sm" variant="ghost" disabled={!!pending || !item} loading={pending === 'remove'}
          onClick={() => { if (item) run({ kind: 'remove', id: item.id }); }}><Icon name="trash"/>{tr('移除所选记录')}</Button>
      </div>}
    </div>
  </Dialog>;
}
