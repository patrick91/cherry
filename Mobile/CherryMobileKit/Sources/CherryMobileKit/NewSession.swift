import Foundation

/// What a session the phone starts runs: an agent CLI, or the login shell.
public enum NewSessionProgram: String, CaseIterable, Hashable, Sendable, Identifiable {
    case claude
    case codex
    case pi
    case amp
    case terminal

    public var id: String { rawValue }

    /// As the Mac's Cherry names it (its agent presets): the session's
    /// `cherry.agent` tag, and the name the inbox shows.
    public var name: String {
        switch self {
        case .claude: "Claude"
        case .codex: "Codex"
        case .pi: "Pi"
        case .amp: "Amp"
        case .terminal: "Terminal"
        }
    }

    /// The command the Mac's login shell runs; nil for the shell itself.
    var command: String? {
        switch self {
        case .claude: "claude"
        case .codex: "codex"
        case .pi: "pi"
        case .amp: "amp"
        case .terminal: nil
        }
    }

    /// Whether it starts with a first message given on its command line
    /// (`claude 'message'`). Amp's interactive mode takes none, and a
    /// shell's would be a command, so those start empty.
    public var takesFirstMessage: Bool {
        switch self {
        case .claude, .codex, .pi: true
        case .amp, .terminal: false
        }
    }
}

/// A session to start on a Mac, as a new tab in a project on the Mac
/// would: an agent or a shell in the project's folder.
public struct NewSession: Hashable, Sendable {
    /// The folder on the Mac: absolute, `~` or `~/…`.
    public var folder: String
    public var program: NewSessionProgram
    /// The agent's first message; ignored unless `program.takesFirstMessage`.
    public var message: String
    /// The grid it starts at; the Mac's window resizes it once it shows it.
    public var size: TerminalSize

    public init(
        folder: String,
        program: NewSessionProgram,
        message: String = "",
        size: TerminalSize = NewSession.defaultSize
    ) {
        self.folder = folder
        self.program = program
        self.message = message
        self.size = size
    }

    public static let defaultSize = TerminalSize(columns: 120, rows: 40)
}

/// The host's `Create` for a `NewSession` (`ClientMessage::Create`): made
/// so the Mac's Cherry takes the session for one of its own tabs (its
/// owner and `cherry.*` tags), lists it in Background Sessions, and the
/// inbox files it under its project.
struct NewSessionLaunch: Equatable, Sendable {
    /// The Mac app's sessions' owner (its app identity's data folder).
    static let owner = "Cherry"
    /// Session names are kept to this many characters.
    static let maxNameCharacters = 80

    var requestID: String
    var name: String
    var cwd: String
    var command: [String]
    var cols: Int
    var rows: Int
    var owner: String
    var tags: [String: String]

    init(_ new: NewSession, requestID: UUID = UUID(), tabID: UUID = UUID()) {
        let program = new.program
        let message = program.takesFirstMessage
            ? new.message.trimmingCharacters(in: .whitespacesAndNewlines)
            : ""
        self.requestID = requestID.uuidString.lowercased()
        name = Self.name(message: message, program: program)
        let folder = new.folder.trimmingCharacters(in: .whitespacesAndNewlines)
        cwd = folder.isEmpty ? "~" : folder
        command = Self.command(program: program, message: message)
        cols = new.size.columns
        rows = new.size.rows
        owner = Self.owner
        var tags = [
            SessionMapping.Tag.tab: tabID.uuidString,
            SessionMapping.Tag.kind: program == .terminal ? "terminal" : "agent",
            SessionMapping.Tag.launch: self.requestID,
        ]
        if program != .terminal { tags[SessionMapping.Tag.agent] = program.name }
        // The Mac's Cherry tags a session with its project's folder, which
        // is absolute; the home folder is its own place (Home), untagged.
        if cwd.hasPrefix("/") { tags[SessionMapping.Tag.project] = cwd }
        self.tags = tags
    }

    /// The first line of the message (not the paths of its files), else
    /// the program's name.
    static func name(message: String, program: NewSessionProgram) -> String {
        let line = Attachments.split(message).text.split(whereSeparator: \.isNewline).first.map(String.init)?
            .trimmingCharacters(in: .whitespaces) ?? ""
        guard !line.isEmpty else { return program.name }
        return line.count > maxNameCharacters
            ? String(line.prefix(maxNameCharacters - 1)) + "…"
            : line
    }

    /// The user's login shell (`$SHELL`, which the host always sets) runs
    /// the agent as the Mac app's tabs do (`shell -l -i -c "exec …"`), so it
    /// finds the CLI on the PATH the user's startup files set. The words
    /// are single-quoted (`ShellQuote`), which zsh, bash and fish read
    /// alike, and reach `/bin/sh` as an argument, never in its script. A
    /// terminal is the host's own login shell (no command).
    static func command(program: NewSessionProgram, message: String) -> [String] {
        guard let cli = program.command else { return [] }
        var words = [cli]
        if !message.isEmpty {
            // A message that starts with `-` would be read as an option.
            words.append(message.hasPrefix("-") ? " " + message : message)
        }
        let line = "exec " + ShellQuote.command(words)
        return ["/bin/sh", "-c", #"exec "$SHELL" -l -i -c "$1""#, "cherry-mobile", line]
    }
}
