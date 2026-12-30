import { Button, Tooltip } from 'oink-ui';
import { openClipboardHistory } from '../clipboard-history/ClipboardHistory';
import { Glyph } from '../devices/icons';
import { tr } from '../i18n';

export function ClipboardButton() {
  return <Tooltip interactive={false} content={tr('剪贴板历史与文件传输')} placement="bottom">
    <Button size="sm" variant="ghost" iconOnly className="win__history" aria-label={tr('剪贴板历史')}
      aria-haspopup="dialog" onClick={openClipboardHistory}><Glyph name="clipboard"/></Button>
  </Tooltip>;
}
