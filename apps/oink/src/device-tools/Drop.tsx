import { useId, useState } from 'react';
import { Button, Icon } from 'oink-ui';
import { size } from '../clipboard-history/size';
import { tr } from '../i18n';
import { dropIssue, finished, offer, type DropControls } from './dropActions';
import type { DropEntry, DropPeer, DropSelection, ToolsApi } from './requests';

export function peerLabel(peer: Pick<DropPeer, 'device' | 'name'>) {
  const name = peer.name.replace(/[\u202a-\u202e\u2066-\u2069\r\n]/gu, '');
  return `${name || tr('未知设备')} · ${peer.device.slice(0, 8)}`;
}

function Names({ names }: { names: string[] }) {
  // Keep extensions visible even when a remote filename uses bidi overrides.
  const clean = (text: string) => text.replace(/[\u202a-\u202e\u2066-\u2069\r\n]/gu, '');
  if (!names.length) return null;
  if (names.length === 1) return <bdi className="tool-strong">{clean(names[0])}</bdi>;
  return <details className="drop-names"><summary><bdi>{clean(names[0])}</bdi> · {tr('项目数：{0}', names.length)}</summary>
    <ul>{names.map((name, i) => <li key={i}><bdi>{clean(name)}</bdi></li>)}</ul></details>;
}

function Selection({ chosen, drop, peers }: { chosen: DropSelection; drop: DropControls; peers: DropPeer[] }) {
  const [target, setTarget] = useState('');
  const id = useId();
  const available = peers.find(peer => peer.device === target && peer.supported && peer.online);
  return <li className="tool-row">
    <div id={id} className="tool-column">
      <Names names={chosen.names}/>
      {available && <span>{tr('tools|发往')} <bdi>{peerLabel(available)}</bdi></span>}
    </div>
    <div className="tool-actions">
      <select className="tool-select" aria-label={tr('接收设备')} aria-describedby={id} disabled={!!drop.pending}
        value={available ? target : ''} onChange={event => setTarget(event.target.value)}>
        <option value="">{tr('选择接收设备')}</option>
        {peers.map(peer => <option key={peer.device} value={peer.device} disabled={!peer.online || !peer.supported}>
          {peerLabel(peer)}{!peer.online ? ` · ${tr('离线')}` : !peer.supported ? ` · ${tr('需要更新')}` : ''}
        </option>)}
      </select>
      <Button size="sm" variant="accent" disabled={!!drop.pending || !available} aria-describedby={id}
        onClick={event => { if (available && event.detail <= 1) drop.send({ kind: 'send', selection: chosen.id, peer: available.device }); }}>{tr('发送')}</Button>
      <Button size="sm" variant="ghost" disabled={!!drop.pending} aria-describedby={id}
        onClick={event => { if (event.detail <= 1) drop.send({ kind: 'dismiss', selection: chosen.id }); }}>{tr('移除选择')}</Button>
    </div>
  </li>;
}

const phaseText = {
  preparing: '准备中', waiting: '等待对方接收', transferring: '传输中', reconnecting: '正在重连', ready: '已接收',
  cancelled: '已取消', failed: '传输失败', declined: '已拒绝接收',
} as const;

export function Transfer({ row, drop }: { row: DropEntry; drop: DropControls }) {
  const info = useId();
  const incoming = row.direction === 'incoming';
  const phase = row.probe && row.phase === 'ready' ? tr('双向校验通过') : offer(row) ? tr('等待你接收') : row.probe && row.phase === 'waiting'
    ? tr('正在自检…') : row.phase === 'ready' && !incoming ? tr('已发送完毕') : tr(phaseText[row.phase]);
  const progress = row.phase === 'transferring' || row.phase === 'reconnecting';
  const percent = progress && row.total > 0 ? Math.min(100, Math.floor(row.done * 100 / row.total)) : undefined;
  const peer = peerLabel({ name: row.peer_name, device: row.peer });
  const command = (kind: 'decline' | 'accept' | 'cancel' | 'reveal', label: string) => <Button size="sm"
    variant={kind === 'accept' ? 'accent' : 'ghost'} aria-describedby={info} disabled={!!drop.pending}
    onClick={event => { if (event.detail <= 1) drop.send({ kind, id: row.id }); }}>{label}</Button>;
  return <div className="tool-row drop-row" data-phase={row.phase}>
    <div className="tool-column" id={info}>
      <div className="tool-between">
        <span>{row.probe ? tr('双向文件自检') : incoming ? tr('tools|来自') : tr('tools|发往')} <bdi>{peer}</bdi></span>
        <span className="drop-phase" role="status">{phase}</span>
      </div>
      {!row.probe && <Names names={row.names}/>}
      <div className="tool-stats">
        <span>{tr('文件：{0}，文件夹：{1}', row.files, row.folders)}</span>
        <span>{progress || (row.phase !== 'ready' && row.done > 0) ? `${size(row.done)} / ` : ''}
          {row.phase === 'preparing' && !row.total ? tr('总大小未知') : size(row.total)}</span>
        {percent !== undefined && <span>{percent}%</span>}
      </div>
      {progress && <progress aria-label={tr('传输进度')} aria-describedby={info} max={100} value={percent}/>}
      {row.problem && row.phase !== 'cancelled' && row.phase !== 'declined' && <span className="tool-error">{tr(dropIssue(row.problem))}</span>}
    </div>
    {offer(row) ? <div className="tool-actions">{command('decline', tr('拒绝接收'))}{command('accept', tr('接收文件'))}</div>
      : !finished(row) ? command('cancel', tr('取消')) : row.phase === 'ready' && incoming && !row.probe ? command('reveal', tr('在文件夹中显示')) : null}
  </div>;
}

export function Drop({ drop, api, paused }: { drop: DropControls; api: ToolsApi; paused: boolean }) {
  const { value, error, pending, refresh } = drop;
  const queue = !paused && value?.active ? value : null;
  const pick = (folders: boolean) => drop.change(folders ? 'folders' : 'files', async current => {
    if (!await api.pick(folders) || !current()) return null;
    return api.drop({ kind: 'list' });
  }, () => '无法读取所选项目。请检查文件权限后重试。');
  const incoming = queue?.can_receive ? queue.entries.filter(offer) : [];
  const records = queue?.entries.filter(row => !offer(row)) ?? [];
  return <>
    <div className="tool-actions" aria-busy={!!pending}>
      <Button size="sm" disabled={!!pending || !queue?.can_send} loading={pending === 'files'} onClick={() => pick(false)}><Icon name="plus"/>{tr('选择文件')}</Button>
      <Button size="sm" disabled={!!pending || !queue?.can_send} loading={pending === 'folders'} onClick={() => pick(true)}><Icon name="folder"/>{tr('选择文件夹')}</Button>
      <Button size="sm" className="tool-end" variant="ghost" onClick={() => refresh(true)} disabled={!!pending}><Icon name="refresh"/>{error ? tr('重试') : tr('刷新')}</Button>
    </div>
    {error && <p role="alert" className="tool-error">{tr(error)}</p>}
    <div className="tool-scroll ok-scroll ok-focusable" role="region" aria-label={tr('传输记录')} tabIndex={0}>
      {!queue ? !error && <p className="tool-empty" role="status">{paused || value ? tr('请恢复共享，并检查双方发送和接收文件的权限。') : tr('正在读取…')}</p> : <>
        {incoming.length > 0 && <section><h3>{tr('待接收：{0}', incoming.length)}</h3>
          {incoming.map(row => <Transfer key={row.id} row={row} drop={drop}/>)}</section>}
        {queue.selections.length > 0 && <section><h3>{tr('待发送：{0}', queue.selections.length)}</h3>
          {!queue.peers.some(peer => peer.online && peer.supported) && <p className="tool-warn">{tr('没有可接收的设备。请确认对方已配对、在线且支持 Oink Drop。')}</p>}
          <ol>{queue.selections.map(chosen => <Selection key={chosen.id} chosen={chosen} drop={drop} peers={queue.peers}/>)}</ol>
        </section>}
        {records.length > 0 && <section><div className="tool-between"><h3>{tr('传输记录')}</h3>
          <Button size="sm" variant="ghost" disabled={!!pending || !records.some(finished)}
            onClick={event => { if (event.detail <= 1) drop.send({ kind: 'clear_finished' }); }}>{tr('清除已结束的记录')}</Button></div>
          {records.map(row => <Transfer key={row.id} row={row} drop={drop}/>)}
        </section>}
        {!queue.selections.length && !queue.entries.length && <p className="tool-empty" role="status">{tr('在这里选择文件或文件夹，再发送给已配对的设备。')}</p>}
      </>}
    </div>
  </>;
}
