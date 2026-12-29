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

const refreshMs = 1000;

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
    latency: session.direction === 'viewer'
      ? { revision, source: 'viewer', input_to_present_us: 25300, uncertainty_us: 0, samples: 17 }
      : { revision, source: 'source', input_to_present_us: fast ? 24800 : 41300, uncertainty_us: 1250, samples: 12 },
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
    {open && <Metrics key={`${props.session.workspace?.transport_epoch ?? 0}:${props.session.geometry.revision}`} id={id} {...props}/>}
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
      // Don't leave a measurement on screen if its replacement stalls in IPC.
      let expired = false;
      timer = window.setTimeout(() => { expired = true; setResult('error'); }, refreshMs);
      try {
        const data = await (viewer ? viewerApi.performance() : windowShare.performance(sessionId));
        if (active && !expired) setResult(data);
      } catch {
        if (active) setResult('error');
      }
      if (active) {
        window.clearTimeout(timer);
        timer = window.setTimeout(poll, refreshMs);
      }
    };
    void poll();
    return () => { active = false; window.clearTimeout(timer); };
  }, [visible, demo, viewer, sessionId]);

  const data = !visible ? null : demo ? fixture(session) : result === 'error' ? null : result;
  const revision = session.geometry.revision;
  const source = data?.encoder?.revision === revision ? data.encoder : null;
  const screen = data?.viewer?.revision === revision ? data.viewer : null;
  const supported = !!session.workspace?.transport_epoch;
  const latency = data?.latency?.revision === revision && data.latency.samples > 0 ? data.latency : null;
  const timing = supported ? tr('从输入到下一帧新画面由 Windows 呈现，不含屏幕发光时间。只统计时间，不记录输入内容。') : '';
  const hint = supported && data && !latency ? `${timing}\n${tr('最近没有可用样本。请在扩展屏上滚动页面，让画面发生变化。')}` : timing;
  const ms = (us: number | null | undefined) => us == null ? null : `${formatFixed(us / 1000, us > 0 && us < 100 ? 3 : 1)} ms`;
  const metric = (label: MessageKey, value?: string | null, help?: string) => <div title={help}>
    <dt aria-description={help}>{tr(label)}</dt><dd>{value ?? (data ? '—' : '…')}</dd>
  </div>;
  return <div className="display-metrics" ref={panel} id={id} role="region" aria-label={tr('扩展屏性能')}>
    {result === 'error' ? <span role="status">{tr('性能数据暂不可用')}</span> : <dl aria-busy={!data}>
      {supported && <>
        {metric('输入到下一帧呈现', latency ? ms(latency.input_to_present_us) : data && tr('暂无样本'), hint)}
        {metric('样本数', latency && `${latency.source === 'viewer' ? 'Windows' : 'Mac'} · ${formatNumber(latency.samples)}`, hint)}
        {metric('时钟误差上限', latency && (latency.source === 'viewer' ? tr('同一时钟')
          : `±${formatNumber(latency.uncertainty_us / 1000, { maximumFractionDigits: 3 })} ms`), hint)}
      </>}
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
