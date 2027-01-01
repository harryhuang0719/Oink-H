import AppKit

@main struct MenuIconTests {
    static func main() {
        let image = NSImage(size: NSSize(width: 16, height: 16))
        let item = OinkFinderSync.makePasteAsFileMenuItem(title: "Paste as File", image: image)
        precondition(item.title == "Paste as File")
        precondition(item.image === image, "Paste as File menu item must carry the Oink mark")
        let drop = OinkFinderSync.makeDropMenuItem(language: "en", image: image)
        precondition(drop.image === image && drop.title == "Send with Oink Drop…")
        precondition(drop.action != nil && drop.action != item.action)
        precondition(OinkFinderSync.makeDropMenuItem(language: "zh-Hans", image: nil).title == "通过 Oink Drop 发送…")
        print("Finder menu items have distinct actions and the Oink mark")
    }
}
