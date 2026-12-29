import { useEffect, useId, useRef, useState } from 'react';
import { formatFixed, formatNumber, tr, type MessageKey } from '../i18n';
import { useVisible } from '../window/useVisible';
import { viewer as viewerApi, windowShare } from './api';
import type { DisplayPace, DisplayPerformance, TimingDiagnostics, TimingStage, WindowSession } from './types';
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

const guidance: Record<TimingStage, MessageKey> = {
  waiting_input: '还没检测到输入。请在扩展屏上滚动页面。',
  outside_display: '输入在扩展屏外。请移入扩展屏再滚动。',
  waiting_delivery: '尚未确认输入送达 Mac。请检查连接后再滚动。',
  waiting_capture: 'Mac 尚未匹配到输入后的新帧。请在扩展屏上滚动页面。',
  waiting_presentation: '尚未确认 Windows 呈现对应帧。请检查扩展屏是否在更新。',
  clock_uncertain: '两台设备的时钟偏差难以估算。请等网络稳定后再滚动。',
  unmatched: '输入和显示的帧未匹配。请在扩展屏上再滚动几次。',
  measuring: '正在匹配输入和画面，请稍候。',
  waiting_peer: '另一台设备尚未提供计时数据。请检查连接和两端版本。',
  waiting_anchor: '正在等待新尺寸的首帧。画面更新后请再滚动。',
};

function fixture(session: WindowSession): DisplayPerformance {
  const mode = new URLSearchParams(location.search).get('timing');
  const stage = mode && Object.hasOwn(guidance, mode) ? mode as TimingStage : 'measuring';
  const measured = !mode || mode === 'measuring' || mode === 'v091' || mode === 'stale';
  const revision = session.geometry.revision;
  const sampleRevision = mode === 'stale' ? revision - 1 : revision;
  const windows = stage === 'waiting_delivery' || (session.direction === 'viewer' && stage !== 'clock_uncertain');
  const idle = stage === 'waiting_input' || stage === 'outside_display' || stage === 'waiting_anchor';
  const inputs = idle ? 0 : 24;
  const captured = stage === 'waiting_capture' || stage === 'waiting_anchor' ? 0 : 72;
  const missingMac = stage === 'waiting_peer' && session.direction === 'viewer';
  const missingWindows = stage === 'waiting_peer' && session.direction === 'source';
  const samples = windows ? 17 : 12;
  const fast = session.workspace?.resolution === 'follow' || session.workspace?.resolution === 'fixed_1800p';
  return {
    encoder: { revision, sent_fps_x10: fast ? 594 : 299, target_fps: fast ? 60 : 30,
      encode_us: fast ? 6300 : 3600, bitrate_kbps: fast ? 32460 : 12180, reason: 'steady' },
    viewer: { revision, presented_fps_x10: fast ? 589 : 298, decode_us: fast ? 4200 : 2400,
      present_us: 1100, receive_to_present_us: fast ? 13600 : 9500, dropped: 0, overloaded: false },
    rtt_ms: 2,
    latency: !measured ? null : windows
      ? { revision: sampleRevision, source: 'viewer', input_to_present_us: 25300, uncertainty_us: 0, samples }
      : { revision: sampleRevision, source: 'source', input_to_present_us: fast ? 24800 : 41300, uncertainty_us: 1250, samples },
    timing: mode === 'v091' ? null : {
      revision: sampleRevision, stage,
      mac_inputs: missingMac ? null : windows ? 0 : inputs,
      windows_inputs: missingWindows ? null : windows ? inputs : 0,
      delivered_inputs: missingMac ? null : windows && stage !== 'waiting_delivery' ? inputs : 0,
      fresh_frames: missingMac ? null : captured,
      presented_frames: missingWindows ? null : stage === 'waiting_presentation' ? 0 : captured,
      matched_samples: missingWindows ? null : measured ? samples : 0,
    },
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
    {open && <Metrics id={id} {...props}/>}
  </>;
}

function ms(us: number | null | undefined) {
  return us == null ? null : `${formatFixed(us / 1000, us > 0 && us < 100 ? 3 : 1)} ms`;
}

function metric(label: MessageKey, value: string | null) {
  return <div><dt>{tr(label)}</dt><dd>{value ?? '—'}</dd></div>;
}

function TimingDetails({ timing }: { timing: TimingDiagnostics | null }) {
  const count = (value: number | null) => value == null ? null : formatNumber(value);
  return <details className="display-timing__details" onKeyDown={event => {
    if (event.key === 'Escape' && event.currentTarget.open) {
      event.stopPropagation();
      event.currentTarget.open = false;
    }
  }}>
    <summary>{tr('测量详情')}</summary>
    {timing && <>
      <p>{tr('近期计数，横线表示数据不可用。')}</p>
      <dl>
        {metric('Mac 输入', count(timing.mac_inputs))}
        {metric('Windows 输入', count(timing.windows_inputs))}
        {metric('Mac 已注入的 Windows 输入', count(timing.delivered_inputs))}
        {metric('Mac 捕获的新帧', count(timing.fresh_frames))}
        {metric('Windows 呈现帧', count(timing.presented_frames))}
        {metric('匹配的样本', count(timing.matched_samples))}
      </dl>
    </>}
    <p>{tr('从输入到下一帧新画面由 Windows 呈现，不含屏幕发光时间。只统计时间，不记录输入内容。')}</p>
  </details>;
}

type Reading = { generation: string; value: DisplayPerformance | 'error' };
function Metrics({ session, viewer, preview, id }: MonitorProps & { id: string }) {
  const panel = useRef<HTMLDivElement>(null);
  const visible = useVisible(panel);
  // The native toolbar can resize a Follow session. Keep the details and focus
  // in place, but never paint a response from the previous size or connection.
  const [reading, setReading] = useState<Reading | null>(null);
  const sessionId = session.id;
  const revision = session.geometry.revision;
  const generation = `${session.workspace?.transport_epoch ?? 0}:${revision}`;
  const demo = import.meta.env.DEV && preview;
  useEffect(() => {
    if (!visible || demo) { setReading(null); return; }
    let active = true;
    let timer: number | undefined;
    const poll = async () => {
      // Don't leave a measurement on screen if its replacement stalls in IPC.
      let expired = false;
      timer = window.setTimeout(() => { expired = true; setReading({ generation, value: 'error' }); }, refreshMs);
      try {
        const data = await (viewer ? viewerApi.performance() : windowShare.performance(sessionId));
        if (active && !expired) setReading({ generation, value: data });
      } catch {
        if (active && !expired) setReading({ generation, value: 'error' });
      }
      if (active) {
        window.clearTimeout(timer);
        timer = window.setTimeout(poll, refreshMs);
      }
    };
    void poll();
    return () => { active = false; window.clearTimeout(timer); };
  }, [visible, demo, viewer, sessionId, generation]);

  const result = !visible ? null : demo ? fixture(session) : reading?.generation === generation ? reading.value : null;
  const data = result === 'error' ? null : result;
  const source = data?.encoder?.revision === revision ? data.encoder : null;
  const screen = data?.viewer?.revision === revision ? data.viewer : null;
  const supported = !!session.workspace?.transport_epoch;
  const latency = data?.latency?.revision === revision && data.latency.samples > 0 ? data.latency : null;
  const timing = data?.timing?.revision === revision ? data.timing : null;
  const stale = !timing && (data?.timing != null || (data?.latency != null && data.latency.revision !== revision));
  const hint: MessageKey = result === 'error' ? '性能数据暂不可用'
    : !data ? '正在读取性能数据…'
    : stale ? '画面尺寸已变，正在等待新数据。'
    : timing ? guidance[timing.stage] : '请在扩展屏上滚动页面，让画面发生变化。';
  return <div className="display-metrics" ref={panel} id={id} role="region" aria-label={tr('扩展屏性能')}
    data-follow={session.workspace?.resolution === 'follow' || undefined} aria-busy={result === null}>
    {supported ? <div className="display-timing">
      <div className="display-timing__reading">
        <dl>{metric('输入到下一帧呈现（平均）', latency ? ms(latency.input_to_present_us) : data ? tr('暂无样本') : null)}</dl>
        {latency ? <dl>
          {metric('输入来源 / 样本数', `${latency.source === 'viewer' ? 'Windows' : 'Mac'} · ${formatNumber(latency.samples)}`)}
          {metric('时钟估计误差', latency.source === 'viewer' ? tr('同一时钟')
            : `±${formatNumber(latency.uncertainty_us / 1000, { maximumFractionDigits: 3 })} ms`)}
        </dl> : <p role="status">{tr(hint)}</p>}
      </div>
      <TimingDetails timing={timing}/>
    </div> : !data && <p role="status">{tr(hint)}</p>}
    <dl>
      {metric('显示帧率', screen && `${formatFixed(screen.presented_fps_x10 / 10, 1)} fps`)}
      {metric('发送帧率 / 上限', source && `${formatFixed(source.sent_fps_x10 / 10, 1)} / ${formatNumber(source.target_fps)} fps`)}
      {metric('实际码率', source && `${formatFixed(source.bitrate_kbps / 1000, source.bitrate_kbps < 100 ? 3 : 2)} Mbps`)}
      {metric('平均编码', ms(source?.encode_us))}
      {metric('平均解码', ms(screen?.decode_us))}
      {metric('平均呈现', ms(screen?.present_us))}
      {metric('首包到呈现（平均）', ms(screen?.receive_to_present_us))}
      {metric('往返延迟', data?.rtt_ms == null ? null : `${formatNumber(data.rtt_ms)} ms`)}
      {metric('帧率调节', source && tr(pacing[source.reason]))}
    </dl>
  </div>;
}
