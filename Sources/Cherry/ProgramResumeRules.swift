import Darwin
import Foundation

/// Which reported resume commands (`ProgramResume`, OSC 7577) Cherry runs by
/// itself when a tab the system ended comes back (a restart or log out of
/// the Mac, a lost holder), as Rex's trust rules decide it
/// (https://www.superlogical.com/rex/docs/customize/resume-rules): the
/// program's report is not trusted, the rules are. A command no rule trusts
/// still comes back with Resume, for the user to run.
///
/// A rule is the start of the command (`command`), the flags the program
/// may be started with and whether each comes back (`flags`; nil: nothing
/// may follow the command, and how the program was started is never read
/// for flags), and the directories it may be resumed in (`directories`;
/// empty: any). Cherry also checks that the process that reported is the
/// program the command starts (`claude` and `/opt/homebrew/bin/claude`
/// count as `claude`, so does `node /opt/homebrew/bin/claude`), and that
/// nothing other than a shell runs it (a sandbox would be left out).
struct ProgramResumeRule: Equatable, Sendable {
    /// One element of a rule's command after the program.
    enum Element: Equatable, Sendable {
        /// Any one of these strings.
        case literal([String])
        /// A UUID.
        case uuid
        /// 1 to 128 letters, digits and underscores.
        case id
        /// An absolute path inside this directory (`~` is the home
        /// folder), not the directory itself, with no `..`; checked again
        /// after following links.
        case under(String)
    }

    enum FlagValues: Equatable, Sendable {
        /// None.
        case none
        /// The next argument, even one that starts with `-`.
        case one
        /// The next argument, unless it starts with `-`.
        case optional
        /// Every argument up to the next one that starts with `-`.
        case many
    }

    struct Flag: Equatable, Sendable {
        /// Whether it comes back when the program resumes.
        var keep: Bool
        var values: FlagValues = .none
    }

    /// The rule's name: its program's, for a built-in rule.
    var name: String
    /// The program (a bare name, which matches only that name, or an
    /// absolute path) and its arguments.
    var program: String
    var command: [Element]
    var flags: [String: Flag]?
    var directories: [String] = []
}

/// Why a reported command is not resumed by itself, as Rex names it.
enum ProgramResumeUntrustedReason: String, Equatable, Sendable, Error {
    /// Automatic resume is off.
    case off
    /// No rule names the command.
    case noRule = "no_rule"
    /// The process that reported is not the program the command starts.
    case programDiffers = "program_differs"
    /// Something other than a shell runs the program.
    case wrapped
    /// The program was started with a flag the rule does not list.
    case flagNotListed = "flag_not_listed"
    /// A flag's values do not fit the rule.
    case flagValue = "flag_value"
    /// The command's flags are not the ones the rule keeps.
    case flagsDiffer = "flags_differ"
    /// It would resume outside the rule's directories.
    case dirNotAllowed = "dir_not_allowed"
    /// How the program was started could not be read.
    case launchUnreadable = "launch_unreadable"
    /// Cherry resumed it by itself once already, and it ended again soon
    /// after.
    case alreadyTried = "already_tried"

    /// Why, as Resume's help says it.
    var explanation: String {
        switch self {
        case .off: "Resuming programs after a restart is off in Settings › Sessions."
        case .noRule: "No resume rule in Settings › Sessions trusts this command."
        case .programDiffers: "The process that reported it is not the program it starts."
        case .wrapped: "The program ran under another program that is not a shell."
        case .flagNotListed: "The program was started with a flag its resume rule does not list."
        case .flagValue: "A flag's values do not fit its resume rule."
        case .flagsDiffer: "Its flags are not the ones its resume rule keeps."
        case .dirNotAllowed: "It ran outside the folders its resume rule allows."
        case .launchUnreadable: "Cherry could not read how the program was started."
        case .alreadyTried: "Cherry resumed it once already, and it ended again right after."
        }
    }
}

enum ProgramResumeTrust: Equatable, Sendable {
    /// Trusted by the rule of this name.
    case trusted(rule: String)
    case untrusted(ProgramResumeUntrustedReason)

    var isTrusted: Bool {
        if case .trusted = self { true } else { false }
    }
}

/// The rules in force (Settings › Sessions › Resume Programs): the built-in
/// ones the user left on, then the user's own.
struct ProgramResumeRules: Equatable, Sendable {
    var rules: [ProgramResumeRule]
    /// The built-in rules the user left on, by name, which also decide
    /// whether an agent tab's conversation resumes by itself (`trustsAgent`).
    var builtIns: Set<String>
    /// The home folder `~` stands for.
    var home: String = NSHomeDirectory()

    /// Nothing resumes by itself.
    static let none = ProgramResumeRules(rules: [], builtIns: [])

    /// The programs that run other programs as their script, so
    /// `node /opt/homebrew/bin/claude` counts as `claude`.
    static let interpreters: Set<String> = ["node", "bun", "deno", "python", "python3", "ruby", "perl"]
    /// The shells a program may run under (a login shell's name starts with
    /// `-`).
    static let shells: Set<String> = [
        "bash", "zsh", "fish", "nu", "sh", "ash", "dash", "ksh", "mksh", "oksh", "pdksh", "yash", "tcsh", "csh",
    ]

    /// Whether an agent tab's own conversation (`AgentConversation`, which
    /// Cherry found itself, resumed with the tab's own command) resumes by
    /// itself: while the built-in rule of its CLI is on.
    func trustsAgent(_ cli: AgentLaunch.CLI) -> Bool {
        switch cli {
        case .claudeCode: builtIns.contains("claude")
        case .codex: builtIns.contains("codex")
        case .pi: false
        }
    }

    /// Whether `resume` may run without asking, and by which rule.
    func trust(_ resume: ProgramResume) -> ProgramResumeTrust {
        var best: ProgramResumeUntrustedReason?
        for rule in rules {
            switch Self.check(resume, against: rule, home: home) {
            case .trusted:
                return .trusted(rule: rule.name)
            case .untrusted(let reason):
                // A rule that named the command says why better than none.
                if best == nil || best == .noRule { best = reason }
            }
        }
        return .untrusted(rules.isEmpty ? .off : best ?? .noRule)
    }

    static func check(_ resume: ProgramResume, against rule: ProgramResumeRule, home: String) -> ProgramResumeTrust {
        let argv = resume.argv
        guard let program = argv.first, program == expand(rule.program, home: home),
              argv.count > rule.command.count
        else { return .untrusted(.noRule) }
        for (element, argument) in zip(rule.command, argv.dropFirst()) {
            guard matches(element, argument, home: home) else { return .untrusted(.noRule) }
        }
        let tail = Array(argv.dropFirst(1 + rule.command.count))
        if rule.flags == nil, !tail.isEmpty { return .untrusted(.noRule) }

        guard let launch = resume.launch, let started = launch.first else { return .untrusted(.launchUnreadable) }
        // The process is the program: its own name, or an interpreter's
        // script of that name.
        let name = (program as NSString).lastPathComponent
        var launchTail = Array(launch.dropFirst())
        if baseName(started) != name {
            guard interpreters.contains(baseName(started)), let script = launchTail.first,
                  baseName(script) == name
            else { return .untrusted(.programDiffers) }
            launchTail.removeFirst()
        }
        if resume.parents.contains(where: { !shells.contains(baseName($0)) }) {
            return .untrusted(.wrapped)
        }
        if let flags = rule.flags {
            let kept: [[String]]
            switch parse(launchTail, flags: flags, positionals: true) {
            case .failure(let reason): return .untrusted(reason)
            case .success(let parsed): kept = parsed.filter { flags[$0[0]]?.keep == true }
            }
            switch parse(tail, flags: flags, positionals: false) {
            case .failure: return .untrusted(.flagsDiffer)
            case .success(let reported):
                guard reported == kept else { return .untrusted(.flagsDiffer) }
            }
        }
        if !rule.directories.isEmpty {
            guard let cwd = resume.cwd,
                  rule.directories.contains(where: { directory in
                      let directory = expand(directory, home: home)
                      return isInside(cwd, directory, allowingItself: true)
                          || resolved(directory).map { isInside(cwd, $0, allowingItself: true) } == true
                  })
            else { return .untrusted(.dirNotAllowed) }
        }
        return .trusted(rule: rule.name)
    }

    /// The flags of `arguments`, each as its name and values, in order.
    /// Arguments that are no flag or flag value (a prompt) are left out
    /// when `positionals`, else they fail; so is anything after `--`.
    private static func parse(
        _ arguments: [String], flags: [String: ProgramResumeRule.Flag], positionals: Bool
    ) -> Result<[[String]], ProgramResumeUntrustedReason> {
        var parsed: [[String]] = []
        var index = 0
        while index < arguments.count {
            let argument = arguments[index]
            index += 1
            if argument == "--" {
                return positionals ? .success(parsed) : .failure(.flagsDiffer)
            }
            guard argument.hasPrefix("-"), argument != "-" else {
                if positionals { continue }
                return .failure(.flagsDiffer)
            }
            var name = argument
            var inline: String?
            if argument.hasPrefix("--"), let equals = argument.firstIndex(of: "=") {
                name = String(argument[..<equals])
                inline = String(argument[argument.index(after: equals)...])
            }
            guard let flag = flags[name] else { return .failure(.flagNotListed) }
            var values: [String] = []
            switch flag.values {
            case .none:
                if inline != nil { return .failure(.flagValue) }
            case .one:
                if let inline {
                    values = [inline]
                } else if index < arguments.count {
                    values = [arguments[index]]
                    index += 1
                } else {
                    return .failure(.flagValue)
                }
            case .optional:
                if let inline {
                    values = [inline]
                } else if index < arguments.count, !arguments[index].hasPrefix("-") {
                    values = [arguments[index]]
                    index += 1
                }
            case .many:
                if let inline { values = [inline] }
                while index < arguments.count, !arguments[index].hasPrefix("-") {
                    values.append(arguments[index])
                    index += 1
                }
            }
            parsed.append([name] + values)
        }
        return .success(parsed)
    }

    private static func matches(_ element: ProgramResumeRule.Element, _ argument: String, home: String) -> Bool {
        switch element {
        case .literal(let options):
            return options.contains(argument)
        case .uuid:
            return UUID(uuidString: argument) != nil && argument.count == 36
        case .id:
            return (1...128).contains(argument.count)
                && argument.unicodeScalars.allSatisfy { $0.isASCII && (CharacterSet.alphanumerics.contains($0) || $0 == "_") }
        case .under(let directory):
            let directory = expand(directory, home: home)
            // As text, against the folder as written or as its links lead
            // (a home folder under /tmp is /private/tmp to its programs).
            guard isInside(argument, directory, allowingItself: false)
                || resolved(directory).map({ isInside(argument, $0, allowingItself: false) }) == true
            else { return false }
            // Again after following links: the file must still be inside.
            guard let path = resolved(argument), let directory = resolved(directory) else { return false }
            return isInside(path, directory, allowingItself: false)
        }
    }

    /// `path` with its links followed (`realpath` of the deepest part that
    /// exists, the rest as it is), not `resolvingSymlinksInPath`, which
    /// drops `/private` only from paths that exist. Nil when a part that
    /// is there cannot be followed (a link to nothing, a loop).
    static func resolved(_ path: String) -> String? {
        var existing = path
        var rest: [String] = []
        while existing != "/", !existing.isEmpty {
            if let real = realpath(existing, nil) {
                defer { free(real) }
                let base = String(cString: real)
                return rest.isEmpty ? base : (base == "/" ? "" : base) + "/" + rest.reversed().joined(separator: "/")
            }
            var info = stat()
            if lstat(existing, &info) == 0 { return nil }
            rest.append((existing as NSString).lastPathComponent)
            existing = (existing as NSString).deletingLastPathComponent
        }
        return path
    }

    /// Whether absolute `path` is inside `directory`, compared as text,
    /// with no `.` or `..` component.
    static func isInside(_ path: String, _ directory: String, allowingItself: Bool) -> Bool {
        guard path.hasPrefix("/"), directory.hasPrefix("/"),
              !path.split(separator: "/").contains(where: { $0 == ".." || $0 == "." })
        else { return false }
        let directory = directory.count > 1 && directory.hasSuffix("/") ? String(directory.dropLast()) : directory
        if path == directory { return allowingItself }
        return path.hasPrefix(directory == "/" ? "/" : directory + "/")
    }

    static func expand(_ path: String, home: String) -> String {
        if path == "~" { return home }
        if path.hasPrefix("~/") { return home + path.dropFirst() }
        return path
    }

    private static func baseName(_ path: String) -> String {
        let name = (path as NSString).lastPathComponent
        return name.hasPrefix("-") ? String(name.dropFirst()) : name
    }
}

// MARK: - Built-in rules

extension ProgramResumeRule {
    /// The rules Cherry ships, on unless the user turns one off: Rex's.
    static let builtIns: [ProgramResumeRule] = [claude, codex, opencode]

    /// Claude Code: `claude --resume <uuid>`, with the flags that shape a
    /// session (`--model`, `--permission-mode`, …) kept and those that pick
    /// a session or start a task (`--continue`, …) dropped, since `--resume`
    /// does that. A Claude Code started with `--print`, or with a flag not
    /// listed here, is not resumed.
    static let claude = ProgramResumeRule(
        name: "claude",
        program: "claude",
        command: [.literal(["--resume"]), .uuid],
        flags: {
            var flags: [String: Flag] = [:]
            for name in [
                "--dangerously-skip-permissions", "--allow-dangerously-skip-permissions", "--strict-mcp-config",
                "--verbose", "--ide", "--chrome", "--no-chrome", "--disable-slash-commands",
            ] {
                flags[name] = Flag(keep: true)
            }
            for name in [
                "--model", "--permission-mode", "--settings", "--setting-sources", "--append-system-prompt",
                "--system-prompt", "--fallback-model", "--agent", "--agents", "--permission-prompt-tool",
                "--plugin-dir", "--effort",
            ] {
                flags[name] = Flag(keep: true, values: .one)
            }
            for name in [
                "--add-dir", "--allowedTools", "--allowed-tools", "--disallowedTools", "--disallowed-tools",
                "--tools", "--mcp-config", "--betas",
            ] {
                flags[name] = Flag(keep: true, values: .many)
            }
            for name in ["--debug", "-d"] {
                flags[name] = Flag(keep: true, values: .optional)
            }
            for name in ["--continue", "-c", "--fork-session"] {
                flags[name] = Flag(keep: false)
            }
            for name in ["--resume", "-r", "--from-pr"] {
                flags[name] = Flag(keep: false, values: .optional)
            }
            for name in ["--session-id", "--name", "-n"] {
                flags[name] = Flag(keep: false, values: .one)
            }
            return flags
        }()
    )

    /// Codex: `codex resume <uuid>`, nothing after it.
    static let codex = ProgramResumeRule(name: "codex", program: "codex", command: [.literal(["resume"]), .uuid])

    /// OpenCode: `opencode --session <id>`, nothing after it.
    static let opencode = ProgramResumeRule(
        name: "opencode", program: "opencode", command: [.literal(["--session"]), .id]
    )

    /// The command as Settings shows it: `claude --resume <uuid>`.
    var commandText: String {
        ([program] + command.map(\.text)).joined(separator: " ")
    }
}

extension ProgramResumeRule.Element {
    var text: String {
        switch self {
        case .literal(let options): options.joined(separator: "|")
        case .uuid: "<uuid>"
        case .id: "<id>"
        case .under(let directory): "<path under \(directory)>"
        }
    }
}

// MARK: - Settings

/// What Settings › Sessions › Resume Programs keeps besides its switch
/// (`TerminalSettings.resumeRules`, saved as JSON at `sessions.resume.rules`):
/// the built-in rules turned off, and the user's own rules.
struct ProgramResumeRuleSettings: Codable, Equatable, Sendable {
    var disabledBuiltIns: [String] = []
    var custom: [CustomProgramResumeRule] = []

    /// The rules in force with these settings; none while `automatic` is
    /// off.
    func rules(automatic: Bool, home: String = NSHomeDirectory()) -> ProgramResumeRules {
        guard automatic else { return .none }
        let builtIns = ProgramResumeRule.builtIns.filter { !disabledBuiltIns.contains($0.name) }
        return ProgramResumeRules(
            rules: builtIns + custom.compactMap { $0.enabled ? $0.rule : nil },
            builtIns: Set(builtIns.map(\.name)),
            home: home
        )
    }
}

/// A rule the user wrote: its command as text, such as
/// `nvim -S <path under ~/.local/state/nvim/sessions>` (`<uuid>`, `<id>`,
/// `<path under DIR>`, and `a|b` for either), with nothing after it, and
/// the directories it may resume in.
struct CustomProgramResumeRule: Codable, Equatable, Identifiable, Sendable {
    var id = UUID()
    var command: String
    var directories: [String] = []
    var enabled = true

    /// Nil when `command` is not a rule (`problem` says why).
    var rule: ProgramResumeRule? {
        guard case .success(let rule) = Self.parse(command, directories: directories) else { return nil }
        return rule
    }

    var problem: String? {
        guard case .failure(let problem) = Self.parse(command, directories: directories) else { return nil }
        return problem.message
    }

    struct Problem: Error, Equatable {
        var message: String
    }

    static func parse(_ text: String, directories: [String]) -> Result<ProgramResumeRule, Problem> {
        var words: [String] = []
        var rest = Substring(text.trimmingCharacters(in: .whitespaces))
        while !rest.isEmpty {
            if rest.hasPrefix("<") {
                guard let end = rest.firstIndex(of: ">") else { return .failure(Problem(message: "A < has no >.")) }
                words.append(String(rest[...end]))
                rest = rest[rest.index(after: end)...]
            } else {
                let end = rest.firstIndex(where: \.isWhitespace) ?? rest.endIndex
                words.append(String(rest[..<end]))
                rest = rest[end...]
            }
            rest = rest.drop(while: \.isWhitespace)
        }
        guard let program = words.first, !program.hasPrefix("<"), !program.contains("|") else {
            return .failure(Problem(message: "Start with the program's name."))
        }
        guard program.contains("/") ? program.hasPrefix("/") || program.hasPrefix("~/") : !program.hasPrefix("-")
        else { return .failure(Problem(message: "The program is a name or an absolute path.")) }
        var elements: [ProgramResumeRule.Element] = []
        for word in words.dropFirst() {
            switch word {
            case "<uuid>": elements.append(.uuid)
            case "<id>": elements.append(.id)
            default:
                if word.hasPrefix("<path under "), word.hasSuffix(">") {
                    let directory = word.dropFirst("<path under ".count).dropLast()
                        .trimmingCharacters(in: .whitespaces)
                    guard directory.hasPrefix("/") || directory.hasPrefix("~/") else {
                        return .failure(Problem(message: "<path under …> takes an absolute folder or one in ~/."))
                    }
                    elements.append(.under(directory))
                } else if word.hasPrefix("<") {
                    return .failure(Problem(message: "\(word) is not <uuid>, <id> or <path under FOLDER>."))
                } else {
                    let options = word.split(separator: "|", omittingEmptySubsequences: false).map(String.init)
                    guard !options.contains(where: \.isEmpty) else {
                        return .failure(Problem(message: "\(word) has an empty choice."))
                    }
                    elements.append(.literal(options))
                }
            }
        }
        let directories = directories.map { $0.trimmingCharacters(in: .whitespaces) }.filter { !$0.isEmpty }
        if let directory = directories.first(where: { !($0.hasPrefix("/") || $0 == "~" || $0.hasPrefix("~/")) }) {
            return .failure(Problem(message: "\(directory) is not an absolute folder or one in ~/."))
        }
        let name = (program as NSString).lastPathComponent
        return .success(ProgramResumeRule(
            name: name, program: program, command: elements, flags: nil, directories: directories
        ))
    }
}
