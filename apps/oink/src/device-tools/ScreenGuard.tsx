import { useState } from 'react';
import { Button, Icon } from 'oink-ui';
import type { GuardAction, GuardScreen, GuardSnapshot } from '../../../../crates/oink-agent/src/screen_guard/contract';
import { formatNumber, tr, type MessageKey } from '../i18n';
import type { ToolsApi } from './requests';
import type { Listing } from './useListing';

const problems = {
  paused: '共享已暂停。恢复共享后再检查屏幕。',
  unavailable: '无法读取屏幕。请检查连接并刷新。',
  storage: '无法访问本机保存的布局。请检查磁盘空间和写入权限。',
  invalid_snapshot: '保存的布局不可用。请核对当前布局后重新保存。',
  permission: '没有更改显示器的权限。请在系统设置中检查权限。',
  unsupported: '系统无法还原此布局。请在系统显示设置中调整；Mac 旋转屏幕需使用 BetterDisplay。',
  hardware: '连接的实体屏幕不同。请接回原屏幕后再还原。',
  stale: '屏幕布局已再次变化。请刷新并重新核对。',
  failed: '未能还原布局。请在系统显示设置中核对当前排列。',
  rollback_failed: '还原和回滚均失败。请立即在系统显示设置中检查各屏幕。',
} as const satisfies Record<NonNullable<GuardSnapshot['problem']>, MessageKey>;
const driftText = {
  changed: '本机屏幕布局已变化',
  during_extension: '使用扩展屏时，实体屏幕布局发生了变化。',
  hardware: '连接的实体屏幕不同。请接回原屏幕后再还原。',
  none: '实体屏幕与保存的布局一致。',
} as const;
const labels = { save: '保存当前布局', keep: '保留此更改', restore: '还原保存的布局' } as const;
type Edit = Exclude<GuardAction, { kind: 'list' }>;

function ScreenFacts({ item, other }: { item?: GuardScreen; other?: GuardScreen }) {
  if (!item) return <td className="tool-warn">{tr('未连接')}</td>;
  const position = other && (item.x !== other.x || item.y !== other.y);
  const mode = other && (item.width !== other.width || item.height !== other.height || item.pixel_width !== other.pixel_width || item.pixel_height !== other.pixel_height);
  return <td>
    <div data-diff={position || undefined}>{tr('位置：{0}, {1}', item.x, item.y)}</div>
    <div data-diff={mode || undefined}>{item.width} × {item.height}
      {(item.width !== item.pixel_width || item.height !== item.pixel_height) && <div>{item.pixel_width} × {item.pixel_height} px</div>}
    </div>
    <span data-diff={other && other.rotation !== item.rotation || undefined}>{item.rotation}°</span>
    {item.refresh_millihz > 0 && <span data-diff={other && other.refresh_millihz !== item.refresh_millihz || undefined}> · {formatNumber(item.refresh_millihz / 1000)} Hz</span>}
    {item.primary && <div data-diff={other && !other.primary || undefined}>{tr('tools|主屏幕')}</div>}
  </td>;
}

function Comparison({ value }: { value: GuardSnapshot }) {
  const ids = new Set([...value.current, ...value.saved].map(item => item.id));
  return <table className="guard-table" aria-label={tr('本机实体屏幕布局')}>
    <thead><tr><th>{tr('屏幕')}</th><th>{tr('tools|当前布局')}</th>{value.source && <th>{value.source === 'before_extension' ? tr('启动扩展屏前') : tr('已保存的布局')}</th>}</tr></thead>
    <tbody>{Array.from(ids, id => {
      const current = value.current.find(item => item.id === id);
      const saved = value.saved.find(item => item.id === id);
      return <tr key={id}><th scope="row"><bdi>{current?.name || saved?.name || tr('屏幕')}</bdi></th>
        <ScreenFacts item={current} other={saved}/>{value.source && <ScreenFacts item={saved} other={current}/>}
      </tr>;
    })}</tbody>
  </table>;
}

export function ScreenGuard({ guard, api, paused }: { guard: Listing<GuardSnapshot>; api: ToolsApi; paused: boolean }) {
  const { value, error, pending } = guard;
  const [review, setReview] = useState<Edit | null>(null);
  const [receipt, setReceipt] = useState<MessageKey | null>(null);
  const stale = !!review && review.revision !== value?.revision;
  const problem = value?.problem ?? (paused ? 'paused' : null);
  const check = (kind: Edit['kind']) => {
    if (!value || paused || !value[`can_${kind}`] || !value.revision || pending) return;
    setReceipt(null);
    const action = { kind, revision: value.revision };
    if (kind !== 'save' && (review?.kind !== kind || stale)) { setReview(action); return; }
    setReview(null);
    guard.change(kind, async (current, changed) => {
      const latest = await api.guard({ kind: 'list' });
      if (!current()) return null;
      if (changed() || latest.revision !== action.revision || !latest[`can_${kind}`]) { setReceipt(problems.stale); return latest; }
      const result = await api.guard(action);
      if (current()) setReceipt(result.problem ? problems[result.problem] : kind === 'restore' ? '已还原本机实体屏幕布局。' : '已保存本机实体屏幕布局。');
      return result;
    }, () => '无法确认布局操作结果。请刷新后核对。');
  };
  return <>
    <div className="tool-between">
      <span className={value?.drift !== 'none' ? 'tool-warn' : ''} role="status">{value ? value.source
        ? tr(driftText[value.drift]) : tr('请先保存本机的实体屏幕布局。') : !error && tr('正在读取…')}</span>
      <Button variant="ghost" size="sm" disabled={!!pending} onClick={() => { setReview(null); setReceipt(null); guard.refresh(true); }}>
        <Icon name="refresh"/>{error ? tr('重试') : tr('刷新')}</Button>
    </div>
    {error && <p className="tool-error" role="alert">{tr(error)}</p>}
    {value && <div className="tool-scroll ok-scroll ok-focusable" tabIndex={0} role="region" aria-label={tr('本机实体屏幕布局')}>
      {problem && !(problem === 'hardware' && value.drift === 'hardware') && <p role="alert" className="tool-error">{tr(problems[problem])}</p>}
      {value.source === 'before_extension' && <p>{tr('对照布局来自启动扩展屏前的自动快照，尚未经你确认。')}</p>}
      {(value.current.length > 0 || value.saved.length > 0) && <Comparison value={value}/>}
    </div>}
    {stale && <p className="tool-warn" role="alert">{tr(problems.stale)}</p>}
    {receipt && !problem && <p role="status">{tr(receipt)}</p>}
    {value && !paused && (review && !stale ? <div className="tool-column">
      <p role="alert" className="tool-warn">{review.kind === 'restore' ? tr('确认还原？本机屏幕可能短暂变黑，窗口位置可能改变。') : tr('确认保留？当前布局将替换保存的布局。')}</p>
      <div className="tool-actions"><Button size="sm" onClick={() => setReview(null)}>{tr('取消')}</Button>
        <Button size="sm" variant="accent" disabled={!value[`can_${review.kind}`]} onClick={event => { if (event.detail <= 1) check(review.kind); }}>
          {review.kind === 'restore' ? tr('确认还原') : tr('确认替换')}</Button></div>
    </div> : <div className="tool-actions">
      {(['save', 'keep', 'restore'] as const).map(kind => value[`can_${kind}`] && <Button key={kind} size="sm" variant={kind === 'save' ? 'accent' : undefined}
        disabled={!!pending || !value.revision} loading={pending === kind} onClick={event => { if (event.detail <= 1) check(kind); }}>{tr(labels[kind])}</Button>)}
    </div>)}
  </>;
}
