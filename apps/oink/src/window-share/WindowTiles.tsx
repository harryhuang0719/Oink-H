import { MenuItem, Tooltip } from 'oink-ui';
import { Glyph } from '../devices/icons';
import { tr } from '../i18n';
import type { WindowTile } from './types';

const tileOptions = [
  { tile: 'left', label: '左半屏', title: '将前台窗口移到扩展屏左半边' },
  { tile: 'right', label: '右半屏', title: '将前台窗口移到扩展屏右半边' },
  { tile: 'fill', label: '填满', title: '让前台窗口填满扩展屏可用区域' },
] as const;

function TileIcon({ tile }: { tile: WindowTile }) {
  return <svg viewBox="0 0 18 16" width="18" height="16" fill="none" aria-hidden>
    <rect x="1.5" y="2" width="15" height="12" rx="2" stroke="currentColor" strokeWidth="1.3"/>
    <rect x={tile === 'right' ? 9.5 : 3.5} y="4" width={tile === 'fill' ? 11 : 5} height="8" rx=".7" fill="currentColor"/>
  </svg>;
}

interface Move {
  label: string;
  disabled: boolean;
  run(): void;
  snap(tile: WindowTile): void;
}

export function WindowMenuItems({ move }: { move: Move }) {
  return <>
    <MenuItem icon={<span className="devmenu__glyph"><Glyph name="screen"/></span>} disabled={move.disabled} onSelect={move.run}>{move.label}</MenuItem>
    {tileOptions.map(({ tile, title }) => <MenuItem key={tile} icon={<TileIcon tile={tile}/>} disabled={move.disabled}
      onSelect={() => move.snap(tile)}>{tr(title)}</MenuItem>)}
  </>;
}

export function WindowTiles({ disabled, snap }: { disabled: boolean; snap(tile: WindowTile): void }) {
  return <div className="dev__tiles" role="group" aria-label={tr('移动前台窗口')}>
    {tileOptions.map(({ tile, label, title }) => <Tooltip key={tile} interactive={false} content={tr(title)}>
      <button type="button" className="ok-focusable" disabled={disabled} aria-label={tr(title)} onClick={() => snap(tile)}>
        <TileIcon tile={tile}/>{tr(label)}
      </button>
    </Tooltip>)}
  </div>;
}
