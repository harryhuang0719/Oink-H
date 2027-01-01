import Foundation

func pasteDestination(container: Bool, targeted: URL?, selected: [URL]?) -> URL? {
    if container { return targeted }
    guard let selected, selected.count == 1,
          let values = try? selected[0].resourceValues(forKeys: [.isDirectoryKey, .isRegularFileKey]) else { return nil }
    if values.isDirectory == true { return selected[0] }
    return values.isRegularFile == true ? selected[0].deletingLastPathComponent() : nil
}

// Match the private stage operation's bounds. Do not truncate a selection,
// expand directories, resolve aliases, or touch cloud file contents in Finder.
private let maxSelection = 64
private let maxArgumentBytes = 128 * 1024

private func validDropPaths(_ paths: [String]) -> Bool {
    guard (1...maxSelection).contains(paths.count) else { return false }
    var remaining = maxArgumentBytes
    for path in paths {
        guard path.hasPrefix("/"), !path.utf8.contains(0), path.utf8.count < remaining else { return false }
        let parts = path.split(separator: "/")
        guard !parts.isEmpty, !parts.contains("."), !parts.contains("..") else { return false }
        remaining -= path.utf8.count + 1
    }
    return true
}

func dropSelection(_ selected: [URL]?) -> [String]? {
    guard let selected, (1...maxSelection).contains(selected.count),
          selected.allSatisfy({ url in
              url.isFileURL && (url.host?.isEmpty != false || url.host?.lowercased() == "localhost")
                  && url.user == nil && url.port == nil && url.query == nil && url.fragment == nil
          }) else { return nil }
    let paths = selected.map(\.path)
    return validDropPaths(paths) ? paths : nil
}

struct FinderRequest: Codable {
    enum Action: Codable {
        case pasteAsFile(directory: String)
        case drop(paths: [String])
    }
    let action: Action
    let uptime: TimeInterval
    let created: Date

    init(_ action: Action, uptime: TimeInterval = ProcessInfo.processInfo.systemUptime, created: Date = Date()) {
        self.action = action
        self.uptime = uptime
        self.created = created
    }

    // JSON can escape each control byte as six bytes; leave space for the envelope.
    static let maxEncodedBytes = 6 * maxArgumentBytes + 4096

    // The helper only accepts fresh, explicit actions. Check both clocks so a
    // request cannot become current again after sleep or a subsequent boot.
    var arguments: [String]? {
        let age = ProcessInfo.processInfo.systemUptime - uptime
        guard (0..<60).contains(age), (0..<60).contains(-created.timeIntervalSinceNow) else { return nil }
        switch action {
        case .pasteAsFile(let directory):
            guard directory.hasPrefix("/"), !directory.utf8.contains(0) else { return nil }
            return ["paste-as-file", directory]
        case .drop(let paths):
            guard validDropPaths(paths) else { return nil }
            return ["oink-drop", "--"] + paths
        }
    }
}
func pasteGroupContainer() -> URL? {
    guard let group = Bundle.main.object(forInfoDictionaryKey: "OinkAppGroup") as? String else { return nil }
    return FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: group)
}
func pasteRequestDirectory() -> URL? {
    pasteGroupContainer()?.appendingPathComponent("paste-as-file-requests", isDirectory: true)
}
