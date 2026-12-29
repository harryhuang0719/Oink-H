import type { Device } from '../devices/types';
import type { DisplayWorkspace, WindowSession } from '../window-share/types';
import type { Screen } from './geometry';

/** The last verified key is for drawing only. Never restore it to the native session. */
export type DisplaySession = WindowSession & { retainedDisplayKey?: string };
type Session = Pick<DisplaySession, 'id' | 'peer' | 'direction' | 'display' | 'state' | 'source_display_key' | 'workspace' | 'retainedDisplayKey'>
  & { geometry?: Pick<WindowSession['geometry'], 'width' | 'height'> };

export interface DisplaySessions {
  localDeviceId?: string;
  sessions: readonly Session[];
}

export interface DisplayExtension {
  sessionId: string;
  sourceId: string;
  sourceName: string;
  viewerId: string;
  viewerName: string;
  state: 'connecting' | 'ready';
}

type Card = Pick<Device, 'id' | 'name' | 'group'>;

export function isLiveDisplay(session: Pick<WindowSession, 'display' | 'state'>) {
  return session.display && (session.state === 'connecting' || session.state === 'ready' || session.state === 'reconnecting');
}

export function isReconnecting(session: Pick<WindowSession, 'state' | 'workspace'>, peer?: Card) {
  // Card and window updates arrive independently. Keep the verified slot locked
  // even if the offline card is published first or the online card arrives last.
  const epoch = session.workspace?.transport_epoch ?? 0;
  return session.state === 'reconnecting' || (session.state === 'connecting' && epoch > 1)
    || (session.state === 'ready' && epoch > 0 && peer?.group === 'offline');
}

function projectionKey(session: Session, peer: Card) {
  const retained = isReconnecting(session, peer);
  if (peer.group !== 'online' && !(peer.group === 'offline' && retained)) return;
  const key = session.source_display_key ?? (retained ? session.retainedDisplayKey : undefined);
  if (typeof key === 'string' && key.trim()) return key;
}

function route(session: Session, source: Card, viewer: Card): DisplayExtension {
  return {
    sessionId: session.id,
    sourceId: source.id, sourceName: source.name,
    viewerId: viewer.id, viewerName: viewer.name,
    state: session.state === 'ready' && source.group !== 'offline' && viewer.group !== 'offline' ? 'ready' : 'connecting',
  };
}

export interface DisplayDock {
  sourceTileId: string;
  target: Screen;
  peer: string;
  extension: DisplayExtension;
  workspace: DisplayWorkspace;
  geometry?: Session['geometry'];
}

/** A dock is confirmed by the session, never inferred from screen positions.
 * The source's native UUID can arrive before that screen's geometry, especially
 * on the viewer. In that case the two keys still identify the existing slot. */
export function displayDock(screens: readonly Screen[], devices: readonly Card[], live: DisplaySessions): DisplayDock | null {
  const [session] = live.sessions;
  if (live.sessions.length !== 1 || !session.id || !isLiveDisplay(session) || !session.workspace?.docked_to?.trim()) return null;
  const local = devices.find(d => d.id === live.localDeviceId && d.group === 'self');
  const peer = devices.find(d => d.id === session.peer);
  const key = peer && projectionKey(session, peer);
  if (!local || !peer || !key) return null;
  const [source, viewer] = session.direction === 'source' ? [local, peer] : [peer, local];
  const sourceTileId = `${source.id}:${key}`;
  const from = screens.filter(s => s.id === sourceTileId);
  const targetKey = session.workspace.docked_to;
  const to = screens.filter(s => s.device === viewer.id && s.displayKey === targetKey);
  if (to.length !== 1 || to[0].virtual || from.length > 1
      || (from.length && (!from[0].virtual || from[0].displayKey !== key))) return null;
  return {
    sourceTileId, target: to[0], peer: peer.id,
    extension: route(session, source, viewer), workspace: session.workspace, geometry: session.geometry,
  };
}

/** A display key is local to its source. A session without an unambiguous
 * native tile does not get to create one, borrow a physical screen, or infer
 * ownership from a display's title, size, wallpaper or desktop coordinates. */
export function displayExtensions(
  screens: readonly Screen[],
  cards: ReadonlyMap<string, Card>,
  live?: DisplaySessions,
): ReadonlyMap<Screen, DisplayExtension | null> {
  const bound = new Map<Screen, DisplayExtension | null>();
  const local = live?.localDeviceId && cards.get(live.localDeviceId);
  if (!live || !local || local.group !== 'self') return bound;

  const active = live.sessions.filter(isLiveDisplay);
  for (const session of active) {
    const peer = cards.get(session.peer);
    const key = peer && projectionKey(session, peer);
    if (!peer || !key || !session.id) continue;
    if (session.direction !== 'source' && session.direction !== 'viewer') continue;
    const [source, viewer] = session.direction === 'source' ? [local, peer] : [peer, local];
    const candidates = screens.filter(s => s.device === source.id && s.displayKey === key);
    const screen = candidates[0];
    if (candidates.length !== 1 || !screen.virtual) continue;

    // A conflicting claim invalidates the first one as well. The order of
    // events from different peers never decides who can move a screen.
    if (bound.has(screen) || active.some(other => other !== session && other.id === session.id)) {
      bound.set(screen, null);
      continue;
    }
    bound.set(screen, route(session, source, viewer));
  }
  return bound;
}

/** Names may change during a drag. A change of owner or session may not. */
export function sameDisplaySession(a?: DisplayExtension, b?: DisplayExtension): boolean {
  return a?.sessionId === b?.sessionId && a?.sourceId === b?.sourceId
    && a?.viewerId === b?.viewerId && a?.state === b?.state;
}
