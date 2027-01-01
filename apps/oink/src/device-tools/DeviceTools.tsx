import { useCallback, useEffect, useId, useLayoutEffect, useState } from 'react';
import { Button, Dialog, Icon, Tooltip, VisuallyHidden } from 'oink-ui';
import type { DialogProps } from 'oink-ui';
import { agent } from '../api/store';
import type { Device } from '../devices/types';
import { tr, useLanguage } from '../i18n';
import { Doctor } from './Doctor';
import { Drop } from './Drop';
import { ScreenGuard } from './ScreenGuard';
import { dropControls, finished, offer } from './dropActions';
import { nativeTools, type ToolsApi } from './requests';
import { useListing } from './useListing';
import './tools.css';

const contained = { contained: true } as Partial<DialogProps>;
type Tool = 'drop' | 'doctor' | 'guard';

export function DeviceTools({ container, api = nativeTools, expanded, paused, devices, example }: {
  container: HTMLElement | null;
  api?: ToolsApi;
  expanded: boolean;
  paused: boolean;
  devices: Device[];
  example?: string;
}) {
  useLanguage();
  const notices = useId();
  const [tool, setTool] = useState<Tool | null>(null);
  const drop = dropControls(useListing(useCallback(() => api.drop({ kind: 'list' }), [api])), api);
  const guard = useListing(useCallback(() => api.guard({ kind: 'list' }), [api]));
  const { refresh: listDrop, retire: retireDrop } = drop;
  const { refresh: listGuard, retire: retireGuard } = guard;
  const close = useCallback(() => {
    setTool(null);
    retireDrop(false);
    retireGuard(false);
    listDrop();
    listGuard();
  }, [retireDrop, retireGuard, listDrop, listGuard]);
  function open(next: Tool) {
    if (document.hidden) return;
    if (next === 'guard') listGuard(true);
    else listDrop(true);
    setTool(next);
  }

  useLayoutEffect(() => {
    let timer: number | undefined;
    const hide = () => {
      window.clearTimeout(timer);
      setTool(null);
      retireDrop(true);
      retireGuard(true);
    };
    const wake = () => {
      if (document.hidden) { hide(); return; }
      listDrop();
      listGuard();
    };
    // Ignore per-frame window metadata. Display topology and extension
    // transitions settle asynchronously; coalesce successive layout notices.
    let display = '';
    const off = agent.onEvent(event => {
      switch (event.type) {
        case 'oink_drop_changed': listDrop(); break;
        case 'show_window': wake(); break;
        case 'open_clipboard_history': close(); break;
        case 'exit_for_update': hide(); break;
        case 'group': case 'blocked_devices': case 'emergency_stop': case 'pause':
          hide(); wake(); break;
        case 'clipboard_settings': listDrop(); break;
        case 'layout': case 'window_share': {
          if (event.type === 'window_share') {
            const session = event.data.session;
            const key = `${session.id}:${session.state}`;
            if (!session.display || display === key) return;
            display = key;
          }
          window.clearTimeout(timer);
          timer = window.setTimeout(() => listGuard(), 350);
          break;
        }
      }
    });
    document.addEventListener('visibilitychange', wake);
    window.addEventListener('focus', wake);
    window.addEventListener('pageshow', wake);
    window.addEventListener('pagehide', hide);
    return () => {
      off(); window.clearTimeout(timer);
      document.removeEventListener('visibilitychange', wake);
      window.removeEventListener('focus', wake);
      window.removeEventListener('pageshow', wake);
      window.removeEventListener('pagehide', hide);
    };
  }, [listDrop, listGuard, retireDrop, retireGuard, close]);

  const queue = !paused && drop.value?.active ? drop.value : null;
  const moving = queue?.entries.some(row => !finished(row)) ?? false;
  useEffect(() => {
    if (!moving || document.hidden || drop.pending) return;
    const timer = window.setTimeout(() => listDrop(), 1000);
    return () => window.clearTimeout(timer);
  }, [moving, queue, listDrop, drop.pending]);
  const incoming = queue?.entries.filter(offer).length ?? 0;
  const staged = queue?.selections.length ?? 0;
  const count = incoming + staged;
  const drift = !!guard.value && guard.value.drift !== 'none';
  const guardName = tr('实体屏幕保护');
  const warning = tr('本机屏幕布局已变化');
  const attention = [incoming && tr('待接收：{0}', incoming), staged && tr('待发送：{0}', staged)].filter(Boolean).join(' · ');
  const title = tool === 'guard' ? guardName : tool === 'doctor' ? 'Oink Doctor' : 'Oink Drop';
  const placement = expanded ? 'top' : 'right';
  const compact = expanded ? {} : { iconOnly: true as const };
  return <>
    <div className="device-tools" role="group" aria-label={tr('设备工具')} data-compact={!expanded || undefined}>
      <VisuallyHidden aria-live="polite" aria-atomic="true"><span id={notices}>{attention}</span>{drift ? ` ${warning}` : ''}</VisuallyHidden>
      {example && expanded && <span className="device-tools__example">{tr('示例数据，不会操作设备')}</span>}
      {attention && expanded && <Button size="sm" variant="ghost" className="device-tools__attention" aria-haspopup="dialog" onClick={() => open('drop')}>
        {attention}<Icon name="chevron-right"/>
      </Button>}
      {drift && expanded && <Button size="sm" variant="ghost" className="device-tools__warning" onClick={() => open('guard')}>
        <Icon name="alert"/>{warning}<Icon name="chevron-right"/>
      </Button>}
      <Tooltip interactive={false} placement={placement} content={attention || tr('发送或接收文件和文件夹')}>
        <Button size="sm" variant="ghost" {...compact} data-tool="drop" aria-label="Oink Drop" aria-describedby={attention ? notices : undefined} aria-haspopup="dialog"
          onClick={() => open('drop')}><Icon name="folder"/>{expanded && 'Oink Drop'}
          {count > 0 && <span className="device-tools__count" aria-hidden="true">{count > 99 ? '99+' : count}</span>}
        </Button>
      </Tooltip>
      <Tooltip interactive={false} placement={placement} content={tr('检查连接、权限和扩展屏性能')}>
        <Button size="sm" variant="ghost" {...compact} data-tool="doctor" aria-label="Oink Doctor" aria-haspopup="dialog"
          onClick={() => open('doctor')}><Icon><path d="M2 10h4l2-6 4 12 2-6h4"/></Icon>{expanded && 'Doctor'}</Button>
      </Tooltip>
      <Tooltip interactive={false} placement={placement} content={drift ? warning : guardName}>
        <Button size="sm" variant="ghost" iconOnly data-tool="guard" data-drift={drift || undefined} aria-haspopup="dialog"
          aria-label={guardName} onClick={() => open('guard')}><Icon name={drift && !expanded ? 'alert' : 'monitor'}/></Button>
      </Tooltip>
    </div>
    {tool && <Dialog {...contained} open container={container} size={568} title={title} onOpenChange={visible => { if (!visible) close(); }}
      description={example || (tool === 'guard' ? tr('仅保护本机实体屏幕。不会自动还原，也不会改变扩展屏。') : tool === 'doctor'
        ? tr('检查只读取状态。双向文件自检需要单独启动。') : tr('选择文件后仍需指定接收设备并点击发送。收到文件前请核对来源。'))}
      actions={<Button onClick={close}>{tr('关闭')}</Button>}>
      <div className="device-tool" onKeyDown={event => {
        if (event.repeat && (event.key === 'Enter' || event.key === ' ')) event.preventDefault();
      }}>
        {tool === 'guard' ? <ScreenGuard api={api} guard={guard} paused={paused}/> : tool === 'doctor'
          ? <Doctor api={api} drop={drop} devices={devices} paused={paused}/> : <Drop api={api} drop={drop} paused={paused}/>}
      </div>
    </Dialog>}
  </>;
}
