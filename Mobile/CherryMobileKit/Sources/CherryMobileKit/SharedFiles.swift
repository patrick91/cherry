import Foundation

/// Pictures and PDFs an agent shows its user by naming them: a Markdown
/// image, a path in its message, `cherry preview`, a screenshot a tool
/// saved. The phone reads each from the Mac (`MacConnection.file`, `cherry
/// host file`), which hands over only a picture or PDF the session's
/// conversation names, so the paths found here are the forms it matches:
/// absolute, `~/…`, or relative to the session's folder.
public enum SharedFiles {
    /// The file types shown, by extension.
    static let extensions: Set<String> = ["png", "jpg", "jpeg", "gif", "webp", "heic", "pdf"]

    /// The most files one entry or tool run shows.
    public static let maxShown = 4

    /// A tool's result names files to show only when it names at most this
    /// many: a listing of a folder of pictures is not a picture shown.
    static let maxInResult = 2

    /// The paths an agent's message or a run of tool calls names, as the
    /// Mac's `cherry host file` takes them, in order, each once, at most
    /// `maxShown`. Relative ones are joined to `directory` (left out without
    /// one). The user's own messages show their files already.
    public static func paths(in entries: [TranscriptEntry], directory: String?) -> [String] {
        var found: [String] = []
        for entry in entries {
            switch entry.kind {
            case .assistant:
                found += paths(in: entry.text ?? "", directory: directory)
            case .tool, .toolResult:
                found += paths(in: entry.summary ?? "", directory: directory)
                let inResult = paths(in: entry.result ?? "", directory: directory)
                if inResult.count <= maxInResult { found += inResult }
            case .user, .note, .unknown:
                break
            }
        }
        var seen = Set<String>()
        return Array(found.filter { seen.insert($0).inserted }.prefix(maxShown))
    }

    /// The paths of pictures and PDFs `text` names.
    public static func paths(in text: String, directory: String?) -> [String] {
        // Words end at spaces and at what wraps a path in Markdown, code or
        // a sentence; a path with a space in it is not found.
        let separators = CharacterSet.whitespacesAndNewlines.union(CharacterSet(charactersIn: "`()[]<>\"'{},;|="))
        var paths: [String] = []
        for word in text.components(separatedBy: separators) {
            var word = Substring(word)
            while let last = word.last, ".:!?*".contains(last) { word = word.dropLast() }
            while word.first == "*" { word = word.dropFirst() }
            if let path = path(String(word), directory: directory) { paths.append(path) }
        }
        return paths
    }

    /// `word` as a path to ask the Mac for, when it is one of a picture or
    /// PDF.
    static func path(_ word: String, directory: String?) -> String? {
        var word = word
        if word.lowercased().hasPrefix("file://") {
            // `file:///path` or `file://host/path`.
            let rest = word.dropFirst("file://".count)
            guard let slash = rest.firstIndex(of: "/") else { return nil }
            word = String(rest[slash...]).removingPercentEncoding ?? String(rest[slash...])
        } else if word.contains("://") || word.hasPrefix("@") {
            return nil
        }
        let ext = (word as NSString).pathExtension.lowercased()
        guard extensions.contains(ext), (word as NSString).lastPathComponent.count > ext.count + 1 else { return nil }
        guard !word.split(separator: "/").contains("..") else { return nil }
        if word.hasPrefix("/") || word.hasPrefix("~/") { return word }
        guard let directory, !directory.isEmpty else { return nil }
        let relative = word.hasPrefix("./") ? String(word.dropFirst(2)) : word
        guard !relative.isEmpty, !relative.hasPrefix("~") else { return nil }
        return directory.hasSuffix("/") ? directory + relative : directory + "/" + relative
    }

    /// Whether the file at `path` is a PDF, by its name.
    public static func isPDF(_ path: String) -> Bool {
        (path as NSString).pathExtension.lowercased() == "pdf"
    }
}
