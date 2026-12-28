import { useRef, useState } from 'react';
import { snap } from '../api/layoutProfiles.fixture';
import { OinkProvider } from 'oink-ui';
import { Arrangement } from '../arrange/Arrangement';
import { presentScreens } from '../arrange/adapter';
import type { Rect, Screen } from '../arrange/geometry';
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
  { id: 'mac:main', device: mac.id, name: mac.name, x: 0, y: 0, w: 1728, h: 1117, labelWidth: 3456, labelHeight: 2234, wallpaper: 0 },
  { id: 'mac:top', device: mac.id, name: mac.name, x: -192, y: -1080, w: 1920, h: 1080, labelWidth: 3840, labelHeight: 2160, wallpaper: 1 },
  { id: 'mac:portrait', device: mac.id, name: mac.name, x: 1728, y: -803, w: 1080, h: 1920, labelWidth: 2160, labelHeight: 3840, wallpaper: 2 },
  { id: 'win:main', device: win.id, name: win.name, x: -1668, y: 0, w: 1668, h: 1042, labelWidth: 2880, labelHeight: 1800, wallpaper: 3 },
];
const extension: Screen = { id: 'mac:extra', device: mac.id, name: mac.name, virtual: true, displayKey: 'extra', x: 0, y: 1117, w: 1920, h: 1200, wallpaper: 4 };

export function DisplayPreview() {
  const [selected, select] = useState<string | null>(null);
  const [allowed, allow] = useState(false);
  const [screens, setScreens] = useState(query.has('active') ? [...base, extension] : base);
  const active = screens.some(s => s.virtual);
  const destination = useRef<Rect | null>(null);
  const [preview, setPreview] = useState<Record<string, Rect> | null>(null);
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
            screenEditable={s => !!s.extension} screenPreview={preview} onScreenMove={move => {
              if (move.type === 'drag') {
                const key = { device: mac.id, display: move.id };
                const result = snap({
                  device: mac.id, token: 'preview', primary: { device: mac.id, display: base[0].id },
                  screens: screens.filter(s => s.device === mac.id).map(s => ({
                    screen: { device: mac.id, display: s.id }, origin: { x: s.x, y: s.y }, size: { w: s.w, h: s.h },
                  })),
                }, key, move.desired, screens.filter(s => s.device !== mac.id));
                const target = result.screens.find(s => s.screen.display === move.id)!;
                destination.current = { ...target.origin, ...target.size };
                setPreview({ [move.id]: destination.current });
              } else {
                const final = destination.current;
                if (!move.cancelled && final) setScreens(screens.map(s => s.id === move.id ? { ...s, ...final } : s));
                destination.current = null;
                setPreview(null);
              }
            }}
            settings={{ showHotZones: false, snapping: true, compact: false, padding: 24, step: 10 }}/>
        </div></div></div>
      </div>
    </div>
  </OinkProvider>;
}
