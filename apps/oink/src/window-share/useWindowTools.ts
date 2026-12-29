import { useLayoutEffect, useMemo, useRef, useState } from 'react';
import { toast } from 'oink-ui';
import { ApiFailure } from '../api/client';
import type { Device } from '../devices/types';
import { problemText, tr } from '../i18n';
import { windowShare } from './api';
import { shareErrorText } from './errors';
import type { WindowSceneAction, WindowSceneReport, WindowSession, WindowTile } from './types';

export type WindowToolApi = Pick<typeof windowShare, 'moveActive' | 'snapActive' | 'scenes'>;
export interface WindowTools {
  moving: boolean;
  moveActive(sessionId: string): void;
  snapActive(sessionId: string, tile: WindowTile): void;
  scenes(sessionId: string, action: WindowSceneAction): Promise<WindowSceneReport | string | null>;
}

/** No retained display key or old single-window session can authorize local work. */
export function usableSource(session: WindowSession, peer: Device | undefined) {
  return session.display && session.direction === 'source' && session.state === 'ready' && session.workspace?.visible
    && session.geometry.rtp_timestamp != null && !session.error
    && !!session.source_display_key?.trim() && peer?.id === session.peer && peer.os === 'win'
    && peer.group === 'online' && !peer.paused;
}

export function sourceGeneration(session: WindowSession) {
  return `${session.id}:${session.peer}:${session.source_display_key}:${session.workspace?.transport_epoch ?? 0}:${session.geometry.revision}`;
}

function failure(error: unknown) {
  if (error instanceof ApiFailure && error.detail) {
    const message = shareErrorText(error.detail);
    if (message !== error.detail) return message;
  }
  if (error instanceof ApiFailure && error.code === 'invalid_state') return tr('设备状态已变化，请重试');
  return problemText(error instanceof ApiFailure ? error.problem.code : 'unavailable');
}

/** Share one synchronous lock between the menu, card and scene editor. Never queue
 * a front-window action: even the same ID can reconnect or hide and reappear. */
export function useWindowTools(source: WindowSession | undefined, api: WindowToolApi = windowShare): WindowTools {
  const generation = source && sourceGeneration(source);
  const lease = useMemo(() => generation ? { generation } : null, [generation]);
  const active = useRef(lease);
  const pending = useRef<typeof lease>(null);
  const [busy, setBusy] = useState<typeof lease>(null);
  useLayoutEffect(() => {
    active.current = lease;
    return () => { active.current = null; };
  }, [lease]);

  async function run<T>(id: string, request: () => Promise<T>) {
    if (!lease || active.current !== lease || pending.current === lease || source?.id !== id || document.hidden) return null;
    pending.current = lease;
    setBusy(lease);
    try {
      const result = await request();
      return active.current === lease ? result : null;
    } catch (error) {
      return active.current === lease ? failure(error) : null;
    } finally {
      if (pending.current === lease) pending.current = null;
      if (active.current === lease) setBusy(null);
    }
  }

  async function move(id: string, tile?: WindowTile) {
    const result = tile ? await run(id, () => api.snapActive(id, tile)) : await run(id, () => api.moveActive(id));
    if (result === null || active.current !== lease || document.hidden) return;
    if (typeof result === 'object') {
      toast.success({ title: tr('窗口已排列到扩展屏'), description: result.adjusted ? tr('应用限制了窗口大小，已调整。') : undefined });
    } else if (result === 'sent' || result === 'returned') {
      toast.success({
        title: result === 'sent' ? tr('窗口已移到扩展屏') : tr('窗口已移回 Mac'),
        description: result === 'sent' ? tr('下次从这台 Mac 开启扩展屏时，只恢复仍打开且位置未变的窗口。') : undefined,
      });
    } else {
      const title = tr('无法移动窗口');
      toast.danger({ title, description: result === title ? undefined : result });
    }
  }
  return {
    moving: !!lease && busy === lease,
    moveActive: id => void move(id),
    snapActive: (id, tile) => void move(id, tile),
    scenes: (id, action) => run(id, () => api.scenes(id, action)),
  };
}
