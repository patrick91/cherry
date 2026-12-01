import AppKit
import SwiftUI

struct AppShortcutMonitor: NSViewRepresentable {
    @ObservedObject private var agentSettings = AgentSettings.shared

    @ObservedObject var repository: RepositoryWorkspace
    @ObservedObject var workspace: TerminalWorkspace
    @ObservedObject var chromeState: ProjectWindowChromeState
    @ObservedObject var todoStore: ProjectTodoStore
    let projectRoot: String?
    let openSettings: () -> Void

    private var visibleCommands: [ProjectCommandDefinition] {
        agentSettings.launchableProjectCommands(for: projectRoot)
    }

    private var projectFeatures: ProjectFeatureSettings {
        agentSettings.projectFeatures(for: projectRoot)
    }

    enum ShortcutAction: Equatable {
        case selectVisibleSidebarItem(Int)
        case toggleOmniBar
        case showOmniBarProjects
        case toggleOmniBarActions
        case toggleSidebar
        case addSession
        case openAnotherWindow
        case splitDuplicate
        case focusPreviousPane
        case focusNextPane
        case detachSelectedSessionOrWindow
        case closeSelectedSessionOrWindow
        case undoClosedTab
        case terminate
        case openSettings
    }

    /// The app shortcut a key press in a project window is, taken here so
    /// that the terminal never sees it (Ghostty's own ⌘D and ⌘⇧D split its
    /// surface). `charactersIgnoringModifiers` keeps Shift: ⌘⇧D arrives as
    /// "D". ⌘N is New Window (`ProjectWindowRegistry.openAnotherWindow`),
    /// never Ghostty's own new window. ⌘Z brings back the window's latest
    /// closed or detached tab (`ClosedTabHistory`) unless a text view has
    /// the keyboard (`textHasKeyboard`: a to-do's editor, a search or name
    /// field), whose own undo it is then; the terminal program never gets
    /// it. Caps Lock, and the keypad and function flags AppKit adds to some
    /// keys, are not held modifiers: with Caps Lock on, ⌘D is still Detach
    /// Tab. ⌘P opens or closes the Omni bar and ⌘O opens it on Projects; ⌘K
    /// is the Omni bar's action list only while it is open
    /// (`omniBarIsOpen`), else it is left to the menu (Clear Scrollback) and
    /// the terminal.
    nonisolated static func shortcutAction(
        charactersIgnoringModifiers: String?,
        modifiers: NSEvent.ModifierFlags,
        textHasKeyboard: Bool = false,
        omniBarIsOpen: Bool = false
    ) -> ShortcutAction? {
        let modifiers = modifiers.intersection(.deviceIndependentFlagsMask)
            .subtracting([.capsLock, .numericPad, .function])
        if modifiers == [.command, .shift] {
            return charactersIgnoringModifiers?.lowercased() == "d" ? .splitDuplicate : nil
        }
        guard modifiers == .command else { return nil }

        switch charactersIgnoringModifiers?.lowercased() {
        case "1", "2", "3", "4", "5", "6", "7", "8", "9":
            guard let character = charactersIgnoringModifiers,
                  let number = Int(character)
            else {
                return nil
            }
            return .selectVisibleSidebarItem(number)
        case "p":
            return .toggleOmniBar
        case "o":
            return .showOmniBarProjects
        case "k":
            return omniBarIsOpen ? .toggleOmniBarActions : nil
        case "s":
            return .toggleSidebar
        case "t":
            return .addSession
        case "n":
            return .openAnotherWindow
        case "d":
            return .detachSelectedSessionOrWindow
        case "[":
            return .focusPreviousPane
        case "]":
            return .focusNextPane
        case "w":
            return .closeSelectedSessionOrWindow
        case "z":
            return textHasKeyboard ? nil : .undoClosedTab
        case "q":
            return .terminate
        case ",":
            return .openSettings
        default:
            return nil
        }
    }

    func makeCoordinator() -> Coordinator {
        Coordinator(
            repository: repository,
            workspace: workspace,
            chromeState: chromeState,
            todoStore: todoStore,
            projectRoot: projectRoot,
            visibleCommands: visibleCommands,
            projectFeatures: projectFeatures,
            openSettings: openSettings
        )
    }

    func makeNSView(context: Context) -> ShortcutMonitorView {
        let view = ShortcutMonitorView()
        view.coordinator = context.coordinator
        return view
    }

    func updateNSView(_ nsView: ShortcutMonitorView, context: Context) {
        context.coordinator.workspace = workspace
        context.coordinator.repository = repository
        context.coordinator.chromeState = chromeState
        context.coordinator.todoStore = todoStore
        context.coordinator.projectRoot = projectRoot
        context.coordinator.visibleCommands = visibleCommands
        context.coordinator.projectFeatures = projectFeatures
        context.coordinator.openSettings = openSettings
        nsView.coordinator = context.coordinator
    }

    final class ShortcutMonitorView: NSView {
        weak var coordinator: Coordinator?

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            coordinator?.window = window
        }
    }

    enum SidebarItem {
        case session(TerminalSession)
        case command(ProjectCommandDefinition)
        case todoBoard
    }

    @MainActor
    final class Coordinator {
        weak var repository: RepositoryWorkspace?
        weak var workspace: TerminalWorkspace?
        weak var chromeState: ProjectWindowChromeState?
        weak var todoStore: ProjectTodoStore?
        var projectRoot: String?
        var visibleCommands: [ProjectCommandDefinition]
        var projectFeatures: ProjectFeatureSettings
        var openSettings: () -> Void
        weak var window: NSWindow? {
            didSet {
                if window !== oldValue { observeResignKey() }
            }
        }
        private nonisolated(unsafe) var monitor: Any?
        private nonisolated(unsafe) var resignKeyObserver: Any?
        private var sidebarPeekTask: Task<Void, Never>?
        /// Where the pointer was when ⌘ went down alone.
        private var sidebarPeekPointer: NSPoint?

        /// How long ⌘ is held alone before a hidden sidebar shows: a quick
        /// ⌘2 never shows it.
        static let sidebarPeekDelay: Duration = .milliseconds(400)
        /// How far the pointer may move meanwhile, in points: further, and ⌘
        /// is held to aim a ⌘-click (a link, a path for Quick View).
        static let sidebarPeekPointerSlop: CGFloat = 4

        init(
            repository: RepositoryWorkspace? = nil,
            workspace: TerminalWorkspace,
            chromeState: ProjectWindowChromeState,
            todoStore: ProjectTodoStore,
            projectRoot: String?,
            visibleCommands: [ProjectCommandDefinition],
            projectFeatures: ProjectFeatureSettings,
            openSettings: @escaping () -> Void
        ) {
            self.repository = repository
            self.workspace = workspace
            self.chromeState = chromeState
            self.todoStore = todoStore
            self.projectRoot = projectRoot
            self.visibleCommands = visibleCommands
            self.projectFeatures = projectFeatures
            self.openSettings = openSettings
            install()
        }

        deinit {
            if let monitor {
                NSEvent.removeMonitor(monitor)
            }
            if let resignKeyObserver {
                NotificationCenter.default.removeObserver(resignKeyObserver)
            }
        }

        private func install() {
            // Mouse downs and scrolls only end the sidebar peek.
            let events: NSEvent.EventTypeMask = [
                .keyDown, .keyUp, .flagsChanged, .leftMouseDown, .rightMouseDown, .otherMouseDown, .scrollWheel,
            ]
            monitor = NSEvent.addLocalMonitorForEvents(matching: events) { [weak self] event in
                let consumed = MainActor.assumeIsolated {
                    self?.handle(event) ?? false
                }
                return consumed ? nil : event
            }
        }

        private func handle(_ event: NSEvent) -> Bool {
            guard event.window === window else {
                chromeState?.noteCommandKey(pressed: false)
                endSidebarPeek()
                return false
            }

            let modifiers = event.modifierFlags.intersection(.deviceIndependentFlagsMask)
            chromeState?.noteCommandKey(pressed: modifiers.contains(.command))
            updateSidebarPeek(for: event, modifiers: modifiers)

            guard event.type == .keyDown else { return false }

            if modifiers.contains([.command, .option]),
               modifiers.isDisjoint(with: [.control, .shift])
            {
                switch event.keyCode {
                case 126:
                    cycleSidebarSelection(offset: -1)
                    return true
                case 125:
                    cycleSidebarSelection(offset: 1)
                    return true
                default:
                    break
                }
            }

            guard let action = AppShortcutMonitor.shortcutAction(
                charactersIgnoringModifiers: event.charactersIgnoringModifiers,
                modifiers: modifiers,
                textHasKeyboard: !ClosedTabUndoRouting.actsOnClosedTabs(firstResponder: window?.firstResponder),
                omniBarIsOpen: chromeState?.isOmniBarPresented ?? false
            ) else {
                return false
            }

            perform(action)
            return true
        }

        private func perform(_ action: ShortcutAction) {
            switch action {
            case .selectVisibleSidebarItem(let number):
                selectVisibleSidebarItem(number: number)
            case .toggleOmniBar:
                chromeState?.toggleOmniBar()
            case .showOmniBarProjects:
                chromeState?.showOmniBarProjects()
            case .toggleOmniBarActions:
                chromeState?.toggleOmniBarActions()
            case .toggleSidebar:
                chromeState?.toggleSidebar()
            case .addSession:
                workspace?.addSession()
            case .openAnotherWindow:
                if !ProjectWindowRegistry.shared.openAnotherWindow(from: window) {
                    NSSound.beep()
                }
            case .splitDuplicate:
                workspace?.splitDuplicateActiveTerminal()
            case .focusPreviousPane:
                workspace?.focusPreviousPane()
            case .focusNextPane:
                workspace?.focusNextPane()
            case .detachSelectedSessionOrWindow:
                detachSelectedSessionOrWindow()
            case .closeSelectedSessionOrWindow:
                closeSelectedSessionOrWindow()
            case .undoClosedTab:
                if chromeState?.closedTabs.undoLatest() != true {
                    NSSound.beep()
                }
            case .terminate:
                NSApp.terminate(nil)
            case .openSettings:
                openSettings()
            }
        }

        // MARK: Sidebar peek

        /// Holding ⌘ alone for `sidebarPeekDelay` in a window whose sidebar
        /// is hidden shows it floating, with its ⌘1…9 hints, until ⌘ is
        /// released. ⌘ with another key (⌘C, ⌘T) is a shortcut: the key ends
        /// the wait, or the peek, except a digit, which switches tabs while
        /// the peek shows them. A mouse down or scroll ends it unless the
        /// pointer is on the sidebar, so ⌘-click and ⌘-scroll work as before.
        private func updateSidebarPeek(for event: NSEvent, modifiers: NSEvent.ModifierFlags) {
            let held = modifiers.subtracting([.capsLock, .numericPad, .function])
            switch event.type {
            case .flagsChanged:
                if held == .command {
                    if sidebarPeekTask == nil, chromeState?.isSidebarPeeking != true {
                        scheduleSidebarPeek()
                    }
                } else {
                    endSidebarPeek()
                }
            case .keyDown:
                cancelSidebarPeekWait()
                let isDigit = event.charactersIgnoringModifiers.map { "123456789".contains($0) && $0.count == 1 }
                    ?? false
                if !(held == .command && isDigit) {
                    endSidebarPeek()
                }
            case .keyUp:
                break
            default:
                cancelSidebarPeekWait()
                if !isPointerOverPeekedSidebar() {
                    endSidebarPeek()
                }
            }
        }

        private func scheduleSidebarPeek() {
            sidebarPeekPointer = NSEvent.mouseLocation
            sidebarPeekTask = Task { @MainActor [weak self] in
                do {
                    try await Task.sleep(for: Self.sidebarPeekDelay)
                } catch {
                    return
                }
                guard let self else { return }
                sidebarPeekTask = nil
                if sidebarPeekIsAllowed() {
                    chromeState?.setSidebarPeeking(true)
                }
            }
        }

        /// Whether the peek may show now: the setting is on, ⌘ alone is
        /// still held in this key window, its sidebar is hidden and not shown
        /// already, nothing covers it, and the pointer stayed where it was
        /// and is not where the sidebar comes (it would cover what the
        /// pointer is on).
        private func sidebarPeekIsAllowed() -> Bool {
            guard TerminalSettings.shared.peekSidebarOnCommandHold,
                  let window, let chromeState,
                  NSApp.isActive, window.isKeyWindow, window.attachedSheet == nil,
                  chromeState.isSidebarHidden, !chromeState.isSidebarRevealed, !chromeState.isOmniBarPresented,
                  NSEvent.modifierFlags.intersection(.deviceIndependentFlagsMask)
                      .subtracting([.capsLock, .numericPad, .function]) == .command
            else {
                return false
            }
            if let start = sidebarPeekPointer {
                let now = NSEvent.mouseLocation
                if hypot(now.x - start.x, now.y - start.y) > Self.sidebarPeekPointerSlop {
                    return false
                }
            }
            return !isPointerOverPeekedSidebar()
        }

        private func isPointerOverPeekedSidebar() -> Bool {
            guard let chromeState else { return false }
            // The floating sidebar is the docked one's width, 3 pt in.
            return chromeState.isCursorActuallyOverLeadingSidebar(width: chromeState.dockedSidebarWidth + 3)
        }

        private func cancelSidebarPeekWait() {
            sidebarPeekTask?.cancel()
            sidebarPeekTask = nil
        }

        private func endSidebarPeek() {
            cancelSidebarPeekWait()
            chromeState?.setSidebarPeeking(false)
        }

        /// A window that resigns key (⌘Tab, another window) never hears ⌘
        /// go up, so the peek ends then.
        private func observeResignKey() {
            if let resignKeyObserver {
                NotificationCenter.default.removeObserver(resignKeyObserver)
            }
            resignKeyObserver = window.map { window in
                NotificationCenter.default.addObserver(
                    forName: NSWindow.didResignKeyNotification, object: window, queue: .main
                ) { [weak self] _ in
                    MainActor.assumeIsolated { self?.endSidebarPeek() }
                }
            }
        }

        func closeSelectedSessionOrWindow() {
            guard let workspace else { return }
            SessionCloseCoordinator.closeSelectedTabOrWindow(
                workspace: workspace,
                repository: repository,
                chromeState: chromeState,
                window: window
            )
        }

        func detachSelectedSessionOrWindow() {
            guard let workspace else { return }
            SessionCloseCoordinator.detachSelectedTabOrWindow(
                workspace: workspace,
                repository: repository,
                chromeState: chromeState,
                window: window
            )
        }

        private func selectVisibleSidebarItem(number: Int) {
            let items = sidebarItems()
            guard number >= 1, number - 1 < items.count else { return }
            activate(items[number - 1])
        }

        private func cycleSidebarSelection(offset: Int) {
            let items = sidebarItems()
            guard !items.isEmpty else { return }
            let currentIndex = currentSidebarIndex(in: items) ?? 0
            let nextIndex = (currentIndex + offset + items.count) % items.count
            activate(items[nextIndex])
        }

        private func sidebarItems() -> [SidebarItem] {
            guard let workspace else { return [] }
            var items: [SidebarItem] = []
            items += workspace.visibleAgentSessions(
                collapsedIDs: chromeState?.collapsedAgentGroupIDs ?? []
            ).map { .session($0) }
            items += workspace.terminalDisplaySessions.map { .session($0) }
            items += visibleCommands.map { .command($0) }
            if projectFeatures.todosEnabled {
                items.append(.todoBoard)
            }
            return items
        }

        private func currentSidebarIndex(in items: [SidebarItem]) -> Int? {
            if let chromeState {
                if chromeState.isTodoPanePresented {
                    return items.firstIndex {
                        if case .todoBoard = $0 { return true }
                        return false
                    }
                }
                if let idleName = chromeState.focusedIdleCommandName {
                    return items.firstIndex {
                        if case .command(let def) = $0 { return def.name == idleName }
                        return false
                    }
                }
            }
            if let selectedID = workspace?.selectedSessionID {
                return items.firstIndex { item in
                    switch item {
                    case .session(let s):
                        return s.id == selectedID
                    case .command(let def):
                        return workspace?.commandSession(named: def.name)?.id == selectedID
                    case .todoBoard:
                        return false
                    }
                }
            }
            return nil
        }

        private func activate(_ item: SidebarItem) {
            guard let workspace, let chromeState else { return }
            switch item {
            case .session(let session):
                chromeState.selectTerminal()
                workspace.select(session)
            case .command(let command):
                if let session = workspace.commandSession(named: command.name) {
                    chromeState.selectTerminal()
                    workspace.select(session)
                } else {
                    chromeState.focusIdleCommand(name: command.name)
                }
            case .todoBoard:
                chromeState.selectTodo(id: chromeState.selectedTodoID ?? todoStore?.firstSelectableTodo?.id)
            }
        }
    }
}
