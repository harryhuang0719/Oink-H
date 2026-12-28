# Oink-H

[English](README.md) | **简体中文** | [日本語](README.ja.md) | [한국어](README.ko.md)

**本仓库为独立修改版，并非官方发行版。** 基于 Hachiwii 及贡献者的 [Oink v0.3.8](https://github.com/oinkvm/oink/tree/28899575d79074fdd14900156616517710142b63)，由 harryhuang0719 自 2026-12-28 起修改。原作者未为此分支背书。

源码采用 [GPL-3.0-only](LICENSE) 及[附加条款](LICENSE-ADDITIONAL-TERMS.md)。请保留[原作者署名](NOTICE)和[第三方许可](THIRD_PARTY_LICENSES.md)。本分支的问题请[在此反馈](https://github.com/harryhuang0719/Oink-H/issues)。

## 本分支的工作模式

在需要限制共享的那台电脑上打开**设置 → 剪贴板**。切换模式不改变配对关系，也不覆盖各项原有开关。

| 模式 | 剪贴板 | 跨设备拖放 | 音频与麦克风 |
| --- | --- | --- | --- |
| 标准 | 按原有收发设置同步 | 按原设置 | 按原设置 |
| 手动 | 只按指令向指定设备发送当前内容，接收遵循原设置 | 关闭 | 按原设置 |
| 私密 | 双向关闭 | 关闭 | 关闭 |

手动模式下先在本机复制，再到剪贴板设置中选择接收设备，点**发送一次**。可选快捷键 **Ctrl+Alt+C**（Mac 上为 **Control+Option+C**）默认关闭。只有一台其他设备在线时才可用快捷键发送；多台在线时请手动选择。提交成功不代表对端已经粘贴。

私密模式仍允许键鼠跨屏。需要一并停止键鼠控制时，请暂停共享。切换模式不会删除已经接收的文件或剪贴板内容。详见[隐私说明](PRIVACY.md)。

这些功能需要本分支的客户端，上游安装包不包含它们。当前源码沿用上游应用标识和数据路径，不要用测试构建覆盖正在使用的正式版。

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
