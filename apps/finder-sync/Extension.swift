import AppKit
import FinderSync
import UniformTypeIdentifiers

@objc(OinkFinderSync)
final class OinkFinderSync: FIFinderSync {
    private var menuDestination: URL?
    private var menuSelection: [String]?
    override init() {
        super.init()
        FIFinderSyncController.default().directoryURLs = [URL(fileURLWithPath: "/")]
    }
    private var preferences: [String: Any] {
        guard let root = pasteGroupContainer(),
              let bytes = try? Data(contentsOf: root.appendingPathComponent("paste-as-file.json")),
              let value = try? JSONSerialization.jsonObject(with: bytes) as? [String: Any] else { return [:] }
        return value
    }

    // Kept as a small factory so the menu contract can be tested without
    // starting Finder. The image is supplied by the extension bundle and is
    // selected for the current menu appearance.
    static func makePasteAsFileMenuItem(title: String, image: NSImage?) -> NSMenuItem {
        let item = NSMenuItem(title: title, action: #selector(pasteAsFile(_:)), keyEquivalent: "")
        item.image = image
        return item
    }
    static func makeDropMenuItem(language: String, image: NSImage?) -> NSMenuItem {
        let title = ["zh-Hans": "通过 Oink Drop 发送…", "zh-Hant": "透過 Oink Drop 傳送…"][language] ?? "Send with Oink Drop…"
        let item = NSMenuItem(title: title, action: #selector(oinkDrop(_:)), keyEquivalent: "")
        item.image = image
        return item
    }

    override func menu(for menuKind: FIMenuKind) -> NSMenu? {
        menuDestination = nil
        menuSelection = nil
        guard menuKind == .contextualMenuForContainer || menuKind == .contextualMenuForItems else { return nil }
        let controller = FIFinderSyncController.default()
        let selected = menuKind == .contextualMenuForItems ? controller.selectedItemURLs() : nil
        let prefs = preferences
        let language = prefs["language"] as? String ?? "en"
        let menu = NSMenu()
        menu.autoenablesItems = false
        if let paths = dropSelection(selected) {
            menuSelection = paths
            let item = Self.makeDropMenuItem(language: language, image: pasteMenuImage())
            item.target = self
            menu.addItem(item)
        }
        if prefs["enabled"] as? Bool == true,
           let target = pasteDestination(container: menuKind == .contextualMenuForContainer,
                                         targeted: controller.targetedURL(), selected: selected) {
            menuDestination = target
            let title = ["zh-Hans": "粘贴为文件", "zh-Hant": "貼上為檔案", "ja": "ファイルとして貼り付け", "ko": "파일로 붙여넣기", "pt-BR": "Colar como arquivo"][language] ?? "Paste as File"
            let item = Self.makePasteAsFileMenuItem(title: title, image: pasteMenuImage())
            item.target = self
            // A menu offering Drop must not inspect even the general board's
            // types. Defer the Paste check there until the Paste action itself.
            item.isEnabled = menuSelection != nil || canPaste()
            menu.addItem(item)
        }
        return menu.items.isEmpty ? nil : menu
    }

    private func canPaste() -> Bool {
        // Inspect types only. Never render delayed remote clipboard formats.
        NSPasteboard.general.types?.contains { type in
            ["public.file-url", "public.utf8-plain-text", "public.utf16-plain-text", "public.utf16-external-plain-text",
             "NSStringPboardType", "public.rtf", "NSRTFPboardType", "public.html", "NSHTMLPboardType", "NSTIFFPboardType",
             "NSFilesPromisePboardType", "com.apple.pasteboard.promised-file-url"].contains(type.rawValue)
            || UTType(type.rawValue)?.conforms(to: .image) == true
        } == true
    }

    private func pasteMenuImage() -> NSImage? {
        let appearance = NSApp?.effectiveAppearance ?? NSAppearance(named: .aqua)
        let dark = appearance?.bestMatch(from: [.aqua, .darkAqua]) == .darkAqua
        let name = dark ? "OinkPasteMenuDark" : "OinkPasteMenu"
        return NSImage(named: name)
    }
    // Finder proxies the menu across processes and sends a new NSMenuItem:
    // representedObject is nil in real Finder on macOS 26.6.2. Use the menu's
    // snapshot, not a later selection or the container behind the selection.
    @objc private func oinkDrop(_ sender: NSMenuItem) {
        guard let paths = menuSelection else { return }
        submit(.drop(paths: paths))
    }
    @objc private func pasteAsFile(_ sender: NSMenuItem) {
        guard let destination = menuDestination, canPaste() else { return }
        submit(.pasteAsFile(directory: destination.path))
    }
    private func submit(_ action: FinderRequest.Action) {
        menuDestination = nil
        menuSelection = nil
        // NSWorkspace explicitly ignores argv from sandboxed callers. A bare
        // launch therefore consumes one-shot action requests from the existing
        // App Group; no clipboard bytes or file payloads use this mailbox.
        // https://developer.apple.com/documentation/appkit/nsworkspace/openconfiguration/arguments
        guard let inbox = pasteRequestDirectory() else { return }
        let request = inbox.appendingPathComponent(UUID().uuidString + ".json")
        do {
            try FileManager.default.createDirectory(at: inbox, withIntermediateDirectories: true)
            try JSONEncoder().encode(FinderRequest(action)).write(to: request, options: .atomic)
        } catch { NSLog("Oink Finder request failed"); return }
        let outer = Bundle.main.bundleURL.deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
        let helper = outer.appendingPathComponent("Contents/Helpers/OinkPaste.app")
        let config = NSWorkspace.OpenConfiguration()
        config.createsNewApplicationInstance = true
        config.activates = false
        config.allowsRunningApplicationSubstitution = false
        NSWorkspace.shared.openApplication(at: helper, configuration: config) { _, error in
            if error != nil {
                try? FileManager.default.removeItem(at: request)
                NSLog("Oink Finder helper failed")
            }
        }
    }
}
