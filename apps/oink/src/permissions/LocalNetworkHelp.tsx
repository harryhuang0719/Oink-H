import { useEffect, useRef, useState } from 'react';
import { Button } from 'oink-ui';
import { api } from '../api/client';
import { tr } from '../i18n';
import type { PermState } from '../settings/SettingsPage';
import './localNetworkHelp.css';

interface Props {
  state: PermState;
  retry?: () => Promise<unknown>;
  openSettings?: () => Promise<unknown>;
}

/** The paired list owns visibility: an RPC receipt never means a peer is online. */
export function LocalNetworkHelp({ state, retry = () => api.requestPermission('local_network'),
  openSettings = () => api.openPermissionSettings('local_network') }: Props) {
  const [phase, setPhase] = useState<'idle' | 'checking' | 'offline' | 'error'>('idle');
  const active = useRef(false);
  const denied = state === 'denied';
  const uncertain = state === 'not_granted' || state === 'not_determined';
  useEffect(() => {
    if (phase !== 'checking' || denied) return;
    const timer = window.setTimeout(() => setPhase('offline'), 8000);
    return () => window.clearTimeout(timer);
  }, [phase, denied]);
  if (!denied && !uncertain && state !== 'granted') return null;
  async function run() {
    if (active.current || phase === 'checking') return;
    active.current = true;
    setPhase('checking');
    try {
      if (denied) { await openSettings(); setPhase('idle'); }
      else await retry();
    } catch { setPhase('error'); }
    finally { active.current = false; }
  }
  return <div className="lan-help">
    {denied && <strong>{tr('允许 Oink-H 访问本地网络')}</strong>}
    <div role="status">
      {denied ? tr('在「隐私与安全性 → 本地网络」中打开 Oink-H。授权后会自动重连，不用重新配对。')
        : uncertain ? tr('本地网络访问尚未确认。请检查两台设备是否在同一局域网，如有系统提示请选择「允许」。')
        : phase === 'checking' ? tr('正在检查连接…')
        : phase === 'offline' ? tr('仍未连接。请检查对端是否已唤醒并正在运行 Oink-H。') : null}
    </div>
    {phase === 'error' && <span role="alert">{denied ? tr('请手动打开「系统设置 → 隐私与安全性 → 本地网络」。') : tr('无法检查连接，请重试。')}</span>}
    <Button size="sm" variant={denied ? 'accent' : 'ghost'} loading={phase === 'checking'} onClick={run}>
      {denied ? tr('打开设置') : tr('重试连接')}
    </Button>
  </div>;
}
