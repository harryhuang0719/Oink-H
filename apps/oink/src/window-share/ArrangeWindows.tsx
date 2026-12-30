import { useId, useState } from 'react';
import { tr } from '../i18n';
import type { WindowCandidate, WindowLayout } from './types';

const layouts = {
  primary: { label: '左主右辅', hint: '按顺序选 2 至 4 个窗口，第一个放左侧主区，其余在右侧从上到下排列。', min: 2, max: 4, lines: 'M11 2v12m0-6h5.5' },
  halves: { label: '左右平分', hint: '按顺序选 2 个窗口，第一个放左边。', min: 2, max: 2, lines: 'M9 2v12' },
  grid: { label: '四宫格', hint: '按顺序选 4 个窗口，先排上行，再排下行，每行从左到右。', min: 4, max: 4, lines: 'M9 2v12M1.5 8h15' },
} as const;

interface Props {
  busy: boolean;
  candidates: WindowCandidate[];
  cancel(): void;
  apply(layout: WindowLayout, tokens: string[]): void;
}

function windowName({ app, ordinal }: WindowCandidate) {
  return <span><bdi>{app}</bdi> #{ordinal}</span>;
}

/** A selection belongs to exactly one native snapshot. Nothing moves on selection. */
export function ArrangeWindows({ busy, candidates, cancel, apply }: Props) {
  const [layout, setLayout] = useState<WindowLayout>('primary');
  const [order, setOrder] = useState<WindowCandidate[]>([]);
  const hint = useId();
  const { min, max } = layouts[layout];
  const valid = order.length >= min && order.length <= max;
  const enough = candidates.length >= 2;
  return <>
    {enough ? <>
      <div className="work-scenes__layouts" role="group" aria-label={tr('布局')}>
        {(['primary', 'halves', 'grid'] as const).map(key => <button key={key} type="button" className="ok-focusable"
          aria-pressed={layout === key} disabled={busy || candidates.length < layouts[key].min || order.length > layouts[key].max}
          onClick={() => setLayout(key)}>
          <svg viewBox="0 0 18 16" aria-hidden><rect x="1.5" y="2" width="15" height="12" rx="2"/><path d={layouts[key].lines}/></svg>
          {tr(layouts[key].label)}
        </button>)}
      </div>
      <p id={hint} aria-live="polite">{tr(layouts[layout].hint)}</p>
    </> : <p role="status">{tr('请在 Mac 上打开至少两个可移动的普通窗口，再刷新列表。')}</p>}
    {candidates.length > 0 && <div className="work-scenes__candidates" role="group" aria-label={tr('可见窗口')}
      aria-describedby={enough ? hint : undefined}>
      {candidates.map(candidate => {
        const selected = order.includes(candidate);
        return <button type="button" key={candidate.token} className="ok-focusable" aria-pressed={selected}
          disabled={busy || !enough || (!selected && order.length >= max)}
          onClick={() => setOrder(selected ? order.filter(item => item !== candidate) : [...order, candidate])}>
          <svg viewBox="0 0 16 16" aria-hidden>{selected && <path d="m2.5 8 3.5 3.5 7.5-7.5"/>}</svg>
          {windowName(candidate)}
        </button>;
      })}
    </div>}
    {enough && <div aria-live="polite" aria-atomic="true">
      {order.length > 0 && <ol className="work-scenes__order" aria-label={tr('排列顺序')}>
        {order.map((candidate, index) => <li key={candidate.token}>{index + 1}. {windowName(candidate)}</li>)}
      </ol>}
    </div>}
    <div className="work-scenes__arrange-actions">
      <button type="button" className="ok-focusable" disabled={busy} onClick={cancel}>{tr('取消')}</button>
      {enough && <button type="button" className="work-scenes__primary ok-focusable" disabled={!valid} aria-disabled={busy || !valid}
        onClick={() => apply(layout, order.map(item => item.token))}>{tr('排列到扩展屏')}</button>}
    </div>
  </>;
}
