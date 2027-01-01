import type { DoctorFinding, DoctorMetric, DoctorReason } from '../../../../crates/oink-agent/src/doctor/contract';
import { formatNumber, tr, type MessageKey } from '../i18n';

const stages = {
  network: 'doctor|网络', capture: 'doctor|采集', encode: 'doctor|编码', send: '发送', receive: '接收',
  decode: 'doctor|解码', present: 'doctor|显示', input_to_present: 'doctor|从输入到显示',
} as const;
const status = {
  ok: 'doctor|正常', warning: 'doctor|请检查', unknown: '未知', stale: 'doctor|数据已过期',
  insufficient: 'doctor|样本不足', idle: 'doctor|无活动', paused: '已暂停',
} as const;
const suggestions = {
  reconnect: '连接中断过。请确认两台设备保持唤醒，并检查网络切换。',
  loss: '存在丢包。请改用网线或靠近无线接入点。',
  jitter: '延迟波动较大。请暂停占用带宽的任务。',
  high_rtt: '往返延迟较高。请检查是否在同一局域网并优先使用直连。',
  capture_gaps: '采集出现间隔。请检查源设备负载和屏幕录制权限。',
  slow_capture: '采集较慢。请降低源设备负载或扩展屏分辨率。',
  slow_encode: '编码耗时较长。请降低扩展屏分辨率或帧率。',
  low_send: '发送帧率偏低。请检查源设备负载和可用带宽。',
  slow_receive: '接收较慢。请检查接收端网络。',
  queue: '画面在排队。请降低扩展屏帧率。',
  slow_decode: '解码较慢。请降低分辨率并检查接收端负载。',
  slow_present: '画面显示较慢。请检查接收端图形负载和刷新率。',
  dropped: '存在丢帧。请降低扩展屏画质并检查接收端负载。',
  slow_input: '输入反馈较慢。请结合网络和各画面阶段的耗时排查。',
} as const satisfies Record<DoctorReason, MessageKey>;
const metrics = {
  rtt: 'doctor|往返延迟', jitter: 'doctor|抖动', loss: 'doctor|丢包率', reconnects: 'doctor|重连',
  fresh_fps: 'doctor|新画面帧率', capture_gaps: 'doctor|采集间隔', callback: 'doctor|采集回调', encode: 'doctor|编码',
  sent_fps: 'doctor|发送帧率', target_fps: 'doctor|目标帧率', receive: '接收', queue: 'doctor|排队', decode: 'doctor|解码',
  present: 'doctor|显示', presented_fps: 'doctor|显示帧率', dropped: 'doctor|丢帧', receive_to_present: 'doctor|接收到显示',
  input_to_present: 'doctor|从输入到显示', uncertainty: 'doctor|计时误差',
} as const;
const statistic = { max: 'doctor|最高', min: 'doctor|最低', total: 'doctor|总计', latest: 'doctor|最新' } as const;
const units = { ms: ' ms', fps: ' fps', percent: '%', count: '' } as const;

function metricText(metric: DoctorMetric) {
  const value = formatNumber(metric.value, { maximumFractionDigits: 2 });
  return `${tr(metrics[metric.kind])} (${tr(statistic[metric.statistic])}) ${value}${units[metric.unit]}`;
}

export function Findings({ rows, seconds }: { rows: DoctorFinding[]; seconds: number }) {
  return <section>
    <h3>{tr('最近 {0} 秒的测量结果', seconds)}</h3>
    {rows.map(row => <div key={row.stage} className="tool-row">
      <div className="tool-column">
        <div className="tool-between">
          <strong>{tr(stages[row.stage])}</strong>
          <span className={row.status === 'warning' ? 'tool-warn' : ''}>{tr(status[row.status])}</span>
        </div>
        {row.reasons.map(reason => <p key={reason} className="tool-warn">{tr(suggestions[reason])}</p>)}
        {row.metrics.length > 0 && <div className="tool-stats">{row.metrics.map(metric => <span key={`${metric.kind}:${metric.statistic}`}>{metricText(metric)}</span>)}</div>}
        {row.samples > 0 && <p>{tr('样本数：{0}', row.samples)}{row.age_ms !== null && ` · ${tr('最近样本：{0} 秒前', formatNumber(row.age_ms / 1000, { maximumFractionDigits: 1 }))}`}</p>}
      </div>
    </div>)}
    {rows.length > 1 && <p>{tr('最高和最低值来自各采样区间。没有观测值时不推算性能。')}</p>}
  </section>;
}
