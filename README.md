# Oink-H

**English** | [简体中文](README.zh-CN.md) | [日本語](README.ja.md) | [한국어](README.ko.md)

**Independent modification, not an official release.** Based on [Oink v0.3.8](https://github.com/oinkvm/oink/tree/28899575d79074fdd14900156616517710142b63) by Hachiwii and contributors. Modified by harryhuang0719 starting 2026-12-28. The original authors do not endorse this fork.

The source is licensed under [GPL-3.0-only](LICENSE) with [additional terms](LICENSE-ADDITIONAL-TERMS.md). Keep the original [attribution](NOTICE) and [third-party licenses](THIRD_PARTY_LICENSES.md). Report issues with this fork [here](https://github.com/harryhuang0719/Oink-H/issues).

## Work modes in this fork

Choose a mode in **Settings → Clipboard** on the computer whose sharing you want to change. Switching modes keeps your pairing and saved channel preferences.

| Mode | Clipboard | Cross-device drag | Audio and microphone |
| --- | --- | --- | --- |
| Standard | Existing send and receive settings | Existing settings | Existing settings |
| Manual | Send the current copy once to a selected device; receiving follows your settings | Off | Existing settings |
| Private | Off in both directions | Off | Off |

In Manual, copy locally, then select the recipient and send from Clipboard settings. The optional **Ctrl+Alt+C** shortcut sends only when exactly one other computer is online. It is off by default. Submission does not confirm a paste on the other computer.

Private keeps keyboard and pointer control available. To stop input sharing too, pause sharing. Changing modes does not erase files or clipboard data already received. See [Privacy](PRIVACY.md).

These controls require the modified client. The upstream installer does not add them. This source tree retains the upstream application identifiers and storage paths; do not install a test build over a working installation.

## Upstream documentation

The installation, support and sponsorship links below refer to the original project, not builds of this fork.

Oink, short for "Oink Is Not only a KVM", is modern software that builds a peer-to-peer sharing network across multiple Windows and Mac computers. Use the keyboard, mouse and trackpad of any device to control any nearby device, with the same native feel everywhere; play the audio of several devices through the speakers or headphones connected to one of them; share the clipboard and drag and drop between devices; discover devices on the local network automatically; all traffic is encrypted by default.

## Install

Get installers and matching source from [GitHub Releases](https://github.com/oinkvm/oink/releases).

Supported operating systems and versions:

- **Mac:** Apple silicon (arm64), macOS 14.2+; Intel (x64), macOS 14.2+ (untested)
- **Windows:** x64, Windows 10 version 1809 (build 17763) or later, or Windows 11. Windows 10 versions before 22H2 are untested. Windows 10 LTSC (such as LTSC 2019 / LTSC 2021) does not include the WebView2 Runtime; install the Microsoft Edge WebView2 Runtime (Evergreen) first: https://developer.microsoft.com/microsoft-edge/webview2/

If SmartScreen says "Windows protected your PC", use **More info → Run anyway** only if offered. UAC may show an unknown publisher.

### Sponsor

If this project helps you, consider sponsoring some of my AI subscription costs. Those tokens help make Oink better.

<a href="https://ko-fi.com/hachiwii"><img alt="Ko-fi" src="https://ko-fi.com/img/githubbutton_sm.svg" height="36"></a>

## Contributing

This project does not accept pull requests without context, because there is no one to review the code. Please use [Issues](https://github.com/oinkvm/oink/issues) for all bug reports and feature requests. When you report a problem, please include your device environment, diagnostic data, steps to reproduce and your AI-assisted investigation's conclusions. Using Oink in real environments and sending feedback is the biggest contribution to this project.

## FAQ

**Is Oink based on, or compatible with, Deskflow?**\
No. Oink is a project started completely from scratch. It uses its own peer-to-peer (not client–server) protocol and is not compatible with other software KVMs.

**Do I have to designate one device as the controller?**\
No. Oink uses a peer-to-peer design: the keyboard and mouse connected to any device can control the other devices.

**Can I share trackpad gestures?**\
Yes, but trackpads on Windows have not been tested.

**Does it support clipboard sharing and drag and drop across operating systems?**\
Yes. The clipboard is synced across devices automatically, and you can drag text, images and files directly from one device to another — even straight into apps such as Chrome.

**Do I need to buy a license for personal or commercial use?**\
No. Oink is free software released under GPL-3.0-only with additional terms, so you can use it for any personal or commercial purpose without asking for any further license. If you distribute Oink or a modified version of it, you must provide the complete source code under the same license, keep the original author attribution and license notices, and mark your changes; under the additional terms you also may not use the Oink name to promote derived products. Modifying Oink only for your own use, without distributing it, carries none of these obligations.

## License

This project is licensed under [GPL-3.0-only](LICENSE) with [additional terms](LICENSE-ADDITIONAL-TERMS.md).
