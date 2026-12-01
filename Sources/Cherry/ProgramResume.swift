import CherryControl
import Darwin
import Foundation

/// How a persistent tab's program said to bring it back once its session is
/// gone (OSC 7577 program resume,
/// https://www.superlogical.com/rex/docs/build/program-resume). The holder
/// verifies each report with the session's own token (`OSC7577_TOKEN`),
/// checks its time and that its `pid` is the session's program or below it,
/// and drops the record once that process exited
/// (Host/crates/cherry-host/src/resume.rs); the host reports the one that
/// applies (`HostedSessionInfo.programResume`). The tab keeps the last one
/// and saves it (`WorkspaceSessionRecord.programResume`): a tab the system
/// ended (a restart, a log out, a lost holder) says **Resume**, and its start
/// runs this command (`TerminalSession.programToResume`). The text is the
/// program's: valid UTF-8 without control characters, but untrusted.
struct ProgramResume: Codable, Equatable, Sendable {
    /// The program (a bare name looked up on PATH, or an absolute path) and
    /// its arguments, each passed as one argument, never as shell text.
    var argv: [String]
    /// The absolute directory to start it in, when known.
    var cwd: String?
    /// The program sent `cwd`: it is not resumed once that directory is gone.
    var cwdReported: Bool = false
    /// How the process that reported was started (its arguments, read by
    /// the holder), and the names of the processes above it up to the
    /// session's program: what the resume rules check (`ProgramResumeRules`).
    var launch: [String]?
    var parents: [String] = []

    enum CodingKeys: String, CodingKey {
        case argv, cwd, launch, parents
        case cwdReported = "cwd_reported"
    }

    init(argv: [String], cwd: String? = nil, cwdReported: Bool = false, launch: [String]? = nil, parents: [String] = []) {
        self.argv = argv
        self.cwd = cwd
        self.cwdReported = cwdReported
        self.launch = launch
        self.parents = parents
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        argv = try container.decode([String].self, forKey: .argv)
        cwd = try container.decodeIfPresent(String.self, forKey: .cwd)
        cwdReported = try container.decodeIfPresent(Bool.self, forKey: .cwdReported) ?? false
        launch = try container.decodeIfPresent([String].self, forKey: .launch)
        parents = try container.decodeIfPresent([String].self, forKey: .parents) ?? []
    }

    func encode(to encoder: Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        try container.encode(argv, forKey: .argv)
        try container.encodeIfPresent(cwd, forKey: .cwd)
        if cwdReported { try container.encode(true, forKey: .cwdReported) }
        try container.encodeIfPresent(launch, forKey: .launch)
        if !parents.isEmpty { try container.encode(parents, forKey: .parents) }
    }

    /// The variable the holder gives each session's first process its token
    /// in; Cherry's own is never passed on (`CherryTabEnvironment.keys`).
    static let tokenEnvironmentKey = "OSC7577_TOKEN"
    /// The variable a zsh terminal tab finds the file of its command in: its
    /// shell runs it at its first prompt (`ShellIntegrationBootstrap`).
    static let fileEnvironmentKey = "CHERRY_RESUME_FILE"

    /// Whether it may run: a program Cherry would start (as the host
    /// checked it), and the directory the program named still there.
    var isRunnable: Bool {
        guard let program = argv.first, !program.isEmpty,
              program.contains("/") ? program.hasPrefix("/") : !program.hasPrefix("-"),
              !argv.contains(where: { $0.unicodeScalars.contains(where: Self.isControl) })
        else { return false }
        if cwdReported {
            var isDirectory: ObjCBool = false
            guard let cwd, FileManager.default.fileExists(atPath: cwd, isDirectory: &isDirectory),
                  isDirectory.boolValue
            else { return false }
        }
        return true
    }

    /// The directory it starts in: its own when it is there.
    var existingDirectory: String? {
        guard let cwd, cwd.hasPrefix("/") else { return nil }
        var isDirectory: ObjCBool = false
        return FileManager.default.fileExists(atPath: cwd, isDirectory: &isDirectory) && isDirectory.boolValue
            ? cwd : nil
    }

    /// The command as the user is shown it: each argument quoted when it is
    /// not plain, and without the invisible formatting characters (direction
    /// overrides, zero-width marks) that could make it read as another.
    var displayCommand: String {
        argv.map { argument in
            let visible = String(String.UnicodeScalarView(argument.unicodeScalars.filter { !Self.isInvisible($0) }))
            let plain = !visible.isEmpty && visible.unicodeScalars.allSatisfy {
                CharacterSet.alphanumerics.contains($0) || "-_./:=+,@%".unicodeScalars.contains($0)
            }
            return plain ? visible : ShellQuoting.singleQuoted(visible)
        }
        .joined(separator: " ")
    }

    /// The program's name, for labels.
    var programName: String {
        (argv.first.map { ($0 as NSString).lastPathComponent } ?? "").nilIfEmpty ?? "the program"
    }

    private static func isControl(_ scalar: Unicode.Scalar) -> Bool {
        scalar.value < 0x20 || (0x7F...0x9F).contains(scalar.value)
    }

    private static func isInvisible(_ scalar: Unicode.Scalar) -> Bool {
        switch scalar.value {
        case 0x00AD, 0x061C, 0x180E, 0x200B...0x200F, 0x202A...0x202E, 0x2060...0x2064,
             0x2066...0x2069, 0xFEFF, 0xFFF9...0xFFFB:
            true
        default:
            isControl(scalar)
        }
    }
}

/// The files a resumed launch reads its command from (`cherry host resume
/// FILE`, Host/crates/cherry-cli/src/resume.rs): one argument per
/// NUL-terminated string, so no part of one is ever shell text, in a private
/// folder of the identity's Application Support, read once and removed by
/// the `cherry` that runs it. Files left unread (a launch that never ran)
/// are removed after a day.
enum ProgramResumeFiles {
    /// Tests' folder and `cherry`, instead of the identity's and the app's.
    nonisolated(unsafe) static var directoryForTesting: URL?
    nonisolated(unsafe) static var cliPathForTesting: String?

    static var directory: URL {
        directoryForTesting ?? CherryAppIdentity.applicationSupportDirectory()
            .appendingPathComponent("Resume", isDirectory: true)
    }

    /// The `cherry` that runs a resume (`cherry host resume FILE`).
    static var cliPath: String? {
        cliPathForTesting ?? ShellProcessController.appCLIPath
    }

    /// A new file holding `resume`'s command (0600 in a 0700 folder); nil
    /// when it cannot be written.
    static func write(_ resume: ProgramResume, in directory: URL = directory) -> URL? {
        let manager = FileManager.default
        do {
            try manager.createDirectory(
                at: directory, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700]
            )
            try manager.setAttributes([.posixPermissions: 0o700], ofItemAtPath: directory.path)
        } catch {
            return nil
        }
        removeStale(in: directory)
        var bytes = Data()
        for argument in resume.argv {
            bytes.append(contentsOf: Array(argument.utf8))
            bytes.append(0)
        }
        let url = directory.appendingPathComponent(UUID().uuidString)
        let fd = open(url.path, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0o600)
        guard fd >= 0 else { return nil }
        defer { close(fd) }
        let written = bytes.withUnsafeBytes { Darwin.write(fd, $0.baseAddress, $0.count) }
        guard written == bytes.count else {
            unlink(url.path)
            return nil
        }
        return url
    }

    private static func removeStale(in directory: URL) {
        let manager = FileManager.default
        guard let names = try? manager.contentsOfDirectory(atPath: directory.path) else { return }
        let limit = Date().addingTimeInterval(-24 * 60 * 60)
        for name in names {
            let path = directory.appendingPathComponent(name).path
            if let modified = (try? manager.attributesOfItem(atPath: path))?[.modificationDate] as? Date,
               modified < limit {
                try? manager.removeItem(atPath: path)
            }
        }
    }
}
