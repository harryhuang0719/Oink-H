import { historyMessages } from './history';
import { windowToolsMessages } from './windowTools';
import { deviceToolsMessages } from './deviceTools';

// New fork features use the Simplified Chinese source text and English in
// the remaining locales. Existing translations continue to take priority.
export const inhouseMessages = {
  ...historyMessages,
  ...windowToolsMessages,
  ...deviceToolsMessages,
  '正在恢复扩展屏画面…': 'Restoring the extended display picture…',
  '画面恢复前，键鼠控制已暂停。': 'Remote keyboard and mouse control is paused until the picture returns.',
  '正在重连，桌面最多保留 30 秒。': 'Reconnecting. Keeping the desktop for up to 30 seconds.',
  '桌面最多保留 30 秒，旧版本可能提前结束。': 'The desktop is kept for up to 30 seconds. Older versions may stop sooner.',
  '允许 Oink-H 访问本地网络': 'Allow Oink-H on the local network',
  '在「隐私与安全性 → 本地网络」中打开 Oink-H。授权后会自动重连，不用重新配对。': 'Turn on Oink-H in Privacy & Security → Local Network. It will reconnect without pairing again.',
  '本地网络访问尚未确认。请检查两台设备是否在同一局域网，如有系统提示请选择「允许」。': 'Local access is not confirmed. Check that both devices are on the same LAN and choose Allow if prompted.',
  '重试连接': 'Retry connection',
  '正在检查连接…': 'Checking connection…',
  '仍未连接。请检查对端是否已唤醒并正在运行 Oink-H。': 'Still offline. Check that the other computer is awake and running Oink-H.',
  '无法检查连接，请重试。': 'Could not check the connection. Try again.',
  '请手动打开「系统设置 → 隐私与安全性 → 本地网络」。': 'Open System Settings → Privacy & Security → Local Network manually.',
} as const;
