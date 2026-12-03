import AppKit
import CherryControl
import Foundation
import Testing
@testable import Cherry

// Agents a device's host spawned while this app was away
// (docs/specs/agent-control-in-host.md, phase 5): the device window they
// name shows them as tabs once its hosting lists them, nested under the
// agent that spawned them. Against the in-process fake `cherry control`;
// nothing here runs ssh.

@MainActor
private final class SpawnedAgentsHarness {
    let fake = FakeControlHelper()
    let cli: HostedSessionFakeCLI
    let control: HostControl
    let hosting: PersistentHostSessions
    let deviceID = UUID()
    private let suite: String

    init() throws {
        cli = try HostedSessionFakeCLI()
        suite = "CherryTests.RemoteSpawned.\(UUID().uuidString)"
        let host = try HostedSessionHost.ssh("studio-spawned")
        let hostStore = HostedSessionHostStore(defaults: try #require(UserDefaults(suiteName: suite)))
        let executable = cli.executable
        control = HostControl(
            host: host,
            clientProvider: {
                HostedSessionClient(executableURL: executable, loginEnvironment: { _ in .init(environment: ["PATH": "/usr/bin"]) })
            },
            hostStore: hostStore,
            masters: disabledSSHMasters,
            launcher: fake.launcher,
            localHostUnavailableReason: nil,
            configuration: .fastTests
        )
        let control = control
        var configuration = PersistentHostSessions.Configuration.remote
        configuration.terminationTimeout = .seconds(3)
        configuration.restartExitTimeout = .seconds(3)
        configuration.reconnectDelay = (0.05, 0.2)
        configuration.lostCreateChecks = [.milliseconds(200)]
        fake.hostID = "host-studio-spawned"
        hosting = PersistentHostSessions.remote(
            profile: .remote(host: host, displayName: "Studio", machineNames: ["studio.local"]) {
                RemoteLaunchSpec.Device(shell: "/bin/zsh", homeDirectory: "/Users/me")
            },
            installationID: UUID(),
            remoteShell: "/bin/zsh",
            control: { control },
            installationUnavailableReason: { nil },
            status: PersistentSessionsStatus(),
            instanceLock: nil,
            terminalColors: { nil },
            configuration: configuration
        )
    }

    var projectKey: String { ProjectLocation.remote(deviceID: deviceID, path: "/Users/me/work/app").key }

    func window(windowID: UUID? = nil) -> RepositoryWorkspace {
        RepositoryWorkspace(
            projectRoot: projectKey,
            windowID: windowID,
            backendPolicy: .remote(hosting, settings: { .native }, hostReconnects: nil),
            sessionRestorer: WorkspaceSessionRestorers.hostedByDefault(localSessions: hosting),
            autoStartCommands: { _ in [] }
        )
    }

    func agent(_ id: String, tab: UUID, parent: UUID? = nil, spawnedByHost: Bool, windowID: UUID? = nil) -> HostedSessionInfo {
        var tags = [
            PersistentSessionTag.tab: tab.uuidString,
            PersistentSessionTag.kind: "agent",
            PersistentSessionTag.agent: "Claude",
            PersistentSessionTag.project: projectKey,
        ]
        if spawnedByHost { tags[PersistentSessionTag.spawnedBy] = "host" }
        if let parent { tags[PersistentSessionTag.parent] = parent.uuidString }
        if let windowID { tags[PersistentSessionTag.window] = windowID.uuidString }
        return HostedSessionInfo(
            id: id, name: "Worker", cwd: "/Users/me/work/app", state: .running, pid: 300,
            owner: hosting.owner, tags: tags
        )
    }

    func cleanUp() {
        control.disconnect()
        cli.cleanUp()
        UserDefaults.standard.removePersistentDomain(forName: suite)
    }
}

@Test @MainActor func RemoteDeviceHostSpawnedAgentsComeBackAsTabsOfTheWindowTheyName() async throws {
    let harness = try SpawnedAgentsHarness()
    defer { harness.cleanUp() }
    let orchestrator = UUID()
    let worker = UUID()
    let otherWindowsWorker = UUID()
    let notSpawned = UUID()
    harness.fake.sessions = [
        harness.agent("session-worker", tab: worker, parent: orchestrator, spawnedByHost: true),
        harness.agent("session-other-window", tab: otherWindowsWorker, parent: orchestrator, spawnedByHost: true, windowID: UUID()),
        harness.agent("session-closed-tab", tab: notSpawned, spawnedByHost: false),
    ]
    let repository = harness.window()
    repository.beginRestoringSavedStateIfNeeded(chromeState: nil)
    defer { repository.closeAllSessions(intent: .windowClosed) }
    _ = try await harness.hosting.list()

    #expect(await eventually { repository.workspace.sessions.contains { $0.id == worker } })
    let tab = try #require(repository.workspace.sessions.first { $0.id == worker })
    #expect(tab.parentAgentID == orchestrator)
    #expect(tab.kind == .agent)
    #expect(tab.persistentHosting === harness.hosting)
    // Another window's worker, and a session no host spawned (a closed
    // tab's, which Background Sessions lists), stay where they are.
    #expect(!repository.workspace.sessions.contains { $0.id == otherWindowsWorker || $0.id == notSpawned })

    // Listed again, it is not adopted twice.
    _ = try await harness.hosting.list()
    try await Task.sleep(for: .milliseconds(100))
    #expect(repository.workspace.sessions.filter { $0.id == worker }.count == 1)
}
