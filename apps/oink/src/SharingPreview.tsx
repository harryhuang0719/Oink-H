// Browser-only fixture: no native IPC, clipboard access, permission changes or network probes.
import { useState } from 'react';
import { OinkProvider } from 'oink-ui';
import { ClipboardHistory } from './clipboard-history/ClipboardHistory';
import type { HistoryAction, HistoryEntry } from './clipboard-history/types';
import { DeviceList } from './devices/DeviceList';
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

export function SharingPreview() {
  const [container, setContainer] = useState<HTMLDivElement | null>(null);
  const [expanded, setExpanded] = useState(true);
  const [online, setOnline] = useState(pc || params.has('online'));
  const [selected, setSelected] = useState<string | null>(null);
  const [request] = useState(sampleHistory);
  const state = params.has('blocked') ? 'denied' : params.has('unknown') ? 'not_granted' : 'granted';
  const reconnect = async () => {
    if (params.has('failure')) throw new Error('unavailable');
    setOnline(true);
  };
  return <OinkProvider defaultTheme={params.has('dark') ? 'dark' : 'light'} defaultMotion="reduced">
    <div className="oink-app" data-view="main" data-platform={pc ? 'win' : 'mac'}>
      <DesktopWindow ref={setContainer} platform={pc ? 'win' : 'mac'} active title={tr('显示器排列')} state={{maximized:false,minimized:false,closed:false}}
        onMinimize={() => window.blur()} onClose={() => window.close()} onToggleMaximize={() => document.documentElement.requestFullscreen()}
        onActivate={() => window.focus()} navOpen={expanded} onToggleNav={() => setExpanded(!expanded)} titleEnd={<ClipboardButton/>} version={version}
        nav={collapsed => <DeviceList devices={[local, online ? {...remote,group:'online',latency:6} : remote]} selectedId={selected}
          onSelect={setSelected} collapsed={collapsed} offlineHelp={<LocalNetworkHelp state={state} retry={reconnect} openSettings={reconnect}/>}/>}>
        <div className="disp"><div className="disp__canvas"/></div>
      </DesktopWindow>
      {container && <ClipboardHistory container={container} request={request}/>}
    </div>
  </OinkProvider>;
}
