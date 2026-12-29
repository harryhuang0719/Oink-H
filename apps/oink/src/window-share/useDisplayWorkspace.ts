import { useEffect, useMemo, useRef, useState } from 'react';
import { toast } from 'oink-ui';
import { ApiFailure, api, shell } from '../api/client';
import { agent } from '../api/store';
import type { PermissionItem } from '../api/types';
import { isLiveDisplay, isReconnecting, type DisplaySession } from '../arrange/extensions';
import type { Device } from '../devices/types';
import { problemText, tr } from '../i18n';
import { viewer, windowShare, type DisplayAccess } from './api';
import { needsScreenRecording, shareErrorText } from './errors';
import type { ExtendScreenStatus } from './extendScreen';
import type { DisplayCommand, WindowSession } from './types';
import { usableSource, useWindowTools } from './useWindowTools';

// Choose the direction by platform at the boundary. The rest of the workspace
// follows source/viewer roles and the actual session supplied by the backend.
export function displayRole(local: 'mac' | 'win', peer: Device['os']) {
  if (local === 'mac' && peer === 'win') return 'source';
  if (local === 'win' && peer === 'mac') return 'viewer';
  return null;
}

function describe(error: unknown) {
  if (error instanceof ApiFailure && error.detail) return shareErrorText(error.detail);
  return problemText(error instanceof ApiFailure ? error.problem.code : 'unavailable');
}

function failure(error: unknown) {
  return error instanceof ApiFailure ? error.detail : undefined;
}

/** Ask on the Mac only, and register the OS request only on explicit Grant. */
function askScreenRecording(requested: { current: boolean }) {
  toast.warning({
    id: 'screen-recording-required',
    title: tr('扩展屏需要屏幕录制权限'),
    description: tr('请在 Mac 的“系统设置 › 隐私与安全性 › 屏幕录制”中允许 Oink-H'),
    duration: 0,
    action: { label: requested.current ? tr('打开设置') : tr('前往授权'), onClick: () => {
      const grant = requested.current ? api.openPermissionSettings : api.requestPermission;
      void grant('screen_recording').then(() => {
        requested.current = true;
        return agent.query('permissions', api.permissions).catch(() => {});
      }, error => { toast.danger({ title: tr('无法开启扩展屏'), description: describe(error) }); });
    } },
  });
}

/** Opens the page of macOS that decides about notifications on a shared screen. */
export function openNotificationSettings() {
  void shell.openNotificationSettings().catch(() => {
    toast.danger({ title: tr('无法打开系统设置'), description: tr('请自己打开系统设置，再点“通知”。') });
  });
}

const notificationsExplained = 'oink:display-notifications';
/** macOS shows no notifications and plays none of their sounds while a screen is
 * shared, which includes the extended display. Oink-H can neither read nor change
 * that setting, so it explains it until the hint has been closed once. */
function explainNotifications() {
  try { if (localStorage.getItem(notificationsExplained)) return; }
  catch { return; } // Nothing could be remembered: stay silent instead of repeating it.
  toast.info({
    id: 'display-notifications',
    title: tr('扩展屏开着时，macOS 不弹通知'),
    description: tr('提示音也不会响。想照常收到，请把“当镜像或共享屏幕时”改成“允许通知”。'),
    duration: 0,
    action: { label: tr('打开设置'), onClick: openNotificationSettings },
    onDismiss: () => { try { localStorage.setItem(notificationsExplained, '1'); } catch { /* as above */ } },
  });
}

type LiveSession = DisplaySession & { withdrawn?: true };

function forProjection(session: WindowSession, prior?: LiveSession): LiveSession {
  // The agent removes the whole workspace on revocation, unlike a normal
  // rejoin which retains it. Never turn its old key into a window command.
  if (prior?.workspace && !session.workspace) {
    return { ...session, source_display_key: null, withdrawn: true };
  }
  if (!prior || !isReconnecting(session) || session.source_display_key
      || prior.peer !== session.peer || prior.direction !== session.direction) return session;
  const retainedDisplayKey = prior.source_display_key ?? prior.retainedDisplayKey;
  return retainedDisplayKey ? { ...session, retainedDisplayKey } : session;
}

export function useDisplayWorkspace(enabled: boolean, platform: 'mac' | 'win', devices: readonly Device[],
  permissions: readonly PermissionItem[] = []) {
  const [live, setLive] = useState<ReadonlyMap<string, LiveSession>>(new Map());
  const [status, setStatus] = useState<ReadonlyMap<string, ExtendScreenStatus>>(new Map());
  const [grants, setGrants] = useState<DisplayAccess[]>([]);
  const [pending, setPending] = useState<string | null>(null);
  const [saving, setSaving] = useState<string | null>(null);
  const [stopping, setStopping] = useState<string | null>(null);
  const revision = useRef(0);
  const saveInFlight = useRef(false);
  const starting = useRef(false);
  const recordingRequested = useRef(false);
  const local = devices.find(d => d.group === 'self');
  const localDeviceId = local?.id;
  const paused = !!local?.paused;
  const candidates = devices.filter(d => d.group === 'online' && displayRole(platform, d.os));
  const peers = candidates.map(d => d.id).sort().join(',');
  const memberIds = devices.filter(d => d.group !== 'self' && displayRole(platform, d.os)).map(d => d.id).sort().join(',');
  const role: 'source' | 'viewer' = platform === 'mac' ? 'source' : 'viewer';
  // Known before a session is attempted, so the click can say what is missing
  // even while no viewer is connected. The backend checks again on start.
  const needsRecording = role === 'source' && permissions.some(p =>
    p.kind === 'screen_recording' && ['NotGranted', 'NotDetermined', 'Denied'].includes(p.state));

  useEffect(() => {
    if (!enabled) {
      // While unsubscribed, the session could end or reconnect with the same ID.
      setLive(previous => previous.size ? new Map() : previous);
      return;
    }
    let active = true;
    // Subscribe before reading the initial snapshot. An ended session must not
    // be resurrected by a response sent before its close event.
    const changed = new Set<string>();
    let loading = true;
    const unsubscribe = agent.onEvent(event => {
      if (event.type !== 'window_share') return;
      const session = event.data.session;
      if (!session.display) return;
      if (loading) changed.add(session.id);
      setLive(previous => {
        const prior = previous.get(session.id);
        const live = isLiveDisplay(session);
        if (live && (prior?.withdrawn || (session.workspace
          && (prior?.workspace?.transport_epoch ?? 0) > (session.workspace.transport_epoch ?? 0)))) return previous;
        const next = new Map(previous);
        if (live) next.set(session.id, forProjection(session, prior));
        else next.delete(session.id);
        return next;
      });
      if (session.state !== 'failed') return;
      if (session.direction === 'source' && needsScreenRecording(session.error)) askScreenRecording(recordingRequested);
      else toast.danger({
        title: tr('扩展屏已中断'),
        description: session.error ? shareErrorText(session.error) : tr('窗口连接已中断'),
      });
    });
    void windowShare.sessions().then(sessions => {
      if (!active) return;
      const initial = (sessions ?? []).filter(isLiveDisplay);
      setLive(previous => {
        const next = new Map([...previous].filter(([id]) => changed.has(id)));
        for (const session of initial) {
          const current = previous.get(session.id);
          if (!changed.has(session.id)) next.set(session.id, forProjection(session, current));
          // A loss event can beat the initial ready snapshot. Borrow only its
          // verified key, never the older state, SDP or visibility.
          else if (current && !current.withdrawn && isReconnecting(current) && !current.retainedDisplayKey
              && (session.workspace?.transport_epoch ?? 0) <= (current.workspace?.transport_epoch ?? 0)) {
            next.set(session.id, forProjection(current, session));
          }
        }
        return next;
      });
    }).catch(() => {}).finally(() => { loading = false; });
    return () => { active = false; unsubscribe(); };
  }, [enabled, localDeviceId]);

  const sessions = useMemo(() => [...live.values()], [live]);
  const source = enabled && role === 'source' && !paused && local?.os === 'mac' ? sessions.find(s =>
    s.id !== stopping && status.get(s.peer) !== 'unsupported' && usableSource(s, candidates.find(d => d.id === s.peer))) : undefined;
  const tools = useWindowTools(source);
  const reconnecting = sessions.find(s => isReconnecting(s, devices.find(d => d.id === s.peer)));
  const sharing = sessions.some(s => s.direction === 'source' && (s.state === 'ready' || isReconnecting(s)));
  useEffect(() => { if (sharing) explainNotifications(); }, [sharing]);
  // Updating a video frame must not cause a new profile query. Binding, closing
  // or replacing a display, on the other hand, can change native editability.
  const binding = useMemo(() => JSON.stringify(sessions.map(s =>
    [s.id, s.state, s.source_display_key, s.workspace?.docked_to, s.peer, s.geometry.rect.width, s.geometry.rect.height])), [sessions]);
  const previousBinding = useRef('[]');
  useEffect(() => {
    if (!enabled || previousBinding.current === binding) return;
    previousBinding.current = binding;
    void agent.refresh('layoutProfiles', api.layoutProfiles).catch(() => {});
    void agent.refresh('layout', api.layout).catch(() => {});
  }, [enabled, binding]);

  useEffect(() => {
    if (!enabled) return;
    const ids = peers ? peers.split(',') : [];
    let active = true;
    let request = 0;
    const refresh = () => {
      const current = ++request;
      if (!ids.length) { setStatus(new Map()); return; }
      const read = role === 'source' ? windowShare.peers : windowShare.sources;
      void read().then(supported => {
        if (active && current === request) setStatus(new Map(ids.map(id => [id, supported.includes(id) ? 'supported' : 'unsupported'])));
      }).catch(() => { if (active && current === request) setStatus(new Map(ids.map(id => [id, 'unavailable']))); });
    };
    setStatus(new Map(ids.map(id => [id, 'checking'])));
    refresh();
    // A reconnected device can retain the same ID with a new capability set.
    const off = agent.onEvent(event => {
      if (event.type === 'group' || event.type === 'pause') refresh();
    });
    return () => { active = false; off(); };
  }, [enabled, role, peers]);

  useEffect(() => {
    if (!enabled || role !== 'source' || !memberIds) { setGrants([]); return; }
    const refresh = () => {
      const current = ++revision.current;
      void windowShare.access().then(value => {
        if (current === revision.current) setGrants(value ?? []);
      }).catch(() => { if (current === revision.current) setGrants([]); });
    };
    refresh();
    // The same peer ID can rejoin under a new membership and grant scope.
    const off = agent.onEvent(event => { if (event.type === 'group') refresh(); });
    return () => { revision.current++; off(); };
  }, [enabled, role, memberIds, peers, localDeviceId]);

  const setAccess = (row: DisplayAccess) => {
    if (saveInFlight.current || (!row.allowed && reconnecting?.peer === row.peer)) return;
    const current = ++revision.current;
    saveInFlight.current = true;
    setSaving(row.peer);
    void windowShare.setAccess(row.peer, row.scope, !row.allowed).then(next => {
      if (current === revision.current) setGrants(next);
    }).catch(error => {
      toast.danger({ title: tr('无法更改扩展屏请求权限'), description: describe(error) });
      void windowShare.access().then(next => {
        if (current === revision.current) setGrants(next);
      }).catch(() => {});
    }).finally(() => { saveInFlight.current = false; setSaving(null); });
  };

  const start = (id: string, separate = false) => {
    if (!enabled || paused || starting.current || sessions.length || status.get(id) !== 'supported'
        || !candidates.some(device => device.id === id && !device.paused)) return;
    if (needsRecording) { askScreenRecording(recordingRequested); return; }
    starting.current = true;
    setPending(id);
    const open = role === 'viewer' ? windowShare.request : separate ? windowShare.startSeparate : windowShare.start;
    void open(id).catch(error => {
      if (role === 'source' && needsScreenRecording(failure(error))) askScreenRecording(recordingRequested);
      else toast.danger({ title: tr('无法开启扩展屏'), description: describe(error) });
    }).finally(() => { starting.current = false; setPending(null); });
  };
  // Sending a command does not confirm a change. Only subsequent native
  // workspace reports can change the selected option or switch direction.
  const control = (sessionId: string, command: DisplayCommand) => {
    const session = live.get(sessionId);
    if (!enabled || !session?.workspace || session.direction !== role || session.state !== 'ready' || session === reconnecting) return;
    void windowShare.control(sessionId, command).catch(error =>
      toast.danger({ title: tr('操作失败'), description: describe(error) }));
  };
  const stop = (id: string) => {
    const closing = sessions.filter(s => s.peer === id);
    if (source?.peer === id) setStopping(source.id);
    void Promise.all(closing.map(s => windowShare.stop(s.id))).catch(error => {
      if (source?.peer === id) setStopping(current => current === source.id ? null : current);
      toast.danger({ title: tr('无法停止扩展屏'), description: describe(error) });
    });
  };
  const restore = (id: string) => {
    const session = sessions.find(s => s.direction === 'viewer' && s.peer === id && s.state === 'ready');
    if (session && session !== reconnecting) void viewer.restore(session.id).catch(error =>
      toast.danger({ title: tr('无法打开共享窗口'), description: describe(error) }));
  };
  const active = useMemo(() => new Set(sessions.map(s => s.peer)), [sessions]);
  return { role, status, active, start, stop, restore, control, grants, saving, setAccess, pending, needsRecording, paused, reconnecting,
    ...tools, sourceId: source?.id, live: { localDeviceId, sessions } } as const;
}
