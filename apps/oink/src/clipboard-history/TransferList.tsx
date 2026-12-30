import { useId, useLayoutEffect, useRef, useState } from 'react';
import type { RefObject } from 'react';
import { Button, Icon } from 'oink-ui';
import { api, call } from '../api/client';
import { agent } from '../api/store';
import { inTauri } from '../api/transport';
import { tr } from '../i18n';
import type { MessageKey } from '../i18n';
import { size } from './size';
import type { TransferAction, TransferEntry, TransferQueue, TransferRequest } from './types';

const nativeRequest: TransferRequest = action => call<TransferQueue>('clipboard_transfers', { action });
const phases = {
  pending: '等待粘贴', queued: '排队中', preparing: '准备中', downloading: '正在下载',
  reconnecting: '正在重连', ready: '已接收', failed: '传输失败', cancelled: '已取消',
} as const;
const finished = ({ phase }: TransferEntry) => phase === 'ready' || phase === 'failed' || phase === 'cancelled';
type Command = TransferAction | { kind: 'open_folder' };

function allowed(queue: TransferQueue | null, action: Command) {
  if (action.kind === 'list') return true;
  if (!queue?.active) return false;
  if (action.kind === 'open_folder') return true;
  if (action.kind === 'clear_finished') return queue.entries.some(finished);
  const entry = queue.entries.find(row => row.id === action.id);
  return action.kind === 'fetch' ? entry?.can_fetch : entry?.can_cancel;
}

export function TransferList({ request = nativeRequest, flight }: {
  request?: TransferRequest;
  flight: RefObject<Promise<void> | null>;
}) {
  const [queue, setQueue] = useState<TransferQueue | null>(null);
  const [error, setError] = useState<MessageKey | null>(null);
  const [pending, setPending] = useState<Command | null>(null);
  const command = useRef<((action: Command) => void) | null>(null);
  const list = useRef<HTMLDivElement>(null);

  useLayoutEffect(() => {
    list.current?.focus();
    let closed = false;
    let changing = false;
    let snapshot: TransferQueue | null = null;
    let timer: number | undefined;
    const refresh = () => { void run({ kind: 'list' }); };

    async function perform(action: Command) {
      try {
        if (action.kind === 'open_folder') {
          await api.openReceivedFiles();
          if (!closed) setError(null);
          return;
        }
        const state = await request(action);
        if (closed || document.hidden) return;
        snapshot = state;
        setQueue(state);
        setError(null);
      } catch {
        if (closed || document.hidden) return;
        if (action.kind === 'open_folder') { setError('无法打开收到的文件，请重试。'); return; }
        // A failed mutation may already have committed. Only a new list can
        // authorize further actions; never retry the command or echo its error.
        snapshot = null;
        setQueue(null);
        setError(action.kind === 'list' ? '无法读取传输队列，请重试。' : '无法确认操作结果，请刷新队列。');
      }
    }

    async function run(action: Command) {
      if (closed || changing || document.hidden) return;
      const read = action.kind === 'list';
      if (read && flight.current) return;
      window.clearTimeout(timer);
      if (!read) {
        changing = true;
        setPending(action);
        // A click during a poll targets only that attempt, and only if the
        // returned snapshot still permits the action. Never queue two clicks.
        if (flight.current) await flight.current;
        if (closed || document.hidden) return;
      }
      if (allowed(snapshot, action)) {
        flight.current = perform(action);
        await flight.current;
        flight.current = null;
      }
      if (closed || document.hidden) return;
      if (!read) { changing = false; setPending(null); }
      if (!changing && snapshot?.active !== false) {
        const running = snapshot?.entries.some(row => !finished(row) && row.phase !== 'pending');
        timer = window.setTimeout(refresh, running ? 1000 : 3000);
      }
    }

    command.current = run;
    // Wait for any previous visit's IPC to settle, but never use its response.
    void (flight.current ?? Promise.resolve()).then(refresh);
    document.addEventListener('visibilitychange', refresh);
    window.addEventListener('focus', refresh);
    window.addEventListener('pageshow', refresh);
    const off = agent.onEvent(event => { if (event.type === 'show_window') refresh(); });
    return () => {
      closed = true;
      command.current = null;
      window.clearTimeout(timer);
      document.removeEventListener('visibilitychange', refresh);
      window.removeEventListener('focus', refresh);
      window.removeEventListener('pageshow', refresh);
      off();
    };
  }, [flight, request]);

  const rows = queue?.active ? queue.entries : [];
  return <div className="clip-history clip-transfers" aria-busy={!!pending} onKeyDown={event => {
    if (event.repeat && (event.key === 'Enter' || event.key === ' ')) event.preventDefault();
  }}>
    <div className="clip-history__items ok-scroll ok-focusable" ref={list} tabIndex={0} role="region" aria-label={tr('文件传输队列')}>
      {rows.length ? <ol>{rows.map(row => <TransferRow key={row.id} row={row} pending={pending} command={command}/>)}</ol> :
        <p className="clip-history__message" role={!queue && error ? 'alert' : 'status'}>{!queue ? (error ? tr(error) : tr('正在读取…')) : !queue.active
          ? tr('文件接收未开启。请检查剪贴板共享设置。') : tr('还没有传输记录。在其他设备上复制文件后，可在这里查看接收进度。')}</p>}
    </div>
    {error && queue && <p className="clip-transfers__error" role="alert">{tr(error)}</p>}
    <div className="clip-history__manage">
      {error && !queue ? <Button size="sm" onClick={() => command.current?.({ kind: 'list' })}>{tr('重试')}</Button> :
        <Button size="sm" variant="ghost" disabled={!!pending || !rows.some(finished)} loading={pending?.kind === 'clear_finished'}
          onClick={event => { if (event.detail <= 1) command.current?.({ kind: 'clear_finished' }); }}>{tr('清除已结束的记录')}</Button>}
      {inTauri && queue?.active && <Button size="sm" variant="ghost" disabled={!!pending} loading={pending?.kind === 'open_folder'}
        onClick={event => { if (event.detail <= 1) command.current?.({ kind: 'open_folder' }); }}><Icon name="folder"/>{tr('收到的文件')}</Button>}
    </div>
  </div>;
}

function TransferRow({ row, pending, command }: {
  row: TransferEntry;
  pending: Command | null;
  command: RefObject<((action: Command) => void) | null>;
}) {
  const info = useId();
  const changing = pending && 'id' in pending && pending.id === row.id ? pending.kind : null;
  const name = row.from_name || tr('未知设备');
  const moving = row.phase === 'downloading' || row.phase === 'reconnecting';
  const progress = moving && row.total > 0 ? Math.min(100, Math.floor(row.done * 100 / row.total)) : null;
  const counts = row.files_known ? tr('已完成 {0}/{1} 项', row.files_done, row.files)
    : moving || row.files_done ? tr('已完成 {0} 项', row.files_done) : tr('项目数：{0}', row.files);
  const partial = moving || (row.done !== row.total && (row.done > 0 || finished(row)));
  const bytes = row.total > 0 ? (partial ? `${size(row.done)} / ${size(row.total)}` : size(row.total))
    : row.phase === 'ready' ? size(row.done) : row.done ? tr('已接收 {0}，总大小未知', size(row.done)) : tr('总大小未知');
  return <li className="clip-transfers__row" data-phase={row.phase}>
    <div className="clip-transfers__info" id={info}>
      <div className="clip-transfers__title"><bdi title={name}>{name}</bdi><span>{tr(phases[row.phase])}</span></div>
      <div className="clip-transfers__stats"><span>{counts}</span><span>{bytes}</span>{progress !== null && <span>{progress}%</span>}</div>
    </div>
    {(row.can_fetch || row.can_cancel) && <div className="clip-transfers__controls">
      {row.can_fetch && <Button size="sm" disabled={!!pending} loading={changing === 'fetch'} aria-describedby={info}
        onClick={event => { if (event.detail <= 1) command.current?.({ kind: 'fetch', id: row.id }); }}>{tr('下载')}</Button>}
      {row.can_cancel && <Button size="sm" variant="ghost" disabled={!!pending} loading={changing === 'cancel'} aria-describedby={info}
        onClick={event => { if (event.detail <= 1) command.current?.({ kind: 'cancel', id: row.id }); }}>{tr('取消')}</Button>}
    </div>}
    {progress !== null && <div className="clip-transfers__bar" role="progressbar" aria-label={tr('传输进度')}
      aria-describedby={info} aria-valuemin={0} aria-valuemax={100} aria-valuenow={progress}><span style={{ width: `${progress}%` }}/></div>}
  </li>;
}
