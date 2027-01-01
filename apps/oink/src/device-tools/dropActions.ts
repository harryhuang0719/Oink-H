import type { MessageKey } from '../i18n';
import type { DropAction, DropEntry, DropSnapshot, ToolsApi } from './requests';
import type { Listing } from './useListing';

export const finished = (entry: DropEntry) => ['ready', 'failed', 'declined', 'cancelled'].includes(entry.phase);
export const offer = (entry: DropEntry) => entry.direction === 'incoming' && entry.phase === 'waiting' && !entry.probe;
export type DropCommand = Exclude<DropAction, { kind: 'list' }>;
export type DropControls = Listing<DropSnapshot> & { send: (command: DropCommand) => void };

export function dropIssue(reason: unknown): MessageKey {
  const code = reason && typeof reason === 'object' && 'detail' in reason ? reason.detail : reason;
  switch (code) {
    case 'drop_stale': return '传输或设备状态已变化，请刷新后重新确认。';
    case 'drop_permission': return '请恢复共享，并检查双方发送和接收文件的权限。';
    case 'drop_unsupported': return '对方不支持 Oink Drop。请更新对方的 Oink-H。';
    case 'drop_busy': return '传输队列已满。请等待其他传输结束。';
    case 'drop_source': return '文件已变化、不可读或不受支持。请重新选择。';
    case 'drop_destination': return '无法保存。请检查接收端的磁盘空间和写入权限。';
    case 'drop_integrity': return '文件校验未通过。请检查源文件并重新发送。';
    case 'drop_timeout': return '传输已超时。请检查连接并重新发送。';
    case 'drop_cancelled': return '已取消';
    default: return '无法确认传输结果。请检查连接并刷新队列。';
  }
}

function sameNames(a: string[], b: string[]) {
  return a.length === b.length && a.every((name, i) => name === b[i]);
}

// A click belongs to this exact ticket and the facts the user reviewed, not
// the row at a particular position. The backend independently checks the ID.
function authorized(before: DropSnapshot, after: DropSnapshot, action: DropCommand) {
  if (!before.active || !after.active) return false;
  if ('peer' in action && (!before.can_send || !after.can_send)) return false;
  if ((action.kind === 'accept' || action.kind === 'probe') && (!before.can_receive || !after.can_receive)) return false;
  if ('peer' in action) {
    const target = after.peers.find(peer => peer.device === action.peer);
    if (!target?.online || !target.supported || !before.peers.some(peer => peer.device === target.device &&
      peer.name === target.name && peer.online && peer.supported)) return false;
    if (action.kind === 'probe') return !after.entries.some(row => row.probe && row.peer === action.peer && !finished(row));
  }
  if ('selection' in action) {
    const chosen = before.selections.find(row => row.id === action.selection);
    return chosen && after.selections.some(row => row.id === chosen.id && sameNames(row.names, chosen.names));
  }
  if (action.kind === 'clear_finished') {
    const done = after.entries.filter(finished);
    return done.length > 0 && done.every(row => before.entries.some(old => old.id === row.id && finished(old)));
  }
  const old = before.entries.find(row => row.id === action.id);
  const row = after.entries.find(row => row.id === action.id);
  if (!row || !old || old.peer !== row.peer || old.peer_name !== row.peer_name || old.direction !== row.direction || old.probe !== row.probe) return false;
  if (action.kind === 'cancel') return !finished(row) && !offer(row);
  if (old.phase !== row.phase || old.files !== row.files || old.folders !== row.folders || old.total !== row.total || !sameNames(old.names, row.names)) return false;
  return action.kind === 'reveal' ? row.direction === 'incoming' && row.phase === 'ready' && !row.probe : offer(row);
}

export function dropControls(list: Listing<DropSnapshot>, api: ToolsApi): DropControls {
  return { ...list, send(action) {
    const before = list.value;
    if (!before?.active) return;
    list.change(action.kind, async (current, changed) => {
      const after = await api.drop({ kind: 'list' });
      if (!current()) return null;
      if ((changed() && ['accept', 'send', 'probe'].includes(action.kind)) || !authorized(before, after, action)) {
        throw { detail: 'drop_stale' };
      }
      return api.drop(action);
    }, dropIssue);
  } };
}
