import { useRef, useState } from 'react';
import { snap } from '../api/layoutProfiles.fixture';
import { ContextMenu, OinkProvider, Toaster } from 'oink-ui';
import { ApiFailure } from '../api/client';
import { Arrangement } from '../arrange/Arrangement';
import { presentScreens, projectDock } from '../arrange/adapter';
import { displayDock } from '../arrange/extensions';
import type { Rect, Screen } from '../arrange/geometry';
import { DeviceList } from '../devices/DeviceList';
import type { Device } from '../devices/types';
import { setLanguage, tr } from '../i18n';
import { DEFAULT_ACCENT } from '../settings/appearance';
import { displayAction, dockHint, fixedResolutions, type DisplayControls } from './extendScreen';
import type { DisplayWorkspace, WindowScene, WindowSceneReport, WindowSession } from './types';
import { usableSource, useWindowTools, type WindowToolApi } from './useWindowTools';
import { WindowMenuItems } from './WindowTiles';

// Dev-only, isolated from IPC: ?fixture=display&active&dock[&reconnect][&timing=waiting_capture]
// Both fixtures accept timing=v091 for latency only and capture=measured|missing|old|stale|idle|slow.
const params = new URLSearchParams(location.search);
setLanguage(params.get('lang') ?? 'zh-Hans');
const mac: Device = {
  id: 'mac', name: 'MacBook Pro', os: 'mac', group: 'self', ip: '', port: 0, latency: null, lastSeen: null,
  cursor: 'local', screen: 'shared', mouse: 'shared', keyboard: 'shared', clipboard: 'shared',
  speaker: { mode: 'unused', muted: false, volume: 70 }, gameMode: 'auto',
};
const win: Device = { ...mac, id: 'win', name: 'Windows PC', group: 'online', os: 'win', latency: 2, cursor: 'remote' };
const online = [mac, win];
const offline: Device[] = [mac, { ...win, group: 'offline', latency: null, offlineReason: 'disconnected' }];
const base: Screen[] = [
  { id: 'mac:main', device: mac.id, name: mac.name, x: 0, y: 0, w: 1728, h: 1117, labelWidth: 3456, labelHeight: 2234, wallpaper: 0 },
  { id: 'mac:top', device: mac.id, name: mac.name, x: -192, y: -1080, w: 1920, h: 1080, labelWidth: 3840, labelHeight: 2160, wallpaper: 1 },
  { id: 'mac:portrait', device: mac.id, name: mac.name, x: 1728, y: -803, w: 1080, h: 1920, labelWidth: 2160, labelHeight: 3840, wallpaper: 2 },
  { id: 'win:main', device: win.id, displayKey: 'main', name: win.name, x: -1668, y: 0, w: 1668, h: 1042, labelWidth: 2880, labelHeight: 1800, wallpaper: 3 },
];
const extension: Screen = { id: 'mac:extra', device: mac.id, name: mac.name, virtual: true, displayKey: 'extra', x: 0, y: 1117, w: 1920, h: 1200, wallpaper: 4 };

const followSize = { width: 2880, height: 1800, scale: 2 };

// ?fixture=display&active&dock&scenes=sample|long|missing|viewer|busy|slow|no-windows|denied|expired
// No IPC or storage. Example scenes only exist when explicitly requested.
function demoTools(mode: string | null): WindowToolApi & { stop(): void } {
  let next = 0, snapshot = 0, undo = 0, sent = false, first = true;
  function fail(message: string): never {
    throw new ApiFailure({ code: 'unavailable', message,
      problem: { code: 'local_service_unavailable', unknownCode: null, nativeCode: null, retryAfterMs: null } });
  }
  const example = (name: string, windows: number, screens: number): WindowScene =>
    ({ id: (++next).toString(16).padStart(32, '0'), name, windows, screens });
  let scenes = mode === 'long' ? [example('QuarterlyResearchConferenceNotes', 32, 4)]
    : mode && mode !== 'viewer' && mode !== 'empty' ? [example('Office', 7, 4), example('Research', 3, 2)] : [];
  return {
    stop() { sent = false; undo = 0; },
    async moveActive() { sent = !sent; return sent ? 'sent' : 'returned'; },
    async snapActive(_id, tile) { sent = true; return { adjusted: tile === 'right' }; },
    async scenes(_id, action) {
      if (mode === 'slow') await new Promise(resolve => setTimeout(resolve, 1200));
      if (mode === 'busy' && first) {
        first = false;
        fail('window_scene_busy');
      }
      const result: WindowSceneReport = { available: mode !== 'viewer', scenes, can_undo: !!undo, applied: 0, adjusted: 0, skipped: 0 };
      if (!result.available) return result;
      switch (action.kind) {
        case 'save': scenes = [...scenes, example(action.name, 5, 4)]; break;
        case 'rename': scenes = scenes.map(s => s.id === action.id ? { ...s, name: action.name } : s); break;
        case 'update': scenes = scenes.map(s => s.id === action.id ? { ...s, windows: 5, screens: 4 } : s); break;
        case 'delete': scenes = scenes.filter(s => s.id !== action.id); break;
        case 'candidates': {
          if (mode === 'denied' && first) { first = false; fail('accessibility_permission_required'); }
          snapshot++;
          const apps = mode === 'no-windows' ? [] : mode === 'long'
            ? Array<string>(15).fill('Quarterly Research Conference Notes')
            : ['Safari', 'Finder', 'Safari', 'Notes', 'Calendar'];
          const ordinals = new Map<string, number>();
          result.candidates = apps.map((app, i) => {
            const ordinal = (ordinals.get(app) ?? 0) + 1;
            ordinals.set(app, ordinal);
            return { token: `preview-${snapshot}-${i}`, app, ordinal };
          });
          break;
        }
        case 'arrange': {
          if (mode === 'expired' && first) { first = false; fail('window_scene_selection'); }
          result.skipped = mode === 'missing' ? action.tokens.length : 0;
          result.applied = action.tokens.length - result.skipped;
          if (result.applied) undo = result.applied;
          break;
        }
        case 'apply': case 'apply_by_app': {
          const count = scenes.find(s => s.id === action.id)!.windows;
          result.skipped = mode === 'missing' ? count : count === 7 ? 2 : 0;
          if (action.kind === 'apply_by_app' && mode !== 'missing' && result.skipped) {
            result.matched_by_app = 1;
            result.skipped--;
          }
          result.applied = count - result.skipped;
          result.adjusted = result.applied && result.skipped ? 1 : 0;
          if (result.applied) undo = result.applied;
          break;
        }
        case 'undo': result.applied = undo; undo = 0; break;
      }
      return { ...result, scenes, can_undo: !!undo };
    },
  };
}

export function DisplayPreview({ query = params }: { query?: URLSearchParams }) {
  const controls = !query.has('old') && (query.has('dock') || query.has('separate'));
  const enhanced = controls && !query.has('legacy');
  const initialWorkspace: DisplayWorkspace = {
    visible: true, resolution: enhanced && query.has('capture') ? 'fixed_1800p' : 'fixed_1200p', enhanced,
    transport_epoch: enhanced && !query.has('v09') ? 1 : 0,
    docked_to: controls && !query.has('separate') ? 'main' : null,
  };
  const [reconnecting, setReconnecting] = useState(!!initialWorkspace.transport_epoch && query.has('active') && query.has('reconnect'));
  const devices = reconnecting ? offline : online;
  const [selected, select] = useState<string | null>(null);
  const [allowed, allow] = useState(false);
  const [workspace, setWorkspace] = useState(reconnecting ? { ...initialWorkspace, transport_epoch: 2 } : initialWorkspace);
  const [screens, setScreens] = useState(query.has('active') ? [...base, extension] : base);
  const active = screens.some(s => s.virtual);
  const destination = useRef<Rect | null>(null);
  const [preview, setPreview] = useState<Record<string, Rect> | null>(null);
  const [demo] = useState(() => demoTools(query.get('scenes')));
  const { width, height } = workspace.resolution === 'follow' ? followSize : fixedResolutions[workspace.resolution];
  const rect = { x: 0, y: extension.y, width, height };
  const session = {
    id: 'preview', peer: win.id, direction: 'source', display: true, state: reconnecting ? 'reconnecting' : 'ready',
    source_display_key: reconnecting ? null : extension.displayKey,
    retainedDisplayKey: reconnecting ? extension.displayKey : undefined,
    source_window: { id: 1, pid: 0, app_name: mac.name, title: '', rect }, error: null, offer_sdp: null,
    workspace: controls ? workspace : null, geometry: { revision: 1, width, height, rect, rtp_timestamp: 0 },
  } satisfies WindowSession & { retainedDisplayKey?: string };
  const paused = query.has('paused');
  const source = active && !paused && usableSource(session, win) ? session : undefined;
  const tools = useWindowTools(source, demo);
  const display: DisplayControls = {
    role: 'source', preview: true, pending: null, saving: null, needsRecording: false, paused, ...tools, sourceId: source?.id,
    status: new Map([[win.id, query.has('old') ? 'unsupported' : 'supported']]),
    active: new Set(active ? [win.id] : []),
    grants: [{ peer: win.id, scope: 'preview', allowed }], setAccess: row => allow(!row.allowed),
    live: { localDeviceId: mac.id, sessions: active ? [session] : [] },
    start: (_peer, separate) => {
      setWorkspace(separate ? { ...initialWorkspace, docked_to: null } : initialWorkspace);
      setScreens([...base, extension]);
    },
    stop: () => { demo.stop(); setReconnecting(false); setScreens(base); select(null); },
    restore: () => select(extension.id),
    control: (_session, command) => {
      if (command.kind === 'show') {
        setWorkspace(current => ({ ...current, visible: command.visible }));
        return;
      }
      const { resolution } = command;
      setWorkspace(current => ({ ...current, resolution }));
      if (workspace.docked_to) return;
      const { width, height, scale } = resolution === 'follow' ? followSize : fixedResolutions[resolution];
      setScreens(current => current.map(s => s.id === extension.id
        ? { ...s, w: width / scale, h: height / scale, labelWidth: width, labelHeight: height } : s));
    },
  };
  const native = presentScreens(screens, devices, display.live);
  const dock = displayDock(native, devices, display.live);
  const tiles = projectDock(native, dock);
  const move = displayAction(win, display)?.move;
  const list = <DeviceList devices={devices} display={display} collapsed={false} selectedId={tiles.find(s => s.id === selected)?.device ?? null}
    onSelect={id => select(selected === `${id}:main` ? null : `${id}:main`)}/>;
  return <OinkProvider defaultTheme={query.get('theme') === 'dark' ? 'dark' : 'light'} defaultAccent={DEFAULT_ACCENT.value}>
    <Toaster position="bottom-right"/>
    <div className="win" data-platform="mac" data-active="" style={{ inset: 0, paddingTop: 16 }}>
      <div className="win__body">
        <aside className="win__side" data-open=""><div className="win__side-clip">
          {move && query.has('menu') ? <ContextMenu menu={<WindowMenuItems move={move}/>} className="devmenu">
            <div onContextMenu={event => { if (!(event.target as Element).closest('[data-ctx="device:win"]')) event.preventDefault(); }}>{list}</div>
          </ContextMenu> : list}
        </div></aside>
        <div className="win__content"><div className="disp"><div className="disp__canvas">
          <Arrangement screens={tiles} readOnly={!!dock || reconnecting} selectedId={selected} onSelect={select} onScreensChange={setScreens}
            screenEditable={s => s.extension?.state === 'ready'} screenPreview={preview} onScreenMove={move => {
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
        </div>
          {reconnecting ? <p className="disp__dock-hint">{tr('正在重连，桌面最多保留 30 秒。')}</p>
            : dock && <p className="disp__dock-hint" role="status">{dockHint()}</p>}
        </div></div>
      </div>
    </div>
  </OinkProvider>;
}
