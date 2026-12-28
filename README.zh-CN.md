# Oink-H

[English](README.md) | **简体中文** | [日本語](README.ja.md) | [한국어](README.ko.md)

**本仓库为独立修改版，并非官方发行版。** 基于 Hachiwii 及贡献者的 [Oink v0.3.8](https://github.com/oinkvm/oink/tree/28899575d79074fdd14900156616517710142b63)，由 harryhuang0719 自 2026-12-28 起修改。原作者未为此分支背书。

源码采用 [GPL-3.0-only](LICENSE) 及[附加条款](LICENSE-ADDITIONAL-TERMS.md)。请保留[原作者署名](NOTICE)和[第三方许可](THIRD_PARTY_LICENSES.md)。本分支的问题请[在此反馈](https://github.com/harryhuang0719/Oink-H/issues)。

## 本分支的使用方式

键鼠、剪贴板、文件拖放直接通用，不用切换模式。每台设备保留自己的共享开关和系统权限。从三模式版本升级时，单次发送快捷键会移除，恢复各通道原有设置，复制的内容可能重新自动同步。[共享说明](PRIVACY.md)。

Mac 菜单栏和 Windows 托盘都能召回指针、锁定指针、暂停和恢复共享。在「指针发送频率」中调整**这台电脑作为控制端**时的频率上限。普通鼠标可先用 125 Hz；高回报率鼠标可试 250 Hz。更高的频率会增加网络流量，并不能消除无线干扰。游戏相对移动不受该设置影响。

点击 Mac 菜单栏图标可查看连接路径和当前往返延迟。下方的「近 1 分钟 · 4/58 > 50 ms」表示最近一分钟内 58 次有效采样中有 4 次超过 50 毫秒，不是丢包率。有效采样不足 5 次或数据过期时不显示。双击图标打开主界面。

关掉最后一个窗口后，界面进程会在约 3 秒后退出。菜单栏、设备连接和共享继续运行。要停止后台服务，请选择「退出 Oink-H」。

### 把 Windows 用作 Mac 的扩展屏（0.7）

双端升级到 0.7，沿用原配对，在同一局域网直连。在 Mac 上打开 Oink-H，点 Windows 设备的菜单 → **开启扩展屏**。首次使用请在 Mac「系统设置 → 隐私与安全性 → 屏幕与系统音频录制」中允许 Oink-H；如果系统要求重启应用，重新打开后再开启。只用键鼠和剪贴板不需要这项权限。

- 这是一块新的 Mac 桌面，不是主屏镜像。把 Mac 窗口拖到这块屏上；方向不合适时调整屏幕排列。默认固定 1920×1200、目标 30 帧/秒。网络较好时可选「跟随窗口」，最高 60 帧/秒。
- 在 Windows 查看窗口点「切回 Windows」或按 F8，原生桌面即可使用。点任务栏窗口或「返回扩展屏」继续。切回时连接和视频仍在；要结束传输，请点「停止扩展屏」或关闭查看窗口。
- 断线、暂停共享或退出会结束会话并移除虚拟屏。Oink-H 尝试把能移动的窗口带回实体屏，其余交给 macOS 处理。重新连线不会擅自开启扩展屏。
- 需要从 Windows 发起时，先在 Mac 的设备菜单单独允许这台电脑请求扩展屏并回传键鼠。同意后对方可以主动开启，不必每次在 Mac 确认。只从 Mac 发起时无需打开此项。

此功能改编自 [Meldow v0.4.9](https://github.com/musterkill007/meldow/tree/v0.4.9) 的扩展屏实现。虚拟显示器使用 macOS 非公开接口，系统更新可能影响兼容性。Windows 需要可用的 H.264 解码和图形驱动。

### 从 Mac 复制文件到 Windows

在 Finder 选中一个或多个文件或文件夹，按 `⌘C`。在 Windows 文件资源管理器中打开目标文件夹，用 Windows 键盘按 `Ctrl+V`，或右键选择「粘贴」。无需选择「粘贴为文件」，那是把文字、图片等保存成文件的功能。文件内容按需读取，复制完成前请保持 Mac 在线、原文件可读，且不要复制其他内容。

如果「粘贴」不可用，先确认 Mac 的剪贴板发送、Windows 的接收均已开启，设备没有暂停。用一个普通本地文件和 Windows 本地 NTFS 文件夹测试。Windows 接收文件依赖系统的云文件功能（Cloud Files），不需要把文件上传至网盘。

### Windows x64 定制版

登录 GitHub，打开 [Oink-H Windows 构建](https://github.com/harryhuang0719/Oink-H/actions/workflows/oink-h-windows.yml)中成功的运行，下载 `Oink-H-…-windows-x64` 并解压。此包没有 Authenticode 签名；请核对来源和 `SHA256SUMS`，不符合时不要运行。对应源码与 WiX 源码在同次运行的 `sources` 包中。

**不要先卸载原版，卸载会删除本机数据。** 结束传输，正常双击解压后的 `Oink-…-windows-x64.msi`，确认向导显示「Oink-H: modified build of Oink」，检查登录自启选项后安装。不要用「以管理员身份运行」启动向导；安装时系统会单独请求授权。升级沿用 Oink 的安装目录、开始菜单项和用户数据。若未自动启动，从开始菜单打开 Oink，在「关于」确认 Oink-H 和版本号。本分支不通过官方更新源升级。

## 上游项目说明

以下安装、反馈和赞助链接均指向原项目。上游安装包不包含本分支的改动。

Oink 是 Oink Is Not only a KVM 的缩写，是一款在多台 Windows 和 Mac 设备间建立对等共享网络的现代软件。同时使用任何设备的键盘、鼠标、触摸板操控任意邻近设备，保持统一、原生的操作手感；将多台设备的音频通过连接至一台设备的扬声器或耳机播放；支持剪贴板共享和跨设备拖拽；支持局域网设备自动发现；默认加密传输。

## 安装

从 [GitHub Releases](https://github.com/oinkvm/oink/releases) 下载安装包和对应的源码。

支持的操作系统和版本：

- **Mac**：Apple 芯片（arm64），macOS 14.2 及以上；Intel（x64），macOS 14.2 及以上（未经测试）
- **Windows**：x64，Windows 10 1809（build 17763）及以上，或 Windows 11。22H2 之前的 Windows 10 版本未经测试。Windows 10 LTSC（如 LTSC 2019 / LTSC 2021）不自带 WebView2 Runtime，请先安装 Microsoft Edge WebView2 Runtime（Evergreen）：https://developer.microsoft.com/microsoft-edge/webview2/

如果 SmartScreen 提示“Windows 已保护你的电脑”，仅在出现相应选项时点击 **更多信息 → 仍要运行**。UAC 可能显示发布者未知。

### 赞助

如果这个项目帮助到了你，可以考虑赞助我一些 AI 订阅费用。这些 Token 会让 Oink 发展得更好。

<a href="https://ko-fi.com/hachiwii"><img alt="Ko-fi" src="https://ko-fi.com/img/githubbutton_sm.svg" height="36"></a>

## 贡献

本项目不接受没有上下文的 PR，因为没有人能对代码进行 Review。欢迎通过 [Issues](https://github.com/oinkvm/oink/issues) 提交一切问题反馈和功能请求，在反馈问题时，最好能带上你的设备环境、诊断数据、复现流程和 AI 排查结论。在真实环境中使用和反馈是对该项目的最大贡献。

## 常见问题

**Oink 是基于 Deskflow 或兼容 Deskflow 的吗？**\
不是。Oink 是完全从零开始的项目，使用自研的对等（非客户端-服务端）协议，不兼容其他软件 KVM。

**必须指定一台设备为控制端吗？**\
不必须。Oink 采用对等网络设计，连接在任何设备上的键鼠都可以用来控制其他设备。

**支持共享触摸板手势吗？**\
支持，但 Windows 触摸板未经过测试。

**支持跨操作系统的剪贴板共享和跨设备拖拽吗？**\
支持。剪贴板会在设备间自动同步，也可以直接将文字、图片、文件从一台设备拖拽到另一台设备，甚至直接拖进 Chrome 等应用内。

**个人或商业使用 Oink 需要购买许可吗？**\
不需要。Oink 是以 GPL-3.0-only（附带附加条款）发布的自由软件，可以用于任何个人或商业用途，无需申请额外许可。如果分发 Oink 或基于它修改的版本，必须以同一许可证提供完整源码，保留原作者署名和许可声明，并标明所做的修改；按附加条款，也不得以 Oink 的名义推广衍生产品。仅供自己使用的修改、不对外分发时，没有这些义务。

## 许可证

本项目以 [GPL-3.0-only](LICENSE) 许可证发布，并附有[附加条款](LICENSE-ADDITIONAL-TERMS.md)。
