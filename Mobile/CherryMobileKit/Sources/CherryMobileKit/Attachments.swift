import Foundation

/// Files the phone attaches to a message: each goes to the Mac first
/// (`MacConnection.upload`, `cherry host upload`), which keeps it in its
/// user's cache, and the message names it there. Every agent can open a
/// file it is given the path of (Claude Code, Codex, Pi and Amp read
/// images too), and no agent takes a file through its terminal.
public enum Attachments {
    /// The folder `cherry host upload` keeps files under, as its paths show
    /// it on a Mac (`~/Library/Caches/cherry-host/uploads/<uuid>/<name>`).
    static let uploadsMarker = "/cherry-host/uploads/"

    /// The longest name kept, in bytes (`upload.rs`'s `MAX_NAME_BYTES`).
    static let maxNameBytes = 120

    /// `name` as the Mac's gateway takes it (`upload_name` in gateway.rs):
    /// ASCII letters, digits and `.-_`, anything else `_`, never first `.`
    /// or `-`; `file` when nothing is left. No spaces, so a path in a
    /// message is one word.
    public static func uploadName(_ name: String) -> String {
        let cleaned = String(name.unicodeScalars.map { scalar -> Character in
            let ascii = scalar.isASCII && (CharacterSet.alphanumerics.contains(scalar) || ".-_".unicodeScalars.contains(scalar))
            return ascii ? Character(scalar) : "_"
        })
        let trimmed = cleaned.drop { $0 == "." || $0 == "-" }
        var kept = ""
        for character in trimmed {
            guard kept.utf8.count + character.utf8.count <= maxNameBytes else { break }
            kept.append(character)
        }
        return kept.allSatisfy({ $0 == "_" }) ? "file" : kept
    }

    /// The message an agent gets: what was written, then the path of each
    /// file on the Mac, one a line.
    public static func message(_ text: String, paths: [String]) -> String {
        let text = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !paths.isEmpty else { return text }
        let files = paths.joined(separator: "\n")
        return text.isEmpty ? files : text + "\n\n" + files
    }

    /// A message as `message(_:paths:)` made it: its text, and the paths on
    /// the Mac of the files it attached (lines that are only an upload's
    /// path).
    public static func split(_ message: String) -> (text: String, files: [String]) {
        var lines: [Substring] = []
        var files: [String] = []
        for line in message.split(separator: "\n", omittingEmptySubsequences: false) {
            let word = line.trimmingCharacters(in: .whitespaces)
            if word.hasPrefix("/"), word.contains(uploadsMarker), !word.contains(" ") {
                files.append(word)
            } else {
                lines.append(line)
            }
        }
        guard !files.isEmpty else { return (message, []) }
        let text = lines.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines)
        return (text, files)
    }
}

extension TranscriptEntry {
    /// When it was written, from its `time` (ISO 8601, with or without
    /// fractions of a second).
    public var date: Date? {
        guard let time else { return nil }
        return Self.isoWithFractions.date(from: time) ?? Self.iso.date(from: time)
    }

    nonisolated(unsafe) private static let isoWithFractions: ISO8601DateFormatter = {
        let formatter = ISO8601DateFormatter()
        formatter.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        return formatter
    }()

    nonisolated(unsafe) private static let iso = ISO8601DateFormatter()
}

/// When a conversation shows the time above a message, as Grok's chat (and
/// Duck's) does: above the first message, and above each that comes more
/// than `pause` after the message before it.
public enum ConversationTimes {
    public static let pause: TimeInterval = 60 * 60

    /// The ids of the messages (your messages and the agent's) to show the
    /// time above.
    public static func shown(in entries: [TranscriptEntry]) -> Set<String> {
        var shown: Set<String> = []
        var previous: Date?
        for entry in entries where entry.kind == .user || entry.kind == .assistant {
            guard let date = entry.date else { continue }
            if previous.map({ date.timeIntervalSince($0) > pause }) ?? true {
                shown.insert(entry.id)
            }
            previous = date
        }
        return shown
    }

    /// The time as it shows above a message: "Today 9:41", "Yesterday
    /// 18:02", the weekday within a week, else the date.
    public static func label(_ date: Date, now: Date = .now, calendar: Calendar = .current) -> String {
        let style = Date.FormatStyle(calendar: calendar, timeZone: calendar.timeZone)
        let time = date.formatted(style.hour().minute())
        let days = calendar.dateComponents([.day], from: calendar.startOfDay(for: date), to: calendar.startOfDay(for: now)).day ?? 0
        let day: String = switch days {
        case 0: "Today"
        case 1: "Yesterday"
        case 2..<7: date.formatted(style.weekday(.wide))
        default: date.formatted(calendar.isDate(date, equalTo: now, toGranularity: .year)
            ? style.day().month(.abbreviated)
            : style.day().month(.abbreviated).year())
        }
        return "\(day) \(time)"
    }
}
