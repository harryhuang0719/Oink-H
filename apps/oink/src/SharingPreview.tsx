// Browser-only fixture: no native IPC, clipboard access, permission changes or network probes.
import { useState } from 'react';
import { OinkProvider } from 'oink-ui';
import { ClipboardHistory } from './clipboard-history/ClipboardHistory';
import type { HistoryAction, HistoryEntry, TransferAction, TransferEntry } from './clipboard-history/types';
import { DeviceList } from './devices/DeviceList';
import { DeviceTools } from './device-tools/DeviceTools';
import { sampleTools } from './device-tools/tools.fixture';
import type { Device } from './devices/types';
import { setLanguage, tr } from './i18n';
import { LocalNetworkHelp } from './permissions/LocalNetworkHelp';
import { ClipboardButton } from './window/ClipboardButton';
import { DesktopWindow } from './window/DesktopWindow';
import { version } from './version';

const params = new URLSearchParams(location.search);
setLanguage(params.get('lang') ?? 'en');
const pc = params.get('platform') === 'win';
const local: Device = {
  id: 'local', name: pc ? 'Windows PC' : 'MacBook Pro', os: pc ? 'win' : 'mac', group: 'self',
  ip: '', port: 0, latency: null, lastSeen: null, cursor: 'local', screen: 'shared', mouse: 'shared',
  keyboard: 'shared', clipboard: 'shared', speaker: { mode: 'unused', muted: false, volume: 55 }, gameMode: 'auto',
};
const remote: Device = { ...local, id: 'remote', name: pc ? 'MacBook Pro' : 'Windows PC', os: pc ? 'mac' : 'win',
  group: 'offline', lastSeen: Date.now() - 300000, offlineReason: 'address_stale' };

function sampleHistory() {
  const sample = (id: string, kind: HistoryEntry['kind'], from: Device, preview: string, bytes: number, available = true) =>
    ({ id, kind, from_name: from.name, preview, at_ms: Date.now() - Number(id) * 60000, bytes, available });
  let entries = params.has('empty') ? [] : [
    sample('1', 'text', remote, 'Research notes • Q4 review', 29),
    sample('2', 'files', local, 'Forecast.xlsx', 832340),
    sample('3', 'image', remote, '1920 × 1200', 1582400),
    sample('4', 'files', remote, 'Archive.zip', 240032, false),
  ];
  return async (action: HistoryAction) => {
    if (params.has('error')) throw new Error('unavailable');
    if (action.kind === 'clear') entries = [];
    if (action.kind === 'remove') entries = entries.filter(entry => entry.id !== action.id);
    if (action.kind === 'restore') {
      const entry = entries.find(entry => entry.id === action.id && entry.available);
      if (!entry) throw new Error('expired');
      entries = [entry, ...entries.filter(row => row.id !== entry.id)];
    }
    return { active: true, entries };
  };
}

function sampleTransfers() {
  const entry = (id: string, from_name: string, phase: TransferEntry['phase'], files: number,
    files_done: number, total: number, done: number): TransferEntry => ({
    id, from_name, phase, files, files_done, total, done, files_known: total > 0, can_fetch: phase === 'pending',
    can_cancel: ['queued', 'preparing', 'downloading', 'reconnecting'].includes(phase),
  });
  let entries = params.has('empty') ? [] : [
    entry('1', remote.name, 'downloading', 10, 4, 280000000, 168000000),
    entry('2', 'Design workstation – north studio – editing suite', 'queued', 2, 0, 0, 0),
    entry('3', 'Notebook', 'pending', 1, 0, 8500000, 0),
    entry('4', remote.name, 'ready', 4, 4, 3160000, 3160000),
    entry('5', 'Studio', 'failed', 3, 1, 0, 220000),
    entry('6', 'Home', 'cancelled', 2, 0, 6000000, 100000),
  ];
  return async (action: TransferAction) => {
    if (params.has('error')) throw new Error('unavailable');
    if (action.kind === 'clear_finished') entries = entries.filter(row => row.can_fetch || row.can_cancel);
    if (action.kind === 'fetch') entries = entries.map(row => row.id === action.id && row.can_fetch
      ? { ...row, phase: 'queued', can_fetch: false, can_cancel: true } : row);
    if (action.kind === 'cancel') {
      const row = entries.find(item => item.id === action.id && item.can_cancel);
      if (row) entries = [...entries.filter(item => item !== row), { ...row, phase: 'cancelled', can_cancel: false }];
    }
    return { active: !params.has('inactive'), entries };
  };
}

export function SharingPreview() {
  const [container, setContainer] = useState<HTMLDivElement | null>(null);
  const [expanded, setExpanded] = useState(true);
  const [online, setOnline] = useState(pc || params.has('online') || params.has('tools'));
  const [selected, setSelected] = useState<string | null>(null);
  const [request] = useState(sampleHistory);
  const [transferRequest] = useState(sampleTransfers);
  const [revealed, setRevealed] = useState('');
  const [tools] = useState(() => params.has('tools') ? sampleTools(params, remote.name, setRevealed) : null);
  const state = params.has('blocked') ? 'denied' : params.has('unknown') ? 'not_granted' : 'granted';
  const reconnect = async () => {
    if (params.has('failure')) throw new Error('unavailable');
    setOnline(true);
  };
  return <OinkProvider locale={document.documentElement.lang === 'zh-Hans' ? 'zh-CN' : 'en-US'} defaultTheme={params.has('dark') ? 'dark' : 'light'} defaultMotion="reduced">
    <div className="oink-app" data-view="main" data-platform={pc ? 'win' : 'mac'}>
      <DesktopWindow ref={setContainer} platform={pc ? 'win' : 'mac'} active title={tr('显示器排列')} state={{maximized:false,minimized:false,closed:false}}
        onMinimize={() => window.blur()} onClose={() => window.close()} onToggleMaximize={() => document.documentElement.requestFullscreen()}
        onActivate={() => window.focus()} navOpen={expanded} onToggleNav={() => setExpanded(!expanded)} titleEnd={<ClipboardButton/>} version={version}
        sideTools={tools && container && <DeviceTools container={container} devices={[local,remote]} expanded={expanded} paused={params.has('inactive')} api={tools}
          example={revealed ? tr('示例数据：模拟在文件夹中显示 {0}', revealed) : tr('示例数据，不会操作设备')}/>}
        nav={collapsed => <DeviceList devices={[local, online ? {...remote,group:'online',latency:6} : remote]} selectedId={selected}
          onSelect={setSelected} collapsed={collapsed} offlineHelp={<LocalNetworkHelp state={state} retry={reconnect} openSettings={reconnect}/>}/>}>
        <div className="disp"><div className="disp__canvas"/></div>
      </DesktopWindow>
      {container && <ClipboardHistory container={container} request={request} transferRequest={transferRequest}/>}
    </div>
  </OinkProvider>;
}
