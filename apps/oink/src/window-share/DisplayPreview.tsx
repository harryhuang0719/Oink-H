import { useState } from 'react';
import { OinkProvider } from 'oink-ui';
import { Arrangement } from '../arrange/Arrangement';
import { presentScreens } from '../arrange/adapter';
import type { Screen } from '../arrange/geometry';
import { DeviceList } from '../devices/DeviceList';
import type { Device } from '../devices/types';
import { setLanguage } from '../i18n';
import { DEFAULT_ACCENT } from '../settings/appearance';
import type { DisplayControls } from './extendScreen';

// Dev-only, isolated from IPC: ?fixture=display&lang=zh-Hans&theme=dark
const query = new URLSearchParams(location.search);
setLanguage(query.get('lang') ?? 'zh-Hans');
const mac: Device = {
  id: 'mac', name: 'MacBook Pro', os: 'mac', group: 'self', ip: '', port: 0, latency: null, lastSeen: null,
  cursor: 'local', screen: 'shared', mouse: 'shared', keyboard: 'shared', clipboard: 'shared',
  speaker: { mode: 'unused', muted: false, volume: 70 }, gameMode: 'auto',
};
const win: Device = { ...mac, id: 'win', name: 'Windows PC', group: 'online', os: 'win', latency: 2, cursor: 'remote' };
const devices = [mac, win];
const base: Screen[] = [
  { id: 'mac:main', device: mac.id, name: mac.name, x: 0, y: 0, w: 1728, h: 1117, wallpaper: 0 },
  { id: 'win:main', device: win.id, name: win.name, x: 1728, y: 0, w: 1920, h: 1200, wallpaper: 1 },
];
const extension: Screen = { ...base[0], id: 'mac:extra', virtual: true, displayKey: 'extra', y: -1200, w: 1920, h: 1200, wallpaper: 2 };

export function DisplayPreview() {
  const [selected, select] = useState<string | null>(null);
  const [allowed, allow] = useState(false);
  const [screens, setScreens] = useState(query.has('active') ? [...base, extension] : base);
  const active = screens.some(s => s.virtual);
  const display: DisplayControls = {
    role: 'source', pending: null, saving: null, needsRecording: false, paused: false,
    status: new Map([[win.id, query.has('old') ? 'unsupported' : 'supported']]),
    active: new Set(active ? [win.id] : []),
    grants: [{ peer: win.id, scope: 'preview', allowed }], setAccess: row => allow(!row.allowed),
    start: () => setScreens([...base, extension]), stop: () => { setScreens(base); select(null); },
    restore: () => select(extension.id),
  };
  const tiles = presentScreens(screens, devices, { localDeviceId: mac.id, sessions: active ? [{
    id: 'preview', peer: win.id, direction: 'source', display: true, state: 'ready', source_display_key: extension.displayKey,
  }] : [] });
  return <OinkProvider defaultTheme={query.get('theme') === 'dark' ? 'dark' : 'light'} defaultAccent={DEFAULT_ACCENT.value}>
    <div className="win" data-platform="mac" data-active="" style={{ inset: 0, paddingTop: 16 }}>
      <div className="win__body">
        <aside className="win__side" data-open=""><div className="win__side-clip">
          <DeviceList devices={devices} display={display} collapsed={false} selectedId={tiles.find(s => s.id === selected)?.device ?? null}
            onSelect={id => select(selected === `${id}:main` ? null : `${id}:main`)}/>
        </div></aside>
        <div className="win__content"><div className="disp"><div className="disp__canvas">
          <Arrangement screens={tiles} selectedId={selected} onSelect={select} onScreensChange={setScreens}
            settings={{ showHotZones: false, snapping: true, compact: false, padding: 24, step: 10 }}/>
        </div></div></div>
      </div>
    </div>
  </OinkProvider>;
}
