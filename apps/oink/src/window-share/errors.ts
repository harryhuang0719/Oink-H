import { tr, type MessageKey } from '../i18n';

/** Native failures that a person can act on; anything else is shown as reported. */
const KNOWN: ReadonlyArray<readonly [string, MessageKey]> = [
  ['accessibility_permission_required', '缺少辅助功能权限'],
  ['window_unavailable', '请先切到其他应用的普通窗口'],
  ['window_not_controllable', '请选用可移动的窗口，先退出全屏或取消最小化'],
  ['window_move_failed', '无法移动窗口'],
  ['window_scene_name', '请输入 1 至 32 个字符，不含控制字符。'],
  ['window_scene_exists', '已有同名场景，请换一个名称。'],
  ['window_scene_limit', '最多保存 8 个场景。请先删除一个场景。'],
  ['window_scene_empty', '没有可保存的窗口。请先打开可移动的普通窗口。'],
  ['window_scene_missing', '找不到此场景，请重新打开工作场景。'],
  ['window_scene_undo', '没有可撤销的窗口排列。'],
  ['window_scene_selection', '窗口列表已失效。请刷新后重新选择。'],
  ['window_scene_storage', '无法读写工作场景。请检查 Mac 的存储空间和文件权限。'],
  ['window_scene_local_only', '此扩展由 Windows 发起。要使用工作场景，请从 Mac 开启扩展屏。'],
  ['window_scene_busy', '正在调整窗口，请稍后重试。'],
  ['extended_display_in_use_by_other_app', '其他应用正在使用扩展屏，请先在该应用中停止扩展'],
  ['display_source_paused', '桌面来源已暂停共享。恢复共享后即可重新开启扩展屏。'],
  ['display_peer_changed', '设备状态已变化，请重试'],
  ['Stop the active extended display first', '已有扩展屏正在使用，请先停止当前扩展。'],
  ['viewer is no longer available', '扩展屏已结束'],
  ['viewer is not ready', '正在连接扩展屏…'],
  ['display_request_unsupported', '这台 Mac 暂不支持从显示端发起扩展，请在 Mac 上开启扩展屏。'],
  ['display_request_busy', '已有扩展屏正在使用，请先停止当前扩展。'],
  ['display_request_denied', '请在 Mac 的设备菜单中允许本机发起扩展屏，或从 Mac 直接开启。'],
  ['display_request_interrupted', '扩展请求已中断，请检查设备连接。'],
  ['display_request_timeout', '桌面来源未及时响应，请重试。'],
  ['display_reconnect_timeout', '未能恢复连接，扩展屏已关闭。请检查网络后重新开启。'],
  ['display_request_revoked', '桌面来源已收回本机的扩展屏请求权限。'],
  ['stale_extended_display', '上一次的扩展屏没有正常关闭，请重启 Mac 后再共享'],
  ['extended_display_busy', 'Mac 暂时没有响应，请稍后再共享'],
  ['virtual_display_unavailable', '此 macOS 版本不支持扩展屏共享'],
  ['extended_display_unsupported', '显示桌面的设备暂不支持扩展屏，请更新 Oink-H 后再试'],
  ['extended_display_not_dedicated', '扩展屏处于镜像或与其他屏幕重叠，已停止采集。请在 Mac 的“系统设置 › 显示器”中取消镜像后重新开启'],
  ['screen_recording_permission_required', '请在 Mac 的“系统设置 › 隐私与安全性 › 屏幕录制”中允许 Oink-H'],
  ['screen_recording_reopen_required', '屏幕录制已允许，但 macOS 要求重新打开 Mac 上的 Oink-H 才能生效'],
];

/** The Mac that owns the desktop may not record its screen. Only a person at that Mac can change it. */
export const needsScreenRecording = (error: string | null | undefined) =>
  !!error?.startsWith('screen_recording_permission_required');

export function shareErrorText(error: string): string {
  const known = KNOWN.find(([marker]) => error.startsWith(marker));
  return known ? tr(known[1]) : error;
}
