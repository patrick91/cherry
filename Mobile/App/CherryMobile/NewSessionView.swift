import CherryMobileKit
import SwiftUI

/// Starts a session on a Mac, as a new tab in one of its projects would:
/// pick the Mac, the project and the agent, write the agent's first
/// message, and Start opens the new session's conversation.
struct NewSessionView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    /// Opens the new session; called after the sheet closes.
    let started: (SessionKey) -> Void

    @State private var macID: UUID?
    @State private var folder: String?
    @State private var otherFolder = ""
    @AppStorage("newSession.program") private var program: NewSessionProgram = .claude
    @State private var message = ""
    @State private var attachments: [PickedAttachment] = []
    @State private var isStarting = false
    @State private var problem: String?
    @FocusState private var messageFocused: Bool

    /// The custom folder's tag in the folder picker.
    private static let other = "\u{0}other"

    var body: some View {
        NavigationStack {
            Form {
                placeSection
                Section {
                    Picker("Agent", selection: $program) {
                        ForEach(NewSessionProgram.allCases) { program in
                            Text(program.name).tag(program)
                        }
                    }
                    if program.takesFirstMessage {
                        TextField(
                            "Message",
                            text: $message,
                            prompt: Text("What should \(program.name) do?"),
                            axis: .vertical
                        )
                        .lineLimit(4...12)
                        .focused($messageFocused)
                        .accessibilityIdentifier("new-session-message")
                        HStack(alignment: .center, spacing: 10) {
                            AttachButton(attachments: $attachments, size: 30)
                            if attachments.isEmpty {
                                Text("Photos or files")
                                    .font(.subheadline)
                                    .foregroundStyle(.secondary)
                            } else {
                                AttachmentStrip(attachments: $attachments)
                            }
                        }
                    }
                } footer: {
                    switch program {
                    case .amp: Text("Amp starts empty: write to it once it's open.")
                    case .terminal: Text("Your login shell, in the project's folder.")
                    default: EmptyView()
                    }
                }
                if let problem {
                    Section {
                        Text(problem)
                            .foregroundStyle(.red)
                    }
                }
            }
            .navigationTitle("New Session")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                        .disabled(isStarting)
                }
                ToolbarItem(placement: .confirmationAction) {
                    if isStarting {
                        ProgressView()
                    } else {
                        Button("Start") { Task { await start() } }
                            .disabled(!canStart)
                            .accessibilityIdentifier("start-session")
                    }
                }
            }
            .interactiveDismissDisabled(isStarting)
        }
        .onAppear {
            if macID == nil { macID = connectedMacs.first?.id }
            if folder == nil, let macID { folder = model.projectFolders(on: macID).first?.path }
            messageFocused = program.takesFirstMessage
        }
        .onChange(of: macID) { _, macID in
            folder = macID.flatMap { model.projectFolders(on: $0).first?.path }
        }
    }

    @ViewBuilder
    private var placeSection: some View {
        Section {
            if connectedMacs.count > 1 {
                Picker("Mac", selection: $macID) {
                    ForEach(connectedMacs) { mac in
                        Text(mac.endpoint.name).tag(Optional(mac.id))
                    }
                }
            }
            if let macID {
                Picker("Project", selection: $folder) {
                    ForEach(model.projectFolders(on: macID)) { folder in
                        Text(folder.name).tag(Optional(folder.path))
                    }
                    Text("Other Folder…").tag(Optional(Self.other))
                }
                if folder == Self.other {
                    TextField("Folder", text: $otherFolder, prompt: Text("~/code/project"))
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .font(.callout.monospaced())
                }
            }
        } footer: {
            if connectedMacs.isEmpty {
                Text("No Mac is connected.")
            } else if let place = selectedPlace {
                Text(place)
            }
        }
    }

    private var connectedMacs: [AppModel.Mac] {
        model.macs.filter { $0.status == .connected && model.connection(for: $0.id) != nil }
    }

    /// The chosen project's place, under the picker.
    private var selectedPlace: String? {
        guard let macID, let folder, folder != Self.other else { return nil }
        return model.projectFolders(on: macID).first { $0.path == folder }?.place
    }

    private var chosenFolder: String {
        folder == Self.other ? otherFolder.trimmingCharacters(in: .whitespaces) : folder ?? "~"
    }

    private var canStart: Bool {
        macID != nil && !(folder == Self.other && chosenFolder.isEmpty)
    }

    private func start() async {
        guard let macID else { return }
        isStarting = true
        problem = nil
        defer { isStarting = false }
        do {
            // The files go first, and the first message names them.
            let paths = program.takesFirstMessage ? try await model.upload(attachments, to: macID) : []
            let key = try await model.create(
                NewSession(folder: chosenFolder, program: program, message: Attachments.message(message, paths: paths)),
                on: macID
            )
            dismiss()
            started(key)
        } catch {
            problem = (error as? LocalizedError)?.errorDescription ?? error.localizedDescription
        }
    }
}
