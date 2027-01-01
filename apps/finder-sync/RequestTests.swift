import Foundation
@main struct RequestTests {
    static func main() throws {
        let now = ProcessInfo.processInfo.systemUptime
        func roundTrip(_ request: FinderRequest) throws -> [String]? {
            try JSONDecoder().decode(FinderRequest.self, from: JSONEncoder().encode(request)).arguments
        }
        let paste = try roundTrip(FinderRequest(.pasteAsFile(directory: "/folder/日本語")))
        precondition(paste == ["paste-as-file", "/folder/日本語"])
        precondition(FinderRequest(.pasteAsFile(directory: "/old"), uptime: now - 120).arguments == nil)
        precondition(FinderRequest(.pasteAsFile(directory: "/previous-boot"), uptime: now + 120).arguments == nil)
        let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }
        let file = root.appendingPathComponent("selected.txt")
        try Data("selected".utf8).write(to: file)
        precondition(pasteDestination(container: true, targeted: root, selected: [file]) == root)
        precondition(pasteDestination(container: false, targeted: root, selected: [root]) == root)
        precondition(pasteDestination(container: false, targeted: root, selected: [file]) == root,
                     "A single file must paste into its parent directory")
        precondition(pasteDestination(container: false, targeted: root, selected: [file, root]) == nil)
        precondition(pasteDestination(container: false, targeted: root, selected: []) == nil)

        let special = root.appendingPathComponent("-一 ' $;#% \n.txt")
        let selection = dropSelection([file, special, root])
        precondition(selection == [file.path, special.path, root.path])
        let drop = try roundTrip(FinderRequest(.drop(paths: selection!)))
        precondition(drop == ["oink-drop", "--", file.path, special.path, root.path])
        precondition(dropSelection(nil) == nil && dropSelection([]) == nil)
        precondition(dropSelection([file, URL(string: "https://example.invalid/file")!]) == nil)
        precondition(dropSelection([URL(string: "file://remote.example/folder/file")!]) == nil)
        precondition(dropSelection(Array(repeating: root, count: 65)) == nil)
        precondition(FinderRequest(.drop(paths: [file.path]), created: Date(timeIntervalSinceNow: -120)).arguments == nil)
        precondition(FinderRequest(.drop(paths: [file.path]), uptime: now + 120).arguments == nil)
        for paths in [[], ["/"], ["/ok", "relative"], ["/ok", "-flag"], ["/folder/../file"], ["/foo\0bar"],
                      Array(repeating: "/file", count: 65), ["/" + String(repeating: "x", count: 128 * 1024)]] {
            let rejected = try roundTrip(FinderRequest(.drop(paths: paths)))
            precondition(rejected == nil, "Never stage an invalid or partial selection")
        }
        print("Paste as File and Oink Drop Finder request checks passed")
    }
}
