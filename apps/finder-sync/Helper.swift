import Foundation

@main struct OinkPasteHelper {
    static func main() {
        guard let inbox = pasteRequestDirectory(),
              let requests = try? FileManager.default.contentsOfDirectory(at: inbox, includingPropertiesForKeys: nil) else { return }
        let outer = Bundle.main.bundleURL.deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
        let agent = outer.appendingPathComponent("Contents/MacOS/oink-agent")
        for request in requests where request.pathExtension == "json" {
            let claimed = inbox.appendingPathComponent(UUID().uuidString + ".claimed")
            // Atomic rename claims an action across simultaneous helper launches.
            // Remove it before spawning the CLI: interrupted clicks never replay.
            do { try FileManager.default.moveItem(at: request, to: claimed) } catch { continue }
            let arguments = readArguments(claimed)
            try? FileManager.default.removeItem(at: claimed)
            guard let arguments else { continue }
            let process = Process()
            process.executableURL = agent
            process.arguments = arguments
            do {
                try process.run()
                process.waitUntilExit()
                if process.terminationStatus != 0 { NSLog("Oink Finder action failed: status=%d", process.terminationStatus) }
            } catch { NSLog("Oink Finder action launch failed") }
        }
    }

    private static func readArguments(_ claimed: URL) -> [String]? {
        guard let attrs = try? claimed.resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey, .fileSizeKey]),
              attrs.isRegularFile == true, attrs.isSymbolicLink == false,
              let size = attrs.fileSize, size <= FinderRequest.maxEncodedBytes,
              let bytes = try? Data(contentsOf: claimed),
              let value = try? JSONDecoder().decode(FinderRequest.self, from: bytes) else { return nil }
        return value.arguments
    }
}
