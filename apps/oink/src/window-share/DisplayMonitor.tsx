import { useEffect, useId, useRef, useState } from 'react';
import { formatFixed, formatNumber, tr, type MessageKey } from '../i18n';
import { useVisible } from '../window/useVisible';
import { viewer as viewerApi, windowShare } from './api';
import type { DisplayPace, DisplayPerformance, WindowSession } from './types';
import './display-monitor.css';

interface MonitorProps {
  session: WindowSession;
  /** Only the dedicated viewer window uses generation-bound shell IPC. */
  viewer?: boolean;
  preview?: boolean;
}

const pacing: Record<DisplayPace, MessageKey> = {
  steady: '帧率稳定', idle: '画面静止', network: '网络受限', viewer: '显示端受限', encoder: '编码受限',
};

function fixture(session: WindowSession): DisplayPerformance {
  const revision = session.geometry.revision;
  const fast = session.workspace?.resolution === 'follow' || session.workspace?.resolution === 'fixed_1800p';
  return {
    encoder: { revision, sent_fps_x10: fast ? 594 : 299, target_fps: fast ? 60 : 30,
      encode_us: fast ? 6300 : 3600, bitrate_kbps: fast ? 32460 : 12180, reason: 'steady' },
    viewer: { revision, presented_fps_x10: fast ? 589 : 298, decode_us: fast ? 4200 : 2400,
      present_us: 1100, receive_to_present_us: fast ? 13600 : 9500, dropped: 0, overloaded: false },
    rtt_ms: 2,
  };
}

export function DisplayMonitor(props: MonitorProps) {
  const { session } = props;
  if (!session.display || session.state !== 'ready' || !session.workspace?.enhanced || !session.workspace.visible) return null;
  return <Disclosure key={session.id} {...props}/>;
}

function Disclosure(props: MonitorProps) {
  const [open, setOpen] = useState(false);
  const id = useId();
  const label = tr('扩展屏性能');
  return <>
    <button type="button" className="display-monitor ok-focusable" aria-label={label} title={label}
      aria-expanded={open} aria-controls={open ? id : undefined} onClick={() => setOpen(!open)}
      onKeyDown={event => { if (open && event.key === 'Escape') { event.stopPropagation(); setOpen(false); } }}>
      <svg viewBox="0 0 16 16" aria-hidden><path d="M1 8h3l2-5 4 10 2-5h3"/></svg>
      {!props.viewer && <span>{label}</span>}
    </button>
    {open && <Metrics key={props.session.geometry.revision} id={id} {...props}/>}
  </>;
}

// Keep the disclosure open through a geometry change (opening the native toolbar
// can itself resize a Follow session), but discard every sample from the old size.
function Metrics({ session, viewer, preview, id }: MonitorProps & { id: string }) {
  const panel = useRef<HTMLDivElement>(null);
  const visible = useVisible(panel);
  const [result, setResult] = useState<DisplayPerformance | 'error' | null>(null);
  const sessionId = session.id;
  const demo = import.meta.env.DEV && preview;
  useEffect(() => {
    if (!visible || demo) { setResult(null); return; }
    let active = true;
    let timer: number | undefined;
    const poll = async () => {
      try {
        const data = await (viewer ? viewerApi.performance() : windowShare.performance(sessionId));
        if (active) setResult(data);
      } catch {
        if (active) setResult('error');
      }
      if (active) timer = window.setTimeout(poll, 1000);
    };
    void poll();
    return () => { active = false; window.clearTimeout(timer); };
  }, [visible, demo, viewer, sessionId]);

  const data = demo ? fixture(session) : result === 'error' ? null : result;
  const revision = session.geometry.revision;
  const source = data?.encoder?.revision === revision ? data.encoder : null;
  const screen = data?.viewer?.revision === revision ? data.viewer : null;
  const ms = (us: number | null | undefined) => us == null ? null : `${formatFixed(us / 1000, us > 0 && us < 100 ? 3 : 1)} ms`;
  const metric = (label: MessageKey, value?: string | null) => <div>
    <dt>{tr(label)}</dt><dd>{value ?? (data ? '—' : '…')}</dd>
  </div>;
  return <div className="display-metrics" ref={panel} id={id} role="region" aria-label={tr('扩展屏性能')}>
    {result === 'error' ? <span role="status">{tr('性能数据暂不可用')}</span> : <dl aria-busy={!data}>
      {metric('显示帧率', screen && `${formatFixed(screen.presented_fps_x10 / 10, 1)} fps`)}
      {metric('发送帧率 / 上限', source && `${formatFixed(source.sent_fps_x10 / 10, 1)} / ${formatNumber(source.target_fps)} fps`)}
      {metric('实际码率', source && `${formatFixed(source.bitrate_kbps / 1000, source.bitrate_kbps < 100 ? 3 : 2)} Mbps`)}
      {metric('平均编码', ms(source?.encode_us))}
      {metric('平均解码', ms(screen?.decode_us))}
      {metric('平均呈现', ms(screen?.present_us))}
      {metric('首包到呈现（平均）', ms(screen?.receive_to_present_us))}
      {metric('往返延迟', data?.rtt_ms == null ? null : `${formatNumber(data.rtt_ms)} ms`)}
      {metric('帧率调节', source && tr(pacing[source.reason]))}
    </dl>}
  </div>;
}
