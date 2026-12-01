import CherryMobileKit
import SwiftUI

/// A session: an agent's conversation (a menu on its screen answered in it)
/// or the screen as its host keeps it, and the composer: there a menu's
/// options as buttons, a reply field, keys.
struct SessionView: View {
    @Environment(AppModel.self) private var model
    let key: SessionKey
    @Binding var path: [Route]

    @State private var screen: ScreenSnapshot?
    @State private var problem: String?
    @State private var showsScreen = false
    @State private var wrapsLines = true
    /// Goes up each time a reply is sent, so the conversation goes to its end.
    @State private var endRequests = 0
    /// Why the last reply or key didn't reach the session, shown above the
    /// composer.
    @State private var sendProblem: String?
    /// Replies sent that the conversation doesn't show yet.
    @State private var pending: [PendingReply] = []
    /// The floating composer's height, which the content keeps clear of.
    @State private var composerHeight: CGFloat = 0

    var body: some View {
        // The composer floats over the end of the content, which runs
        // behind it to the screen's edge (patrick91/duck's chat); the
        // keyboard still lifts both.
        ZStack(alignment: .bottom) {
            Group {
                if showsConversation {
                    ConversationView(
                        key: key,
                        project: session?.directory,
                        working: session?.attention == .working ? (session?.detail ?? "") : nil,
                        reconnecting: reconnecting,
                        question: menu,
                        endRequests: endRequests,
                        pending: $pending,
                        bottomInset: composerHeight
                    ) { keys in
                        await send(keys)
                    } showScreen: {
                        showsScreen = true
                    }
                } else {
                    ScreenTextView(screen: screen, problem: reconnecting ?? problem, wraps: !isAgent && wrapsLines)
                        .safeAreaPadding(.bottom, composerHeight)
                }
            }
            .ignoresSafeArea(.container, edges: .bottom)
            Composer(
                menu: showsConversation ? nil : menu,
                isRunning: session?.isRunning ?? true,
                problem: sendProblem,
                takesAttachments: isAgent,
                initialAttachments: model.launch.demoAttachment ? [PickedAttachment.demo()] : []
            ) { keys in
                await send(keys)
            } submit: { text, attachments in
                await submit(text, attachments: attachments)
            }
            .onGeometryChange(for: CGFloat.self) { $0.size.height } action: { composerHeight = $0 }
        }
        .navigationTitle(session?.title ?? "Session")
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .principal) {
                VStack(spacing: 1) {
                    Text(session?.title ?? "Session")
                        .font(.headline)
                        .lineLimit(1)
                    if let mac = model.mac(key.macID) {
                        Text([session?.projectName, mac.endpoint.name].compactMap { $0 }.joined(separator: " · "))
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                    }
                }
            }
            ToolbarItemGroup(placement: .topBarTrailing) {
                if !isAgent {
                    Button {
                        wrapsLines.toggle()
                    } label: {
                        Label(
                            wrapsLines ? "Don't Wrap Lines" : "Wrap Lines",
                            systemImage: wrapsLines ? "arrow.left.and.right" : "text.alignleft"
                        )
                    }
                }
                if isAgent {
                    Button {
                        showsScreen.toggle()
                    } label: {
                        Label(
                            showsScreen ? "Show Conversation" : "Show Screen",
                            systemImage: showsScreen ? "text.bubble" : "doc.plaintext"
                        )
                    }
                }
                Button {
                    path.append(.terminal(key, fitsPhone: false))
                } label: {
                    Label("Open Terminal", systemImage: "apple.terminal")
                }
                .disabled(session?.isRunning == false)
            }
        }
        // Reloads when the host says the screen changed, and every few
        // seconds in case an event was missed.
        .task(id: model.screenRevisions[key, default: 0]) { await reload() }
        .task {
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(3))
                await reload()
            }
        }
    }

    private var session: MobileSession? {
        model.session(key)
    }

    private var isAgent: Bool {
        if case .agent = session?.kind { return true }
        return false
    }

    private var showsConversation: Bool {
        isAgent && !showsScreen
    }

    /// While the Mac reconnects, the last screen stays, with a note.
    private var reconnecting: String? {
        guard let mac = model.mac(key.macID), mac.status.isReconnecting || mac.status == .connecting else { return nil }
        return "\(mac.status == .connecting ? "Connecting" : "Reconnecting") to \(mac.endpoint.name)…"
    }

    private var menu: ScreenMenu? {
        guard let screen, session?.attention != .working else { return nil }
        return ScreenMenu.find(in: screen.lines)
    }

    private func reload() async {
        do {
            screen = try await model.screen(of: key)
            problem = nil
        } catch {
            problem = error.localizedDescription
        }
    }

    private func send(_ keys: [MobileKey]) async {
        do {
            try await model.send(keys, to: key)
            sendProblem = nil
            await reload()
        } catch {
            sendProblem = error.localizedDescription
        }
    }

    /// Sends a reply, its attachments first to the Mac, and goes to the
    /// conversation's end, where it shows as sending until the agent's
    /// conversation has it; false when it didn't reach the session, so the
    /// composer keeps it.
    private func submit(_ text: String, attachments: [PickedAttachment]) async -> Bool {
        let reply = PendingReply(text: text, attachments: attachments)
        if showsConversation { pending.append(reply) }
        endRequests += 1
        do {
            let paths = try await model.upload(attachments, to: key.macID)
            try await model.submit(Attachments.message(text, paths: paths), to: key)
            sendProblem = nil
            await reload()
            return true
        } catch {
            pending.removeAll { $0.id == reply.id }
            sendProblem = error.localizedDescription
            return false
        }
    }
}

/// The screen's text, kept to its bottom: at the session's own width,
/// scrolling sideways, or wrapped at the phone's (the host joins the rows
/// a line wrapped onto, so it reflows as a terminal of that width would).
struct ScreenTextView: View {
    let screen: ScreenSnapshot?
    let problem: String?
    var wraps = false

    var body: some View {
        ZStack {
            Color(red: 0.07, green: 0.07, blue: 0.09)
            if let screen {
                ScrollView(wraps ? .vertical : [.vertical, .horizontal]) {
                    Text(text(of: screen))
                        .font(.system(size: 12, design: .monospaced))
                        .foregroundStyle(Color(white: 0.9))
                        .textSelection(.enabled)
                        .fixedSize(horizontal: !wraps, vertical: true)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(12)
                }
                .defaultScrollAnchor(.bottomLeading)
            } else if problem == nil {
                ProgressView().tint(.white)
            }
            if let problem {
                VStack {
                    Spacer()
                    Label(problem, systemImage: "exclamationmark.triangle.fill")
                        .font(.footnote)
                        .padding(10)
                        .background(.thinMaterial, in: RoundedRectangle(cornerRadius: 10))
                        .padding()
                }
            }
        }
    }

    /// Its lines, without the blank ones after the last line with text, and
    /// symbols agents draw as text (Claude's `⏺`) kept text, not emoji.
    private func text(of screen: ScreenSnapshot) -> String {
        var lines = screen.lines
        while let last = lines.last, last.trimmingCharacters(in: .whitespaces).isEmpty {
            lines.removeLast()
        }
        var text = ""
        for scalar in lines.joined(separator: "\n").unicodeScalars {
            text.unicodeScalars.append(scalar)
            if Self.emojiByDefault.contains(scalar.value) {
                text.unicodeScalars.append("\u{FE0E}")
            }
        }
        return text
    }

    /// Symbols iOS draws as emoji unless asked for text.
    private static let emojiByDefault: Set<UInt32> = [
        0x23F5, 0x23F8, 0x23F9, 0x23FA, 0x25B6, 0x2611, 0x2705, 0x2714, 0x2716, 0x274C, 0x26A0,
    ]
}

/// Answers without opening a terminal: the menu the screen shows as
/// buttons, the keys a terminal has (behind a button), and a reply with its
/// attachments, in a bar floating over the content's end (patrick91/duck's
/// composer). What the program says it does is the inbox's. Return starts a
/// new line; the button sends.
struct Composer: View {
    let menu: ScreenMenu?
    let isRunning: Bool
    /// Why the last reply or key didn't reach the session.
    let problem: String?
    /// Whether "+" attaches photos and files: an agent's, which opens a
    /// file it is given the path of.
    var takesAttachments = false
    var initialAttachments: [PickedAttachment] = []
    let send: @MainActor ([MobileKey]) async -> Void
    /// Sends a reply; false when it didn't reach the session.
    let submit: @MainActor (String, [PickedAttachment]) async -> Bool

    @State private var reply = ""
    @State private var attachments: [PickedAttachment] = []
    @State private var showsKeys = false
    @State private var sends = 0
    @FocusState private var replyFocused: Bool

    /// Duck's: round buttons 34 points across, as far from the bar's edges
    /// as from each other, so Send sits in the bar's rounded end.
    private static let buttonSize: CGFloat = 34
    private static let inset: CGFloat = 8

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            if let problem {
                Label(problem, systemImage: "exclamationmark.triangle.fill")
                    .font(.footnote)
                    .foregroundStyle(.red)
                    .padding(.horizontal, 6)
                    .accessibilityIdentifier("send-problem")
            }
            if let menu {
                MenuCard(menu: menu, send: send)
            }
            if showsKeys {
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 8) {
                        KeyChip("esc", keys: [.escape], send: send)
                        KeyChip("↑", keys: [.up], send: send)
                        KeyChip("↓", keys: [.down], send: send)
                        KeyChip("←", keys: [.left], send: send)
                        KeyChip("→", keys: [.right], send: send)
                        KeyChip("⏎", keys: [.enter], send: send)
                        KeyChip("⇥", keys: [.tab], send: send)
                        KeyChip("⌃C", keys: [.controlC], send: send)
                    }
                }
                .transition(.move(edge: .bottom).combined(with: .opacity))
            }
            if !attachments.isEmpty {
                AttachmentStrip(attachments: $attachments)
            }
            HStack(alignment: .bottom, spacing: Self.inset) {
                if takesAttachments {
                    AttachButton(attachments: $attachments, size: Self.buttonSize)
                }
                Button {
                    withAnimation(.snappy) { showsKeys.toggle() }
                } label: {
                    Image(systemName: showsKeys ? "keyboard.chevron.compact.down" : "keyboard")
                        .font(.system(size: 15))
                        .frame(width: Self.buttonSize, height: Self.buttonSize)
                        .background(.fill.tertiary, in: .circle)
                        .contentShape(.circle)
                }
                .buttonStyle(.plain)
                .foregroundStyle(.secondary)
                .accessibilityLabel(showsKeys ? "Hide Keys" : "Show Keys")
                .accessibilityIdentifier("show-keys")
                TextField("Reply", text: $reply, axis: .vertical)
                    .lineLimit(1...6)
                    .textFieldStyle(.plain)
                    .textInputAutocapitalization(.sentences)
                    .focused($replyFocused)
                    .padding(.vertical, 6)
                    .frame(minHeight: Self.buttonSize, alignment: .leading)
                    .accessibilityIdentifier("reply-field")
                Button(action: sendReply) {
                    Image(systemName: "arrow.up")
                        .font(.system(size: 15, weight: .semibold))
                        .frame(width: Self.buttonSize, height: Self.buttonSize)
                        .foregroundStyle(Color(.systemBackground))
                        .background(Color.primary, in: .circle)
                        .contentShape(.circle)
                }
                .buttonStyle(.plain)
                .opacity(canSend ? 1 : 0.35)
                .disabled(!canSend)
                .accessibilityLabel("Send")
                .accessibilityIdentifier("send-reply")
            }
        }
        .disabled(!isRunning)
        .padding(Self.inset)
        .floatingBar(cornerRadius: Self.buttonSize / 2 + Self.inset)
        .padding(.horizontal, 10)
        .padding(.bottom, 6)
        .sensoryFeedback(.impact(weight: .light), trigger: sends)
        .onAppear {
            if attachments.isEmpty { attachments = initialAttachments }
        }
    }

    private var trimmedReply: String {
        reply.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private var canSend: Bool {
        !trimmedReply.isEmpty || !attachments.isEmpty
    }

    /// Sends the reply and its attachments, its Enter on its own
    /// (`MacConnection.submit`). A reply that didn't reach the session
    /// comes back to the composer, unless something else was typed
    /// meanwhile.
    private func sendReply() {
        let text = trimmedReply
        let files = attachments
        guard !text.isEmpty || !files.isEmpty else { return }
        reply = ""
        attachments = []
        sends += 1
        Task {
            if await !submit(text, files), reply.isEmpty, attachments.isEmpty {
                reply = text
                attachments = files
            }
        }
    }
}

extension View {
    /// Liquid Glass where the system has it (iOS 26), a bar's material
    /// before.
    @ViewBuilder
    func floatingBar(cornerRadius: CGFloat) -> some View {
        if #available(iOS 26, *) {
            glassEffect(.regular, in: .rect(cornerRadius: cornerRadius))
        } else {
            background(.bar, in: RoundedRectangle(cornerRadius: cornerRadius))
                .shadow(color: .black.opacity(0.08), radius: 8, y: 2)
        }
    }
}

/// A menu's options, compact: a button types the option's digit, which an
/// agent takes by itself. Many options scroll.
struct MenuCard: View {
    let menu: ScreenMenu
    let send: @MainActor ([MobileKey]) async -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if let question = menu.question {
                Text(question)
                    .font(.footnote.weight(.semibold))
                    .lineLimit(3)
            }
            if menu.options.count > 4 {
                ScrollView {
                    options
                }
                .frame(maxHeight: 190)
            } else {
                options
            }
        }
    }

    private var options: some View {
        VStack(spacing: 5) {
            ForEach(menu.options, id: \.number) { option in
                Button {
                    Task { await send(option.keys) }
                } label: {
                    HStack(alignment: .firstTextBaseline, spacing: 9) {
                        Text("\(option.number)")
                            .font(.caption.monospacedDigit().weight(.bold))
                            .frame(width: 20, height: 20)
                            .background(option.isSelected ? Color.accentColor : Color.secondary.opacity(0.25), in: Circle())
                            .foregroundStyle(option.isSelected ? Color.white : Color.primary)
                        Text(option.label)
                            .font(.subheadline)
                            .lineLimit(2)
                            .multilineTextAlignment(.leading)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    .padding(.horizontal, 10)
                    .padding(.vertical, 8)
                    .background(Color(.secondarySystemBackground), in: RoundedRectangle(cornerRadius: 10))
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
            }
        }
    }
}

struct KeyChip: View {
    let title: String
    let keys: [MobileKey]
    let send: @MainActor ([MobileKey]) async -> Void

    init(_ title: String, keys: [MobileKey], send: @escaping @MainActor ([MobileKey]) async -> Void) {
        self.title = title
        self.keys = keys
        self.send = send
    }

    var body: some View {
        Button {
            Task { await send(keys) }
        } label: {
            Text(title)
                .font(.callout.monospaced().weight(.medium))
                .frame(minWidth: 30)
                .padding(.horizontal, 10)
                .padding(.vertical, 6)
                .background(Color(.tertiarySystemFill), in: RoundedRectangle(cornerRadius: 8))
        }
        .buttonStyle(.plain)
    }
}
