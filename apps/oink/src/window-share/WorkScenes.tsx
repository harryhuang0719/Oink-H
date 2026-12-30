import { useId, useLayoutEffect, useRef, useState } from 'react';
import { toast } from 'oink-ui';
import { tr } from '../i18n';
import { ArrangeWindows } from './ArrangeWindows';
import type { WindowCandidate, WindowScene, WindowSceneAction, WindowSceneReport } from './types';
import './work-scenes.css';

type Editor = { kind: 'save' } | { kind: 'arrange'; candidates?: WindowCandidate[] }
  | { kind: 'manage' | 'apply_by_app' | 'update' | 'rename' | 'delete'; scene: WindowScene };
type Props = {
  busy: boolean;
  request(action: WindowSceneAction): Promise<WindowSceneReport | string | null>;
};

function nameError(name: string, scenes: WindowScene[], id?: string) {
  if (!/[^\s\u200b-\u200d\u2060\ufeff]/u.test(name) || Array.from(name).length > 32
      || /[\p{Cc}\u061c\u200e\u200f\u2028-\u202e\u2066-\u2069]/u.test(name)) {
    return tr('请输入 1 至 32 个字符，不含控制字符。');
  }
  if (scenes.some(scene => scene.id !== id && scene.name.toLowerCase() === name.toLowerCase())) {
    return tr('已有同名场景，请换一个名称。');
  }
}

function outcome(action: WindowSceneAction, report: WindowSceneReport) {
  const { applied, adjusted, skipped } = report;
  const counts = tr('已排列 {0}，其中调整 {1}，跳过 {2}。', applied, adjusted, skipped);
  switch (action.kind) {
    case 'arrange': return applied ? counts : tr('未能排列窗口。已跳过 {0} 个。', skipped);
    case 'apply': case 'apply_by_app': case 'undo':
      if (!applied) return tr('没有匹配的窗口。已跳过 {0} 个。', skipped);
      if (action.kind === 'undo') return `${tr('已撤销上次排列。')} ${counts}`;
      return action.kind === 'apply_by_app' ? `${counts} ${tr('按应用匹配：{0}。', report.matched_by_app ?? 0)}` : counts;
    case 'list': case 'candidates': return '';
    default: {
      const title = action.kind === 'delete' ? tr('场景已删除') : action.kind === 'rename' ? tr('场景已重命名') : tr('场景已保存');
      if (!document.hidden) toast.success({ title });
      return skipped ? tr('已跳过 {0} 个窗口。', skipped) : '';
    }
  }
}

export function WorkScenes({ busy, request }: Props) {
  const [open, setOpen] = useState(false);
  const [report, setReport] = useState<WindowSceneReport | null>(null);
  const [editor, setEditor] = useState<Editor | null>(null);
  const [draft, setDraft] = useState('');
  const [error, setError] = useState('');
  const [status, setStatus] = useState('');
  const id = useId();
  const toggle = useRef<HTMLButtonElement>(null);
  const panel = useRef<HTMLDivElement>(null);
  const refresh = useRef<HTMLButtonElement>(null);
  const returnTo = useRef<string | null>(null);
  const pending = useRef<WindowSceneAction | null>(null);
  useLayoutEffect(() => () => { pending.current = null; }, []);
  useLayoutEffect(() => {
    if (!editor && returnTo.current) {
      (document.getElementById(returnTo.current) ?? toggle.current)?.focus();
      returnTo.current = null;
    }
  }, [editor]);

  function edit(next: Editor | null, trigger?: HTMLButtonElement) {
    if (trigger) returnTo.current = trigger.id;
    setEditor(next);
    setDraft(next?.kind === 'rename' ? next.scene.name : '');
    setError('');
    setStatus('');
  }
  function close() {
    pending.current = null;
    returnTo.current = null;
    edit(null);
    setOpen(false);
    setReport(null);
    toggle.current?.focus();
  }
  async function send(action: WindowSceneAction) {
    if (busy || pending.current) return;
    pending.current = action;
    if (action.kind === 'candidates' && editor?.kind === 'arrange') setEditor({ kind: 'arrange' });
    setError('');
    setStatus('');
    const result = await request(action);
    if (pending.current !== action) return;
    pending.current = null;
    if (result === null || typeof result === 'string') {
      // An attempted placement consumes the snapshot, even when the request fails.
      if (action.kind === 'arrange') {
        if (panel.current?.contains(document.activeElement)) refresh.current?.focus();
        setEditor({ kind: 'arrange' });
      }
      setError(result ?? tr('设备状态已变化，请重试'));
      return;
    }
    if (action.kind === 'candidates' && result.available) {
      const { candidates = [], ...summary } = result;
      setReport(summary);
      setEditor({ kind: 'arrange', candidates });
      return;
    }
    if (!panel.current?.contains(document.activeElement)) returnTo.current = null;
    edit(null);
    setReport(result);
    if (result.available) setStatus(outcome(action, result));
  }
  const name = draft.trim();
  const naming = editor?.kind === 'save' || editor?.kind === 'rename';
  const invalid = naming && report ? nameError(name, report.scenes, editor.kind === 'rename' ? editor.scene.id : undefined) : undefined;
  const label = tr('工作场景');
  const cancel = <button type="button" className="ok-focusable" disabled={busy} onClick={() => edit(null)}>{tr('取消')}</button>;
  return <div className="work-scenes" onKeyDown={event => {
    if (!open || event.key !== 'Escape' || event.nativeEvent.isComposing) return;
    event.stopPropagation();
    if (editor && !busy) edit(null); else close();
  }}>
    <button type="button" ref={toggle} className="work-scenes__toggle ok-focusable" aria-expanded={open}
      aria-controls={open ? id : undefined} disabled={!open && busy} onClick={() => {
        if (open) close(); else { setOpen(true); void send({ kind: 'list' }); }
      }}>
      <svg viewBox="0 0 16 16" aria-hidden><rect x="1.5" y="2.5" width="13" height="11" rx="2"/><path d="M7 3v10m.5-5H14"/></svg>
      {label}
      <svg className="work-scenes__arrow" viewBox="0 0 16 16" aria-hidden><path d="m6 4 4 4-4 4"/></svg>
    </button>
    {open && <div id={id} ref={panel} className="work-scenes__panel" role="region" aria-label={label} aria-busy={busy}>
      {busy ? <p role="status">{tr('正在处理…')}</p> : status && <p role="status">{status}</p>}
      {error && <p role="alert">{error}</p>}
      {report && !report.available && <p>{tr('此扩展由 Windows 发起。要使用工作场景，请从 Mac 开启扩展屏。')}</p>}
      {report?.available && <>
        {!editor && <>
          {report.can_undo && <button type="button" className="ok-focusable" aria-disabled={busy} onClick={() => void send({ kind: 'undo' })}>
            <svg viewBox="0 0 16 16" aria-hidden><path d="M6 2 2 6l4 4M2 6h7a4 4 0 0 1 0 8H6"/></svg>{tr('撤销上次排列')}
          </button>}
          <button type="button" id={`${id}-arrange`} className="ok-focusable" disabled={busy} onClick={event => {
            edit({ kind: 'arrange' }, event.currentTarget);
            void send({ kind: 'candidates' });
          }}>
            <svg viewBox="0 0 16 16" aria-hidden><rect x="1.5" y="2.5" width="13" height="11" rx="2"/><path d="M9.5 3v10m0-5H14"/></svg>
            {tr('智能排列')}
          </button>
          {report.scenes.map(scene => <div className="work-scenes__row" key={scene.id}>
            <button type="button" className="work-scenes__apply ok-focusable" aria-label={tr('应用场景「{0}」', scene.name)}
              aria-describedby={`${id}-${scene.id}`} title={scene.name} aria-disabled={busy} onClick={() => void send({ kind: 'apply', id: scene.id })}>
              <bdi>{scene.name}</bdi>
              <span id={`${id}-${scene.id}`}>{tr('{0} 个窗口', scene.windows)} · {tr('{0} 块屏幕', scene.screens)}</span>
            </button>
            <button type="button" id={`${id}-manage-${scene.id}`} className="work-scenes__more ok-focusable" disabled={busy} aria-label={tr('管理场景「{0}」', scene.name)}
              title={tr('管理')} onClick={event => edit({ kind: 'manage', scene }, event.currentTarget)}>
              <svg viewBox="0 0 16 16" aria-hidden><path d="M3 8h.01M8 8h.01M13 8h.01" strokeWidth="2.6"/></svg>
            </button>
          </div>)}
          {report.scenes.length < 8 ? <button type="button" id={`${id}-add`} className="work-scenes__primary ok-focusable" disabled={busy}
            onClick={event => edit({ kind: 'save' }, event.currentTarget)}>
            <svg viewBox="0 0 16 16" aria-hidden><path d="M8 2v12M2 8h12"/></svg>{tr('保存当前场景')}
          </button> : <p>{tr('最多保存 8 个场景。请先删除一个场景。')}</p>}
        </>}
        {editor && <div className="work-scenes__edit" key={editor.kind}>
          {editor.kind === 'arrange' ? <>
            <div className="work-scenes__arrange-head">
              <strong>{tr('智能排列')}</strong>
              <button ref={refresh} type="button" autoFocus className="ok-focusable" aria-disabled={busy}
                onClick={() => void send({ kind: 'candidates' })}>{tr('刷新')}</button>
            </div>
            {editor.candidates ? <ArrangeWindows key={editor.candidates[0]?.token} candidates={editor.candidates} busy={busy}
              cancel={() => edit(null)} apply={(layout, tokens) => void send({ kind: 'arrange', layout, tokens })}/> : cancel}
          </> : editor.kind === 'apply_by_app' ? <>
            <strong>{tr('按应用匹配「{0}」？', editor.scene.name)}</strong>
            <p id={`${id}-warning`}>{tr('如果找不到原窗口，这次可能会把同一应用的其他可见窗口移到已配对的 Windows 电脑上。请先检查窗口内容。')}</p>
            <div className="work-scenes__arrange-actions">
              <button type="button" autoFocus className="ok-focusable" disabled={busy} aria-describedby={`${id}-warning`}
                onClick={() => edit(null)}>{tr('取消')}</button>
              <button type="button" className="work-scenes__primary ok-focusable" aria-disabled={busy} aria-describedby={`${id}-warning`}
                onClick={() => void send({ kind: 'apply_by_app', id: editor.scene.id })}>{tr('按应用匹配并应用')}</button>
            </div>
          </> : editor.kind === 'manage' ? <>
            <strong><bdi>{editor.scene.name}</bdi></strong>
            <button type="button" autoFocus className="ok-focusable" onClick={() => edit({ kind: 'update', scene: editor.scene })}>{tr('更新窗口位置')}</button>
            <button type="button" className="ok-focusable" onClick={() => edit({ kind: 'apply_by_app', scene: editor.scene })}>{tr('按应用匹配…')}</button>
            <button type="button" className="ok-focusable" onClick={() => edit({ kind: 'rename', scene: editor.scene })}>{tr('重命名')}</button>
            <button type="button" className="ok-focusable" data-danger="" onClick={() => edit({ kind: 'delete', scene: editor.scene })}>{tr('删除')}</button>
            {cancel}
          </> : naming ? <form onSubmit={event => {
            event.preventDefault();
            if (invalid || busy) return;
            void send(editor.kind === 'rename' ? { kind: 'rename', id: editor.scene.id, name } : { kind: 'save', name });
          }}>
            <label htmlFor={`${id}-name`}>{editor.kind === 'rename' ? tr('重命名') : tr('场景名称')}</label>
            <input className="ok-focusable" id={`${id}-name`} autoFocus autoComplete="off" placeholder={tr('例如：工作、研究、会议')}
              value={draft} readOnly={busy} aria-invalid={!!draft && !!invalid} aria-describedby={draft && invalid ? `${id}-error` : undefined}
              onFocus={event => event.currentTarget.select()} onChange={event => { setDraft(event.currentTarget.value); setError(''); }}/>
            {!!draft && invalid && <p id={`${id}-error`} role="alert">{invalid}</p>}
            <div className="work-scenes__actions">{cancel}<button type="submit" className="work-scenes__primary ok-focusable"
              disabled={!!invalid || busy}>{tr('保存')}</button></div>
          </form> : <>
            <strong>{editor.kind === 'delete' ? tr('删除场景「{0}」？', editor.scene.name) : tr('用当前窗口位置替换「{0}」？', editor.scene.name)}</strong>
            <div className="work-scenes__actions">
              <button type="button" autoFocus className="ok-focusable" disabled={busy} onClick={() => edit(null)}>{tr('取消')}</button>
              <button type="button" className="ok-focusable" data-danger={editor.kind === 'delete' ? '' : undefined} disabled={busy}
                onClick={() => void send({ kind: editor.kind === 'delete' ? 'delete' : 'update', id: editor.scene.id })}>
                {editor.kind === 'delete' ? tr('删除') : tr('更新')}
              </button>
            </div>
          </>}
        </div>}
      </>}
      {!report && error && <button type="button" className="ok-focusable" onClick={() => void send({ kind: 'list' })}>{tr('重试')}</button>}
      {report?.available && (!editor || editor.kind === 'save' || editor.kind === 'update') &&
        <p>{tr('保存 Mac 各屏幕（含扩展屏）上可移动的可见窗口。切换时只排列仍打开的窗口，不会重启应用。')}</p>}
    </div>}
  </div>;
}
