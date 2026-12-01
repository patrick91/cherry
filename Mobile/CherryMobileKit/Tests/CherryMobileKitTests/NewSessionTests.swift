import Foundation
import Testing
@testable import CherryMobileKit

@Test func aNewAgentIsTaggedAsTheMacsOwnTabInItsProject() throws {
    let tab = UUID(uuidString: "7F0C1E52-3B47-4E2B-9C1A-2D3E4F5A6B7C")!
    let request = UUID(uuidString: "A0E968C8-8A89-44B1-ACAE-D7927F0378EA")!
    let launch = NewSessionLaunch(
        NewSession(folder: "/Users/me/code/cherry", program: .claude, message: "Fix the flaky test\nand push"),
        requestID: request, tabID: tab
    )
    #expect(launch.owner == "Cherry")
    #expect(launch.cwd == "/Users/me/code/cherry")
    #expect(launch.name == "Fix the flaky test")
    #expect(launch.tags == [
        "cherry.tab": "7F0C1E52-3B47-4E2B-9C1A-2D3E4F5A6B7C",
        "cherry.kind": "agent",
        "cherry.agent": "Claude",
        "cherry.project": "/Users/me/code/cherry",
        "cherry.launch": "a0e968c8-8a89-44b1-acae-d7927f0378ea",
    ])
    let json = String(decoding: try HostWire.encoder.encode(HostWireRequest(req: 5, message: .create(launch))), as: UTF8.self)
    // The shape cherry-protocol's `ClientMessage::Create` decodes (keys sorted).
    #expect(json.hasPrefix(#"{"cols":120,"command":["/bin/sh","-c","exec \"$SHELL\" -l -i -c \"$1\"","cherry-mobile","exec 'claude' 'Fix the flaky test\nand push'"],"cwd":"/Users/me/code/cherry","env":{},"name":"Fix the flaky test","op":"create","owner":"Cherry","req":5,"request_id":"a0e968c8-8a89-44b1-acae-d7927f0378ea","rows":40,"tags":{"#))
}

@Test func aHomeTerminalIsTheLoginShellWithNoProject() {
    let launch = NewSessionLaunch(NewSession(folder: " ", program: .terminal, message: "ignored"))
    #expect(launch.cwd == "~")
    #expect(launch.command.isEmpty)
    #expect(launch.name == "Terminal")
    #expect(launch.tags["cherry.kind"] == "terminal")
    #expect(launch.tags["cherry.agent"] == nil)
    #expect(launch.tags["cherry.project"] == nil)
}

@Test func ampStartsWithoutAMessageAndALongFirstLineIsCut() {
    let amp = NewSessionLaunch(NewSession(folder: "~/notes", program: .amp, message: "hello"))
    #expect(amp.command.last == "exec 'amp'")
    #expect(amp.name == "Amp")
    #expect(amp.tags["cherry.project"] == nil)
    let long = NewSessionLaunch(NewSession(folder: "/", program: .codex, message: String(repeating: "a", count: 200)))
    #expect(long.name.count == NewSessionLaunch.maxNameCharacters)
    #expect(long.name.hasSuffix("…"))
}

@Test func aCreatedAnswerDecodesAsTheNewSession() throws {
    let created = try HostWireResponse.decode(frameBody: Data(#"{"type":"created","req":5,"session":\#(sessionJSON)}"#.utf8))
    guard case .created(let info) = created.reply else {
        Issue.record("\(created)")
        return
    }
    #expect(created.req == 5)
    #expect(info.id == "ef217d71-e7dc-43a0-8a6c-fd40f7fc1d08")
}

/// The login shell gets exactly the message, whatever it holds, as the
/// agent's one argument. Runs the launch's command with a stand-in agent
/// in an empty home, under each shell this machine has.
@Test(arguments: ["/bin/zsh", "/bin/bash", "/opt/homebrew/bin/fish", "/usr/bin/fish"])
func theAgentGetsTheMessageAsOneArgumentInEveryLoginShell(shell: String) throws {
    guard FileManager.default.isExecutableFile(atPath: shell) else { return }
    // A login shell puts the system's directories first: a real Claude Code
    // there would run instead of the stand-in.
    guard !["/usr/local/bin/claude", "/opt/homebrew/bin/claude"].contains(where: FileManager.default.fileExists(atPath:)) else { return }
    let home = FileManager.default.temporaryDirectory.appendingPathComponent("cherry-new-session-\(UUID().uuidString)")
    try FileManager.default.createDirectory(at: home, withIntermediateDirectories: true)
    defer { try? FileManager.default.removeItem(at: home) }
    let received = home.appendingPathComponent("arguments")
    let agent = home.appendingPathComponent("claude")
    try "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\0' \"$a\"; done > \"$CHERRY_TEST_OUT\"\n"
        .write(to: agent, atomically: true, encoding: .utf8)
    try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: agent.path)

    let message = "it's $HOME `id` \"quoted\" \\ back\nsecond line; exit 1"
    for text in [message, "-p not an option"] {
        let launch = NewSessionLaunch(NewSession(folder: "/", program: .claude, message: text))
        let process = Process()
        process.executableURL = URL(fileURLWithPath: launch.command[0])
        process.arguments = Array(launch.command.dropFirst())
        process.environment = [
            "SHELL": shell, "HOME": home.path, "ZDOTDIR": home.path,
            "XDG_CONFIG_HOME": home.path, "PATH": "\(home.path):/usr/bin:/bin",
            "CHERRY_TEST_OUT": received.path,
        ]
        process.standardInput = FileHandle.nullDevice
        process.standardOutput = FileHandle.nullDevice
        process.standardError = FileHandle.nullDevice
        try process.run()
        process.waitUntilExit()
        #expect(process.terminationStatus == 0, "\(shell)")
        let arguments = try Data(contentsOf: received).split(separator: 0).map { String(decoding: $0, as: UTF8.self) }
        #expect(arguments == [text.hasPrefix("-") ? " " + text : text], "\(shell)")
    }
}

@Test func theDemoMacStartsAnAgentWithItsFirstMessageAsATurn() async throws {
    let connection = try await DemoMac(turnDuration: .seconds(60)).connect(to: DemoMac.endpoint)
    let new = try await connection.create(NewSession(folder: "/Users/me/code/cherry", program: .codex, message: "Add a test"))
    #expect(new.title == "Add a test")
    #expect(new.projectRoot.hasSuffix("code/cherry"))
    let listed = try await connection.sessions().first { $0.id == new.id }
    #expect(listed?.attention == .working)
    let read = try await connection.transcript(of: new.id, after: nil, limit: 10)
    #expect(read.entries.map(\.text) == ["Add a test"])
}
