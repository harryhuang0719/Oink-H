import { useLayoutEffect, useState } from 'react';
import { Button } from 'oink-ui';
import type { DoctorAction, DoctorMode, DoctorSnapshot } from '../../../../crates/oink-agent/src/doctor/contract';
import type { Device } from '../devices/types';
import { tr } from '../i18n';
import { peerLabel, Transfer } from './Drop';
import { Findings } from './Findings';
import { finished, type DropControls } from './dropActions';
import type { ToolsApi } from './requests';

const permissionNames = {
  accessibility: '辅助功能', input_monitoring: '输入监控', local_network: '本地网络', audio_capture: 'doctor|音频捕获',
  microphone: '麦克风', screen_recording: '屏幕录制', firewall: 'doctor|防火墙', system_service: 'doctor|系统服务',
} as const;
const permissionState = {
  Granted: 'doctor|已授权', Denied: 'doctor|已拒绝', NotDetermined: 'doctor|尚未询问', NotApplicable: 'doctor|无需授权', NotGranted: 'doctor|未授权',
} as const;
const fileProvider = {
  unsupported: 'doctor|不支持', checking: 'doctor|正在检查', unregistered: 'doctor|未注册', not_enabled: 'doctor|未启用',
  available: 'doctor|可用', disconnected: 'doctor|已断开', error: '不可用',
} as const;
const login = { enabled: 'doctor|已启用', disabled: 'doctor|未启用', requires_approval: '需要授权', unavailable: '不可用' } as const;
const sharing = { not_sharing: 'doctor|未共享', establishing: 'doctor|正在连接', active: 'doctor|正在共享' } as const;
const mode = { shared: '共享', local: 'doctor|仅本机', disabled: 'doctor|已禁用' } as const;

function Health({ data }: { data: DoctorSnapshot }) {
  const yesNo = (value: boolean | null) => value === null ? tr('未知') : value ? tr('doctor|可用') : tr('不可用');
  const input = (value: DoctorMode) => value ? tr(mode[value]) : tr('未知');
  const missing = data.permissions.some(item => item.required && item.state !== 'Granted' && item.state !== 'NotApplicable');
  return <>
    <section>
      <h3>{tr('doctor|设备状态')}</h3>
      {data.emergency && <p className="tool-warn">{tr('紧急停止已触发。确认安全后在本机恢复共享。')}</p>}
      {data.paused && <p className="tool-warn">{tr('共享已暂停')}</p>}
      {data.settling && <p>{tr('共享状态正在切换，请稍后重新检查。')}</p>}
      {data.secure_input && <p className="tool-warn">{tr('安全输入已开启。请退出密码输入框后重试。')}</p>}
      {data.alerts > 0 && <p className="tool-warn">{tr('当前提醒：{0}。请查看设备列表。', data.alerts)}</p>}
      <dl>
        <dt>{tr('本机')}</dt><dd>{data.local_version}</dd>
        <dt>{tr('doctor|输入采集')}</dt><dd>{yesNo(data.capture_active)}</dd>
        <dt>{tr('doctor|本机鼠标和键盘')}</dt><dd>{input(data.local_mouse)} / {input(data.local_keyboard)}</dd>
        <dt>{tr('doctor|显示共享')}</dt><dd>{tr(sharing[data.sharing])}</dd>
        <dt>{tr('文件提供服务')}</dt><dd>{tr(fileProvider[data.file_provider])}</dd>
        <dt>{tr('doctor|登录时启动')}</dt><dd>{data.login ? tr(login[data.login]) : tr('未知')}</dd>
      </dl>
    </section>
    <section><h3>{tr('权限')}</h3>
      {missing && <p className="tool-warn" role="alert">{tr('请在系统设置中允许下列必需权限，再重新检查。')}</p>}
      {!data.permissions.length ? <p>{tr('尚无权限信息。')}</p> : <dl>{data.permissions.map(item => <div key={item.kind}>
        <dt>{tr(permissionNames[item.kind])}</dt>
        <dd className={item.required && !['Granted', 'NotApplicable'].includes(item.state) ? 'tool-warn' : ''}>
          {tr(permissionState[item.state])}{item.required && item.state !== 'NotApplicable' && ` · ${tr('doctor|必需')}`}
        </dd>
      </div>)}</dl>}
    </section>
    {data.peer && <section><h3>{tr('doctor|对端连接')}</h3>
      {!data.online && <p className="tool-warn">{tr('对方已离线。请确认对方已唤醒并运行 Oink-H。')}</p>}
      {data.peer_paused && <p className="tool-warn">{tr('对方已暂停共享。')}</p>}
      <dl>
        <dt>{tr('doctor|对端版本')}</dt><dd>{data.peer_version ?? tr('未知')}</dd>
        <dt>{tr('doctor|连接方式')}</dt><dd>{!data.online ? tr('离线') : data.path === 'direct' ? tr('直连') : data.path === 'relay' ? tr('doctor|中继') : tr('未知')}</dd>
        <dt>{tr('doctor|直连复查')}</dt><dd>{yesNo(data.direct_recheck)}</dd>
        <dt>{tr('doctor|文件通道')}</dt><dd>{yesNo(data.bulk_available)}</dd>
        <dt>Oink Drop</dt><dd>{yesNo(data.direct_drop)}</dd>
        <dt>{tr('doctor|对端鼠标和键盘')}</dt><dd>{input(data.peer_mouse)} / {input(data.peer_keyboard)}</dd>
      </dl>
    </section>}
  </>;
}

export function Doctor({ api, drop, devices, paused }: { api: ToolsApi; drop: DropControls; devices: Device[]; paused: boolean }) {
  const [action, setAction] = useState<DoctorAction>({ kind: 'check' });
  const [data, setData] = useState<DoctorSnapshot | null>(null);
  const [failed, setFailed] = useState(false);
  const peer = action.peer ?? '';
  const peers = drop.value?.peers ?? [];
  const target = peers.find(item => item.device === peer);
  const others = devices.filter(item => item.group !== 'self' && !peers.some(option => option.device === item.id));
  const removed = peer && !target && !others.some(item => item.id === peer);
  useLayoutEffect(() => {
    let live = true;
    setData(null);
    setFailed(false);
    void api.doctor(action).then(snapshot => {
      if (!live || document.hidden) return;
      if (!snapshot || snapshot.peer !== (action.peer ?? null) || !snapshot.network || !Array.isArray(snapshot.permissions)) setFailed(true);
      else setData(snapshot);
    }, () => { if (live) setFailed(true); });
    return () => { live = false; };
  }, [api, action]);

  const analyze = (kind: DoctorAction['kind'], chosen = peer) => {
    setAction(chosen ? { kind, peer: chosen } : { kind });
    drop.refresh(true);
  };
  const busy = !failed && !data;
  const blocked = paused || data?.paused || data?.emergency || data?.settling || data?.peer_paused;
  const probes = !blocked && drop.value?.active ? drop.value.entries.filter(row => row.probe && row.peer === peer) : [];
  const permitted = drop.value?.can_send && drop.value.can_receive;
  const test = !!peer && !blocked && !!target?.online && target.supported && permitted && data?.online &&
    data.peer === peer && data.direct_drop === true && !drop.pending && !probes.some(row => !finished(row));
  return <>
    <div className="tool-actions">
      <select className="tool-select" aria-label={tr('诊断设备')} value={peer} disabled={!!drop.pending}
        onChange={event => analyze(action.kind, event.target.value)}>
        <option value="">{tr('仅检查本机')}</option>
        {removed && <option value={peer} disabled>{tr('未知设备')}</option>}
        {peers.map(option => <option value={option.device} key={option.device}>{peerLabel(option)}</option>)}
        {others.map(item => <option value={item.id} key={item.id}>{peerLabel({ device: item.id, name: item.name })}</option>)}
      </select>
      <Button size="sm" aria-pressed={action.kind === 'check'} disabled={busy} onClick={() => analyze('check')}>{tr('健康检查')}</Button>
      <Button size="sm" aria-pressed={action.kind === 'recent'} disabled={busy} onClick={() => analyze('recent')}>{tr('分析最近 30 秒')}</Button>
    </div>
    <div className="tool-scroll doctor ok-scroll ok-focusable" key={`${peer}:${action.kind}`} tabIndex={0} role="region" aria-label={tr('诊断结果')}>
      {failed ? <p className="tool-error" role="alert">{tr('无法读取状态。请重试，或更新本机的 Oink-H。')}</p> : !data ? <p role="status">{tr('正在读取…')}</p> : <>
        <section>
          <div className="tool-between"><h3>Oink Drop</h3>
            <Button size="sm" disabled={!test} loading={drop.pending === 'probe'} onClick={event => {
              if (event.detail <= 1 && test) drop.send({ kind: 'probe', peer });
            }}>{tr('双向文件自检')}</Button>
          </div>
          {drop.error && <p className="tool-error" role="alert">{tr(drop.error)}</p>}
          <p>{!peer ? tr('选择对端设备以检查连接或进行双向文件自检。') : blocked || !permitted
            ? tr('请恢复共享，并检查双方发送和接收文件的权限。') : !data.online || !target?.online
            ? tr('自检需要两台设备都在线并启用 Oink Drop。') : !target.supported || data.direct_drop !== true
            ? tr('双方尚未协商 Oink Drop。请更新两端并重新连接。') : tr('双方各发送一个生成的测试文件和嵌套文件夹，不读取你的文件或剪贴板。')}</p>
          {probes.map(row => <Transfer key={row.id} row={row} drop={drop}/>)}
        </section>
        {action.kind === 'check' && <Health data={data}/>}
        <Findings rows={data.recent ? [data.network, ...data.recent] : [data.network]} seconds={data.window_seconds}/>
      </>}
    </div>
  </>;
}
