import { tr } from '../i18n';
import type { Screen } from './geometry';
import './screen-label.css';

/** Retain the full route for assistive technology even at the smallest zoom. */
export function displayTitle(screen: Screen) {
  const { extension } = screen;
  if (!extension) return screen.virtual ? `${screen.name} · ${tr('虚拟屏')}` : screen.name;
  const state = extension.state === 'connecting' ? ` · ${tr('连接中')}` : '';
  const route = tr('「{0}」提供桌面，「{1}」显示桌面', extension.sourceName, extension.viewerName);
  return `${tr('扩展屏')}${state} · ${route}`;
}

export function moveTitle(screen: Screen) {
  return screen.extension ? `${tr('扩展屏')} · ${screen.extension.viewerName}` : screen.name;
}

export function ScreenLabel({ screen, resolution }: { screen: Screen; resolution: string }) {
  const { extension } = screen;
  return <span className="scr__label">
    {(screen.virtual || extension) && <span className="scr__kind" aria-hidden>
      <svg viewBox="0 0 20 16" width="18" height="15" fill="none" stroke="currentColor"
        strokeWidth="1.55" strokeLinecap="round" strokeLinejoin="round">
        <rect x="1.5" y="1.5" width="13" height="10" rx="2"/>
        {extension
          ? <path d="M18.5 5.5v7a2 2 0 0 1-2 2h-10M5 6.5h6M8.5 4 11 6.5 8.5 9"/>
          : <path d="M5 14.5h6M8 12v2.5M5 6.5h6"/>}
      </svg>
      <span>{extension ? tr('扩展屏') : tr('虚拟屏')}</span>
      {extension?.state === 'connecting' && <span className="scr__connecting">{tr('连接中')}</span>}
    </span>}
    {extension ? <span className="scr__route" dir="ltr">
      <bdi className="scr__name">{extension.sourceName}</bdi>
      <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor"
        aria-hidden strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round">
        <path d="M2 8h12M9 3l5 5-5 5"/>
      </svg>
      <bdi className="scr__name">{extension.viewerName}</bdi>
    </span> : <span className="scr__name">{screen.name}</span>}
    <span className="scr__res">{resolution}</span>
  </span>;
}
