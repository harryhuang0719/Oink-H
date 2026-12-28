import { useState } from 'react';
import { Button, Select, toast } from 'oink-ui';
import { api } from '../api/client';
import type { DeviceCard } from '../api/cards';
import type { AgentState } from '../api/store';
import { toFailure } from '../api/transport';
import type { DeviceKey } from '../api/types';
import { problemText, tr } from '../i18n';

function blockedBy(card: DeviceCard | undefined) {
  if (!card) return;
  const clipboard = card.status?.clipboard;
  if (card.pause?.paused || clipboard?.condition === 'local_paused') return tr('{0}，已暂停', card.name);
  if (clipboard?.configuredMode === 'local' || clipboard?.configuredMode === 'disabled') return tr('{0} 未共享剪贴板', card.name);
  if (clipboard?.condition === 'faulted') return problemText(clipboard.fault?.problem?.code ?? clipboard.fault?.code ?? 'resource_fault');
}

function sendFailure(error: unknown) {
  const failure = toFailure(error);
  // Only known codes are UI copy. A native failure detail could contain clipboard data.
  switch (failure.detail) {
    case 'clipboard_manual_required': return tr('请切换到手动模式');
    case 'clipboard_send_disabled': return tr('请开启剪贴板共享和发送');
    case 'clipboard_peer_unavailable': return tr('请检查接收设备的连接和共享设置');
    case 'clipboard_busy': return tr('操作进行中');
    case 'clipboard_changed': return tr('剪贴板已更改，请确认内容后重试');
    case 'clipboard_protected': return tr('无法发送受保护的剪贴板内容');
    case 'clipboard_empty': return tr('剪贴板中没有可发送的内容');
    case 'clipboard_unavailable': return tr('无法读取剪贴板，请检查权限后重试');
    default: return problemText(failure.problem.code);
  }
}

export function ClipboardSend({ state, enabled, pending }: { state: AgentState; enabled: boolean; pending: boolean }) {
  const { cards, overview } = state;
  const peers = cards?.cards.filter(c => !c.isSelf && c.connection.kind === 'online') ?? [];
  // Never silently retarget an existing selection when the roster changes.
  const [initial] = useState(() => peers.length === 1 ? peers[0].device : null);
  const [picked, setPicked] = useState<DeviceKey | null>(null);
  const [sending, setSending] = useState(false);
  const target = picked ?? (peers.length === 1 ? initial : null);
  const peer = peers.find(c => c.device === target);
  let reason: string | undefined;
  if (!overview || !cards) reason = tr('正在读取…');
  else if (!overview.sharing_enabled || overview.pause?.paused || overview.pause?.emergency || overview.service === 'paused') reason = tr('共享已暂停');
  else if (!enabled || state.clipboard?.send === false) reason = tr('请开启剪贴板共享和发送');
  else if (target && !peer) reason = tr('设备已离线');
  else if (!peers.length) reason = tr('没有在线设备');
  else reason = blockedBy(cards.cards.find(c => c.isSelf)) ?? blockedBy(peer);
  const disabled = pending || sending || !peer || !!reason;
  const send = async () => {
    if (disabled || !peer) return;
    setSending(true);
    try {
      await api.sendClipboardOnce(peer.device);
      toast.info({ title: tr('已提交剪贴板发送请求') });
    } catch (error) {
      toast.danger({ title: tr('无法发送剪贴板'), description: sendFailure(error) });
    } finally {
      setSending(false);
    }
  };
  return <>
    <div className="setp__clip-send">
      <Select size="sm" block aria-label={tr('接收设备')} placeholder={tr('选择接收设备')} title={peer?.name}
        value={peer?.device ?? null} onChange={setPicked} disabled={!peers.length || pending || sending}
        options={peers.map(c => ({ value: c.device, label: peers.some(other => other !== c && other.name === c.name)
          ? `${c.device.slice(0, 8)} · ${c.name}` : c.name }))}/>
      <Button size="sm" loading={sending} disabled={disabled} onClick={send}>{tr('发送一次')}</Button>
    </div>
    {reason && <span className="ok-row__desc" role="status">{reason}</span>}
  </>;
}
