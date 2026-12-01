import AppKit
import Combine
import SwiftUI

// A menu-bar (an AppKit NSStatusItem, `MenuBarStatusItem`) summary of every live agent
// across all project windows, with a glanceable aggregate state on the icon and a
// click-to-focus list grouped by project. The per-agent state comes from
// `TerminalSession.agentActivityState` (program status, OSC 7501); the icon also
// counts what background sessions' programs report (`backgroundActivity`).

// MARK: - Snapshot

/// The worst-case state across all live agents, shown as a badge on the menu-bar icon.
/// Priority: a pending permission prompt (needs the user now) outranks everything.
enum MenuBarAggregateState: Equatable {
    case none        // no live agents
    case idle        // agents present, all idle
    case working
    case attention   // at least one agent waits on a permission prompt or a question
    case error

    /// `background`: what background sessions' programs report
    /// (`backgroundActivity(of:isUnread:)`), counted with the tabs' agents.
    init(items: [MenuBarAgentItem], background: [AgentActivityState] = []) {
        let activities = items.map(\.activity) + background
        if activities.isEmpty {
            self = .none
        } else if activities.contains(where: \.awaitsUserAnswer) {
            self = .attention
        } else if activities.contains(.error) {
            self = .error
        } else if activities.contains(.working) {
            self = .working
        } else {
            self = .idle
        }
    }

    /// What a background session adds to the icon: its program waiting for
    /// the user or at work (OSC 7501), or a failure not seen yet. Nothing
    /// for one that reports nothing, is idle or done, or has ended.
    static func backgroundActivity(of session: BackgroundSession, isUnread: Bool) -> AgentActivityState? {
        switch session.programState {
        case .blocked? where session.isRunning:
            session.programKind == .permission ? .permission : .needsInput
        case .working? where session.isRunning:
            .working
        case .error? where isUnread:
            .error
        default:
            nil
        }
    }

}

struct MenuBarAgentItem: Equatable, Identifiable {
    let id: UUID
    let projectRoot: String
    let title: String
    let agentKey: String
    let activity: AgentActivityState
    /// What the panel says: the program's root record (OSC 7501), nil
    /// while it reports nothing.
    var status: MenuBarRowStatus? = nil
    /// Its program's message while it waits, finished or failed
    /// (`MenuBarRowStatus.shownMessage`).
    var message = ""
    /// It finished a turn the user has not seen (`hasUnseenAgentResult`).
    var isUnread = false
}

/// A row's status in the menu bar panel, in the program status protocol's
/// words (OSC 7501): what it waits for, that it works, finished or failed,
/// each with one symbol and colour, so a glance down the column tells which
/// rows need the user.
struct MenuBarRowStatus: Equatable {
    enum Tone: Equatable {
        /// Can't go on until the user does something (`blocked`).
        case attention
        /// Reports `working`.
        case working
        /// Finished; its result waits (`done`).
        case done
        /// Failed and stopped (`error`), or its host crashed.
        case failed
        /// Runs, reporting nothing about it (a busy shell, a command).
        case busy
        /// At rest, attached elsewhere, or ended.
        case quiet
    }

    let label: String
    let tone: Tone

    /// The status a program's root record reports; nil for none, or a
    /// state a newer host knows.
    init?(state: ProgramStatus.State?, kind: ProgramStatus.Kind?) {
        switch state {
        case .blocked?:
            switch kind {
            case .permission?: self.init(label: "Needs approval", tone: .attention)
            case .question?: self.init(label: "Asks a question", tone: .attention)
            case .auth?: self.init(label: "Needs sign-in", tone: .attention)
            case .unknown?, nil: self.init(label: "Needs you", tone: .attention)
            }
        case .working?: self.init(label: "Working", tone: .working)
        case .done?: self.init(label: "Done", tone: .done)
        case .error?: self.init(label: "Failed", tone: .failed)
        case .idle?: self.init(label: "Idle", tone: .quiet)
        case .unknown?, nil: return nil
        }
    }

    init(label: String, tone: Tone) {
        self.label = label
        self.tone = tone
    }

    /// The record's message the panel shows under a row: what a blocked
    /// program asks, what a finished or failed one did. Never a working
    /// one's, which changes with every step.
    static func shownMessage(of record: ProgramStatus?) -> String {
        guard let record else { return "" }
        switch record.state {
        case .blocked, .done, .error: return record.message
        case .idle, .working, .unknown: return ""
        }
    }
}

struct MenuBarProjectGroup: Equatable, Identifiable {
    let projectRoot: String
    let projectName: String
    let items: [MenuBarAgentItem]
    var id: String { projectRoot }
}

struct MenuBarAgentPresentation {
    static func projectName(projectRoot: String) -> String {
        let name = CherryProject(root: projectRoot).name
        return name.isEmpty ? "Cherry" : name
    }

    static func agentTitle(
        title: String,
        titleSource: TerminalSession.TitleSource,
        agentName: String?,
        commandLine: String
    ) -> String {
        SidebarAgentTitleFormatter.title(
            title: title,
            titleSource: titleSource,
            agentName: agentName,
            commandLine: commandLine
        )
    }
}

// MARK: - Model

/// The working-state shimmer of the menu-bar glyph: a highlight sweeps down
/// the stack's three plates, each riding its own staggered rest → peak → rest
/// pulse.
///
/// It is a Core Animation animation the render server plays (one repeating
/// opacity animation per plate, `MenuBarStatusLabel.workingLayer`), not
/// frames Cherry draws. A frame used to be an image set on the status item
/// about 13 times a second; each one made AppKit re-measure the item,
/// snapshot it for every menu bar's copy and wait on the menu bar's process,
/// ~5% of the main thread while any agent worked, in front of keystrokes.
/// Earlier still, as a SwiftUI `MenuBarExtra`, a `TimelineView` label
/// livelocked the launch, and per-frame publishes through
/// `MenuBarAgentsModel` re-rendered its panel.
enum MenuBarShimmer {
    // The static frames `MenuBarStatusLabel.icon(for:dark:shimmerFrame:)`
    // draws (Settings' tile; tests).
    static let frameCount = 18

    // Baked from the in-app design panel (Speed 1.9×, Pulse 40%, Peak 93%, Base 59%,
    // Stagger 5% ≈ 71 ms). All values are fractions of the shimmer cycle except `duration`.
    static let duration: Double = 2.7 / 1.9   // 1.9× the 2.7 s reference cycle
    static let pulseWidth: Double = 0.4       // each layer's highlight lasts 40% of the cycle
    static let peakAlpha: Double = 0.93       // brightest alpha at the pulse peak
    static let baseAlpha: Double = 0.59       // resting alpha
    static let layerStagger: Double = 0.05    // delay between adjacent layers (drives top→bottom sweep)
}

@MainActor
final class MenuBarAgentsModel: ObservableObject {
    @Published private(set) var groups: [MenuBarProjectGroup] = []
    @Published private(set) var aggregate: MenuBarAggregateState = .none

    private let registry: ProjectWindowRegistry
    private let background: BackgroundSessionsModel
    private var tick: AnyCancellable?
    /// What the latest refresh read: a tick that reads the same builds
    /// nothing.
    private var lastInputs: Inputs?

    /// The app's windows and Background Sessions list; tests give their own.
    init(registry: ProjectWindowRegistry = .shared, background: BackgroundSessionsModel = .shared) {
        self.registry = registry
        self.background = background
        refresh()
        // A light 1s poll keeps the glanceable icon current without wiring Combine
        // across a set of workspaces/sessions/windows that churns as windows open and
        // close. It rides Background Sessions' tick (`BackgroundSessionsModel.ticks`,
        // one wakeup a second for both, this list after that one), only reads cheap
        // published properties (never probes the process table), builds the rows
        // only when what it read changed (`Inputs`), and republishes solely when the
        // deduped snapshot actually changes.
        tick = background.ticks.sink { [weak self] in
            MainActor.assumeIsolated { self?.refresh() }
        }
    }

    /// What the rows and the icon are made of: each project's running agents
    /// as their tabs stand, and what background sessions add to the icon.
    /// Rows, titles, logos and their order follow from these alone.
    private struct Inputs: Equatable {
        struct Agent: Equatable {
            let id: UUID
            let title: String
            let titleSource: TerminalSession.TitleSource
            let agentName: String?
            let subtitle: String
            let activity: AgentActivityState
            let state: ProgramStatus.State?
            let kind: ProgramStatus.Kind?
            let message: String
            let isUnread: Bool
        }

        struct Project: Equatable {
            let root: String
            var agents: [Agent]
        }

        var projects: [Project] = []
        var background: [AgentActivityState] = []
    }

    func refresh() {
        var inputs = Inputs()
        // One group per project: its windows' agents, window after window.
        for (root, workspace) in registry.workspacesByProjectRoot() {
            let agents = workspace.runningAgentSessions.map { session in
                let record = session.programStatus.root
                return Inputs.Agent(
                    id: session.id,
                    title: session.title,
                    titleSource: session.titleSource,
                    agentName: session.agentName,
                    subtitle: session.subtitle,
                    activity: session.agentActivityState,
                    state: record?.state,
                    kind: record?.kind,
                    message: MenuBarRowStatus.shownMessage(of: record),
                    isUnread: session.hasUnseenAgentResult
                )
            }
            guard !agents.isEmpty else { continue }
            if let index = inputs.projects.firstIndex(where: { $0.root == root }) {
                inputs.projects[index].agents += agents
            } else {
                inputs.projects.append(Inputs.Project(root: root, agents: agents))
            }
        }
        inputs.background = ([background] + background.devices).flatMap { list in
            list.sessions.compactMap { session in
                MenuBarAggregateState.backgroundActivity(of: session, isUnread: list.unreadSessionIDs.contains(session.id))
            }
        }
        guard inputs != lastInputs else { return }
        lastInputs = inputs
        var groups = inputs.projects.map { project in
            let items = project.agents.map { agent in
                MenuBarAgentItem(
                    id: agent.id,
                    projectRoot: project.root,
                    title: MenuBarAgentPresentation.agentTitle(
                        title: agent.title,
                        titleSource: agent.titleSource,
                        agentName: agent.agentName,
                        commandLine: agent.subtitle
                    ),
                    // As `TerminalSession.agentToolKey`, from what was read.
                    agentKey: AgentScreenActivity.agentKey(name: agent.agentName ?? agent.title, commandLine: agent.subtitle),
                    activity: agent.activity,
                    status: MenuBarRowStatus(state: agent.state, kind: agent.kind),
                    message: agent.message,
                    isUnread: agent.isUnread
                )
            }
            return MenuBarProjectGroup(
                projectRoot: project.root,
                projectName: MenuBarAgentPresentation.projectName(projectRoot: project.root),
                items: items
            )
        }
        groups.sort { $0.projectName.localizedCaseInsensitiveCompare($1.projectName) == .orderedAscending }
        apply(groups: groups, background: inputs.background)
    }

    private func apply(groups: [MenuBarProjectGroup], background: [AgentActivityState]) {
        let aggregate = MenuBarAggregateState(items: groups.flatMap(\.items), background: background)
        if groups != self.groups { self.groups = groups }
        if aggregate != self.aggregate { self.aggregate = aggregate }
    }

    /// Shows the agent's tab in the window that has it.
    func reveal(_ item: MenuBarAgentItem) {
        registry.revealSession(id: item.id)
    }
}

// MARK: - Menu-bar icon (app brandmark + state badge)

@MainActor
enum MenuBarStatusLabel {
    // Reuse one NSImage per (state, appearance, shimmer frame): the shimmer revisits
    // the same frame table every cycle, and handing AppKit the same instance lets its
    // symbol rasterization cache hit instead of re-rendering a fresh image per frame.
    @MainActor private static var iconCache: [String: NSImage] = [:]

    /// The glyph for `state` (the menu bar item's, `MenuBarStatusItem`).
    @MainActor
    static func icon(
        for state: MenuBarAggregateState,
        dark: Bool,
        shimmerFrame: Int
    ) -> NSImage {
        let normalizedFrame = state == .working ? shimmerFrame % MenuBarShimmer.frameCount : 0
        let key = "\(state)|\(dark)|\(normalizedFrame)"
        if let cached = iconCache[key] { return cached }
        let image: NSImage
        if state == .working {
            image = workingIcon(dark: dark, frame: normalizedFrame)
        } else {
            image = glyphImage(layerColors: paletteColors(for: state, dark: dark))
        }
        if iconCache.count > 240 {
            iconCache.removeAll(keepingCapacity: true)
        }
        iconCache[key] = image
        return image
    }

    // The working glyph is drawn from three stacked plate polygons (see `layerPaths`),
    // so it has three real, independently-tintable layers — top (0), middle (1),
    // bottom (2). This is why we draw the gem ourselves instead of using
    // `square.stack.3d.up.fill`, which only exposes two palette layers.
    private static let stackLayerCount = 3

    // The state is carried by the glyph itself: idle / no-agents stay monochrome,
    // working shimmers each plate over a dim base, and needs-input / error tint the
    // whole gem orange / red. Every state renders through the same three-plate glyph
    // (mono states pass a single color that fills every plate) so the icon never
    // changes size between states. MenuBarExtra flattens a colored SwiftUI label to a
    // template, so the image is baked non-template; the glyph color follows the
    // current appearance.
    private static func paletteColors(for state: MenuBarAggregateState, dark: Bool) -> [NSColor] {
        let glyph: NSColor = dark ? .white : NSColor(white: 0.12, alpha: 1)
        switch state {
        case .none, .idle, .working: return [glyph]
        case .attention: return [.systemOrange]
        case .error: return [.systemRed]
        }
    }

    // A highlight sweeps top → bottom through the stack: each layer rides its own
    // staggered copy of the same rest → peak → rest pulse, so the three planes light
    // up one after another. Purely a palette-alpha modulation — no per-frame
    // compositing — which keeps every frame a cheap symbol re-render.
    @MainActor
    private static func workingIcon(dark: Bool, frame: Int) -> NSImage {
        let glyph: NSColor = dark ? .white : NSColor(white: 0.12, alpha: 1)
        let phase = CGFloat(frame) / CGFloat(MenuBarShimmer.frameCount)
        let base = CGFloat(MenuBarShimmer.baseAlpha)
        let peak = CGFloat(MenuBarShimmer.peakAlpha)
        let width = CGFloat(MenuBarShimmer.pulseWidth)
        let stagger = CGFloat(MenuBarShimmer.layerStagger)

        // Plate 0 is the top of the gem, so pulsing in plate order sweeps the highlight
        // top → bottom.
        let colors: [NSColor] = (0..<stackLayerCount).map { layer in
            let layerPhase = wrappedPhase(phase - CGFloat(layer) * stagger)
            let pulse = layerPulse(layerPhase, width: width)
            let alpha = base + (peak - base) * pulse
            return glyph.withAlphaComponent(min(1, max(0, alpha)))
        }
        return glyphImage(layerColors: colors)
    }

    /// The size of every glyph image (the artwork plus padding).
    static var glyphSize: NSSize {
        NSSize(
            width: brandmarkBounds.width * glyphScale + glyphPadding * 2,
            height: brandmarkBounds.height * glyphScale + glyphPadding * 2
        )
    }

    /// An empty image of the glyph's size: the status item keeps its length
    /// while `workingLayer` draws the glyph over it.
    static let placeholderIcon: NSImage = {
        let image = NSImage(size: glyphSize, flipped: false) { _ in true }
        image.isTemplate = false
        return image
    }()

    /// The working glyph as layers: one shape per plate, each with its pulse
    /// as a repeating opacity animation, which the render server plays with
    /// nothing to do here per frame. The plates' resting opacity is the
    /// base, which is what a snapshot of the item (another display's menu
    /// bar) shows. `flipped`: the coordinates of the layer it goes in
    /// (a flipped view's), y down; `scale`: its screen's. Its frame is the
    /// glyph's size at the origin; its host centres it.
    static func workingLayer(dark: Bool, flipped: Bool, scale: CGFloat = 2) -> CALayer {
        let container = CALayer()
        container.bounds = CGRect(origin: .zero, size: glyphSize)
        container.anchorPoint = .zero
        container.contentsScale = scale
        let box = brandmarkBounds
        // Source (y-down) → the host's coordinates: as `glyphImage` (y up),
        // or with no flip when the host's are y down too.
        let transform = flipped
            ? AffineTransform(
                m11: glyphScale, m12: 0, m21: 0, m22: glyphScale,
                tX: glyphPadding - box.minX * glyphScale,
                tY: glyphPadding - box.minY * glyphScale
            )
            : AffineTransform(
                m11: glyphScale, m12: 0, m21: 0, m22: -glyphScale,
                tX: glyphPadding - box.minX * glyphScale,
                tY: glyphSize.height - glyphPadding + box.minY * glyphScale
            )
        let paths = brandmarkLayers()
        // Painted bottom → top, like the source art.
        for index in paths.indices.reversed() {
            let path = paths[index]
            path.transform(using: transform)
            let plate = CAShapeLayer()
            plate.frame = container.bounds
            plate.contentsScale = scale
            plate.path = path.cgPath
            plate.opacity = Float(MenuBarShimmer.baseAlpha)
            plate.add(pulseAnimation(plate: index), forKey: "pulse")
            container.addSublayer(plate)
        }
        colorWorkingLayer(container, dark: dark)
        return container
    }

    /// Sets the plates' colour for the appearance (`workingLayer`).
    static func colorWorkingLayer(_ layer: CALayer, dark: Bool) {
        let glyph: NSColor = dark ? .white : NSColor(white: 0.12, alpha: 1)
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        for case let plate as CAShapeLayer in layer.sublayers ?? [] {
            plate.fillColor = glyph.cgColor
        }
        CATransaction.commit()
    }

    /// One plate's pulse over a cycle: the curve `workingIcon` samples per
    /// frame, here sampled finely enough for the render server to play.
    static func pulseOpacities(plate: Int, samples: Int = 60) -> [Float] {
        let base = CGFloat(MenuBarShimmer.baseAlpha)
        let peak = CGFloat(MenuBarShimmer.peakAlpha)
        let width = CGFloat(MenuBarShimmer.pulseWidth)
        let stagger = CGFloat(MenuBarShimmer.layerStagger)
        return (0...samples).map { step in
            let phase = wrappedPhase(CGFloat(step) / CGFloat(samples) - CGFloat(plate) * stagger)
            return Float(min(1, max(0, base + (peak - base) * layerPulse(phase, width: width))))
        }
    }

    private static func pulseAnimation(plate: Int) -> CAAnimation {
        let values = pulseOpacities(plate: plate)
        let animation = CAKeyframeAnimation(keyPath: "opacity")
        animation.values = values
        animation.keyTimes = values.indices.map { NSNumber(value: Double($0) / Double(values.count - 1)) }
        animation.calculationMode = .linear
        animation.duration = MenuBarShimmer.duration
        animation.repeatCount = .infinity
        animation.isRemovedOnCompletion = false
        // A slow pulse: 30 frames a second is plenty, where a 120 Hz display
        // would otherwise have the render server draw it 120 times.
        animation.preferredFrameRateRange = CAFrameRateRange(minimum: 10, maximum: 30, preferred: 30)
        return animation
    }

    // The prototype's `layer-wave` curve as a scalar: 0 at rest, ramps to 1 at 40% of
    // the pulse window, falls back to 0 by the end of the window, then holds at rest.
    private static func layerPulse(_ phase: CGFloat, width: CGFloat) -> CGFloat {
        guard phase > 0, phase < width else { return 0 }
        let peakAt = width * 0.4
        let t = phase < peakAt ? phase / peakAt : 1 - (phase - peakAt) / (width - peakAt)
        return smoothstep(t)
    }

    // Cubic smoothstep — an ease-in-out that matches the prototype's CSS timing.
    private static func smoothstep(_ t: CGFloat) -> CGFloat {
        let x = min(max(t, 0), 1)
        return x * x * (3 - 2 * x)
    }

    private static func wrappedPhase(_ phase: CGFloat) -> CGFloat {
        let wrapped = phase.truncatingRemainder(dividingBy: 1)
        return wrapped < 0 ? wrapped + 1 : wrapped
    }

    // The Cherry brandmark's three stacked layers, exported from Figma
    // (file SVyjAEhWW272P9Ys90L1Ra, node 42:75 — the shorter variant) as an SVG whose
    // viewBox is the artwork's own bounds (14.66×13.87). Ordered top → bottom: `Top` is
    // a rounded square tilted into an isometric diamond; `Middle`/`Bottom` are the
    // chevron "wings". Drawing them ourselves — not an SF symbol — keeps each a real,
    // independently-tintable shape for the shimmer.
    private static let middleLayerPath = "M13.7745 6.65273C14.2127 6.87622 14.2127 7.23857 13.7745 7.46205L8.03166 10.3903C7.59342 10.6138 6.88254 10.6138 6.44429 10.3903L0.701486 7.46205C0.263239 7.23856 0.263239 6.87622 0.701486 6.65273L1.0358 6.48175C1.31945 6.33669 1.66922 6.3365 1.95307 6.48125L6.44429 8.77167C6.88254 8.99516 7.59342 8.99516 8.03166 8.77167L12.5222 6.48117C12.8059 6.33646 13.1556 6.33656 13.4392 6.48144L13.7745 6.65273Z"
    private static let bottomLayerPath = "M13.7745 9.96604C14.2127 10.1895 14.2127 10.5519 13.7745 10.7754L8.03166 13.7036C7.59342 13.9271 6.88254 13.9271 6.44429 13.7036L0.701486 10.7754C0.263239 10.5519 0.263239 10.1895 0.701486 9.96604L1.0358 9.79506C1.31945 9.65 1.66922 9.64981 1.95307 9.79456L6.44429 12.085C6.88254 12.3085 7.59342 12.3085 8.03166 12.085L12.5222 9.79448C12.8059 9.64977 13.1556 9.64987 13.4392 9.79475L13.7745 9.96604Z"

    // Points per source unit. The art is exported at its final menu-bar size, so we
    // render 1:1 rather than stretching it to fill — that's what lets a "shorter" Figma
    // variant read shorter. Raise this to scale the whole glyph uniformly.
    private static let glyphScale: CGFloat = 1
    private static let glyphPadding: CGFloat = 1

    // Build the three layer shapes in the source viewBox (y-down), ordered top → bottom
    // to match the incoming `layerColors`.
    private static func brandmarkLayers() -> [NSBezierPath] {
        let top = NSBezierPath(
            roundedRect: NSRect(x: 0, y: 0, width: 8.22825, height: 8.2284),
            xRadius: 1,
            yRadius: 1
        )
        // Figma's matrix(0.89085 0.454298 -0.89085 0.454298 7.33031 0.000239) tilts the
        // square into the isometric diamond and positions it.
        top.transform(using: AffineTransform(m11: 0.89085, m12: 0.454298, m21: -0.89085, m22: 0.454298, tX: 7.33031, tY: 0.000238533))
        return [top, parseSVGPath(middleLayerPath), parseSVGPath(bottomLayerPath)]
    }

    // Union bounds of the assembled artwork, in source coordinates (computed once).
    private static let brandmarkBounds: NSRect = {
        let layers = brandmarkLayers()
        return layers.dropFirst().reduce(layers[0].bounds) { $0.union($1.bounds) }
    }()

    // Draw the brandmark at `glyphScale`, filling each layer with its color
    // (`layerColors` runs top → bottom; fewer colors than layers repeats the last),
    // painting bottom → top like the source art. The image is sized to the artwork plus
    // a little padding and the menu bar centres it; the handler re-runs per scale so it
    // stays crisp on Retina.
    @MainActor
    private static func glyphImage(layerColors: [NSColor]) -> NSImage {
        let box = brandmarkBounds
        let size = NSSize(
            width: box.width * glyphScale + glyphPadding * 2,
            height: box.height * glyphScale + glyphPadding * 2
        )
        // Source (y-down) → image (y-up): scale, flip, drop the box origin, pad.
        let transform = AffineTransform(
            m11: glyphScale, m12: 0, m21: 0, m22: -glyphScale,
            tX: glyphPadding - box.minX * glyphScale,
            tY: size.height - glyphPadding + box.minY * glyphScale
        )
        let image = NSImage(size: size, flipped: false) { _ in
            let layers = brandmarkLayers()
            for layer in layers { layer.transform(using: transform) }
            for index in layers.indices.reversed() {
                layerColors[min(index, layerColors.count - 1)].setFill()
                layers[index].fill()
            }
            return true
        }
        image.isTemplate = false
        return image
    }

    // Minimal parser for the exported layer paths: absolute M / L / C / Z commands,
    // built in the source's own coordinate space.
    private static func parseSVGPath(_ definition: String) -> NSBezierPath {
        var spaced = ""
        for character in definition {
            if "MLCZmlcz".contains(character) { spaced += " \(character) " } else { spaced.append(character) }
        }
        let tokens = spaced.split(whereSeparator: { $0 == " " || $0 == "," })
        let path = NSBezierPath()
        var index = 0
        var command: Character = "M"
        func nextValue() -> CGFloat {
            defer { index += 1 }
            return index < tokens.count ? CGFloat(Double(tokens[index]) ?? 0) : 0
        }
        while index < tokens.count {
            let start = index
            if tokens[index].count == 1, let letter = tokens[index].first, "MLCZmlcz".contains(letter) {
                command = letter
                index += 1
            }
            switch command {
            case "M", "m":
                path.move(to: NSPoint(x: nextValue(), y: nextValue()))
                command = "L"
            case "L", "l":
                path.line(to: NSPoint(x: nextValue(), y: nextValue()))
            case "C", "c":
                let control1 = NSPoint(x: nextValue(), y: nextValue())
                let control2 = NSPoint(x: nextValue(), y: nextValue())
                let end = NSPoint(x: nextValue(), y: nextValue())
                path.curve(to: end, controlPoint1: control1, controlPoint2: control2)
            case "Z", "z":
                path.close()
            default:
                break
            }
            if index == start { index += 1 }
        }
        return path
    }
}

// MARK: - Dropdown panel

/// The menu bar's panel: agents in open tabs, then background sessions,
/// each under its project's name, so a row is only its own title. A row's
/// status uses the program status protocol's states (OSC 7501): a symbol
/// and colour only for the ones that tell the user something (needs them,
/// done, failed, working); a quiet row's is plain text. The program's own
/// message, what it asks or what it did, goes under its title.
struct MenuBarAgentsPanel: View {
    @ObservedObject var model: MenuBarAgentsModel
    /// This app's sessions no open tab shows (`BackgroundSessionsModel`).
    @ObservedObject var background: BackgroundSessionsModel
    @State private var listHeight: CGFloat = 96
    /// Agents only (Settings › Sessions): background terminals and
    /// commands are left out.
    @AppStorage(MenuBarPanelFilter.agentsOnlyKey) private var agentsOnly = false

    // Grow the panel to fit its rows so a handful of agents never scrolls; only once
    // the list would exceed this height does it start scrolling.
    private static let maxListHeight: CGFloat = 520

    /// The background sessions a list shows (`MenuBarPanelFilter`).
    private func shown(in list: BackgroundSessionsModel) -> [BackgroundSession] {
        list.sessions.filter {
            MenuBarPanelFilter.shows($0, isUnread: list.unreadSessionIDs.contains($0.id), agentsOnly: agentsOnly)
        }
    }

    private var showsBackground: Bool {
        ([background] + background.devices).contains { !shown(in: $0).isEmpty }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            if model.groups.isEmpty && !showsBackground {
                Text(agentsOnly ? "No agents" : "No agents or background sessions")
                    .font(.system(size: 13))
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.horizontal, 16)
                    .padding(.vertical, 18)
            } else {
                // Agents and background sessions scroll together, under the one cap.
                ScrollView {
                    VStack(alignment: .leading, spacing: 0) {
                        if !model.groups.isEmpty {
                            agentList
                        }
                        if !model.groups.isEmpty, showsBackground {
                            Divider().padding(.horizontal, 12).padding(.top, 6)
                        }
                        if showsBackground {
                            backgroundSection
                        }
                    }
                    .padding(.bottom, 6)
                    .onGeometryChange(for: CGFloat.self) { $0.size.height } action: { listHeight = $0 }
                }
                .frame(height: min(listHeight, Self.maxListHeight))
                .scrollBounceBehavior(.basedOnSize)
            }

            Divider()

            footer
        }
        .frame(width: 340)
        .onAppear { background.panelDidAppear() }
        .onDisappear { background.panelDidDisappear() }
    }

    private var agentList: some View {
        VStack(alignment: .leading, spacing: 0) {
            MenuBarSectionHeader(title: "Agents")
            ForEach(model.groups) { group in
                MenuBarProjectHeader(name: group.projectName)
                ForEach(group.items) { item in
                    MenuBarSessionRow(
                        glyph: AnyView(MenuBarAgentGlyph(agentKey: item.agentKey)),
                        title: item.title.isEmpty ? "Agent" : item.title,
                        message: item.message,
                        status: item.status ?? MenuBarRowStatus(label: "Running", tone: .busy),
                        isUnread: item.isUnread,
                        help: "Show its tab",
                        open: { model.reveal(item) }
                    )
                }
            }
        }
    }

    // Sessions of closed windows or tabs that keep running: a click shows one in a
    // tab (reopening its window); End asks inline, never with an alert, which would
    // take focus and close the panel. End All asks on a project window.
    private var backgroundSection: some View {
        VStack(alignment: .leading, spacing: 0) {
            MenuBarSectionHeader(title: "Background sessions") {
                HStack(spacing: 10) {
                    if background.allSessions.contains(where: { !$0.isRunning }) {
                        Button("Clear Ended") { background.clearEnded() }
                            .help("Remove every background session whose program ended")
                    }
                    Button("End All…") {
                        // After the click: the confirmation may activate a project window,
                        // which closes this panel.
                        DispatchQueue.main.async { background.confirmEndAll() }
                    }
                    .help("End every background session")
                }
                .buttonStyle(.plain)
                .font(.system(size: 11))
                .foregroundStyle(.secondary)
            }
            // This Mac's, then each device's under its name (phase 3).
            let devices = background.devices.filter { !shown(in: $0).isEmpty }
            if !devices.isEmpty, !shown(in: background).isEmpty {
                deviceHeader("This Mac")
            }
            rows(of: background)
            ForEach(devices, id: \.localSessions.profile.host) { device in
                deviceHeader(device.device?.name ?? device.localSessions.profile.displayName)
                rows(of: device)
            }
        }
    }

    private func deviceHeader(_ name: String) -> some View {
        HStack(spacing: 5) {
            Image(systemName: name == "This Mac" ? "laptopcomputer" : "desktopcomputer")
            Text(name)
        }
        .font(.system(size: 11, weight: .medium))
        .foregroundStyle(.secondary)
        .padding(.horizontal, 16)
        .padding(.top, 8)
        .padding(.bottom, 0)
    }

    /// A list's sessions under their projects' names (the list is sorted by
    /// project).
    private func rows(of list: BackgroundSessionsModel) -> some View {
        ForEach(MenuBarBackgroundGroup.groups(of: shown(in: list))) { group in
            MenuBarProjectHeader(name: group.projectName)
            ForEach(group.sessions) { item in
                MenuBarBackgroundSessionRow(
                    item: item,
                    isUnread: list.unreadSessionIDs.contains(item.id),
                    open: { list.open(item) },
                    end: { list.end(item) }
                )
            }
        }
    }

    private var footer: some View {
        VStack(spacing: 1) {
            MenuBarUpdateRow(status: AppUpdater.shared.status) { title in
                MenuBarActionLabel(title: title, shortcut: nil)
            }

            SettingsLink {
                MenuBarActionLabel(title: "Settings…", shortcut: CherryShortcut.settings.display)
            }
            .buttonStyle(.plain)

            Button {
                NSApp.terminate(nil)
            } label: {
                MenuBarActionLabel(title: "Quit Cherry", shortcut: CherryShortcut.quit.display)
            }
            .buttonStyle(.plain)
        }
        .padding(.top, 5)
        .padding(.bottom, 6)
    }
}

/// Which background sessions the panel lists: with Settings › Sessions'
/// "Show only agents in the menu bar", agents;
/// otherwise every one but a shell at rest (running no command, reporting
/// nothing, with no news), which says nothing worth a row. Ended ones stay
/// for their exit.
enum MenuBarPanelFilter {
    static let agentsOnlyKey = "menuBar.agentsOnly"

    static func shows(_ session: BackgroundSession, isUnread: Bool, agentsOnly: Bool) -> Bool {
        if agentsOnly { return session.kind == .agent }
        guard session.kind == .terminal, session.isRunning, !session.isBusy, !isUnread else { return true }
        switch session.programState {
        case nil, .idle?, .unknown?: return false
        case .working?, .blocked?, .done?, .error?: return true
        }
    }
}

/// Consecutive background sessions of one project (`BackgroundSessions.classify`
/// sorts them by project).
struct MenuBarBackgroundGroup: Identifiable, Equatable {
    let projectName: String
    let sessions: [BackgroundSession]
    var id: String { projectName + "\u{0}" + (sessions.first?.id ?? "") }

    static func groups(of sessions: [BackgroundSession]) -> [MenuBarBackgroundGroup] {
        var groups: [MenuBarBackgroundGroup] = []
        for session in sessions {
            if let last = groups.last, last.projectName == session.projectName {
                groups[groups.count - 1] = MenuBarBackgroundGroup(projectName: last.projectName, sessions: last.sessions + [session])
            } else {
                groups.append(MenuBarBackgroundGroup(projectName: session.projectName, sessions: [session]))
            }
        }
        return groups
    }
}

private struct MenuBarSectionHeader<Trailing: View>: View {
    let title: String
    let trailing: Trailing

    init(title: String, @ViewBuilder trailing: () -> Trailing = { EmptyView() }) {
        self.title = title
        self.trailing = trailing()
    }

    var body: some View {
        HStack(spacing: 8) {
            Text(title)
                .font(.system(size: 12, weight: .semibold))
                .foregroundStyle(.secondary)
            Spacer(minLength: 8)
            trailing
        }
        .padding(.horizontal, 16)
        .padding(.top, 12)
        .padding(.bottom, 2)
    }
}

private struct MenuBarProjectHeader: View {
    let name: String

    var body: some View {
        HStack(spacing: 5) {
            Image(systemName: "folder")
                .font(.system(size: 10))
            Text(name)
                .lineLimit(1)
                .truncationMode(.tail)
        }
        .font(.system(size: 11, weight: .medium))
        .foregroundStyle(.tertiary)
        .padding(.horizontal, 16)
        .padding(.top, 8)
        .padding(.bottom, 2)
    }
}

/// A row: its glyph, its title (bold while it has news the user has not
/// seen), the program's message under it, and its status on the right.
/// `trailing` replaces the status while hovered (a background session's
/// End).
private struct MenuBarSessionRow<Trailing: View>: View {
    let glyph: AnyView
    let title: String
    let message: String
    let status: MenuBarRowStatus
    let isUnread: Bool
    let help: String
    let open: () -> Void
    var onHover: (Bool) -> Void = { _ in }
    @ViewBuilder var trailing: () -> Trailing
    @State private var isHovering = false

    var body: some View {
        VStack(alignment: .leading, spacing: 1) {
            HStack(spacing: 8) {
                Button(action: open) {
                    HStack(spacing: 8) {
                        glyph
                            .frame(width: 14, height: 14)
                        Text(title)
                            .font(.system(size: 13, weight: isUnread ? .semibold : .regular))
                            .lineLimit(1)
                            .truncationMode(.tail)
                        Spacer(minLength: 8)
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .help(help)

                if isHovering {
                    trailing()
                } else {
                    MenuBarStatusBadge(status: status)
                }
            }
            if !message.isEmpty, message != title {
                // Under the title, across the row's width.
                Button(action: open) {
                    Text(message)
                        .font(.system(size: 11))
                        .foregroundStyle(.secondary)
                        .lineLimit(2)
                        .truncationMode(.tail)
                        .fixedSize(horizontal: false, vertical: true)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(.leading, 22)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .help(help)
            }
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 5)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(MenuBarRowHighlight(isActive: isHovering))
        .onHover { hovering in
            isHovering = hovering
            onHover(hovering)
        }
        .padding(.horizontal, 6)
    }
}

extension MenuBarSessionRow where Trailing == MenuBarStatusBadge {
    init(glyph: AnyView, title: String, message: String, status: MenuBarRowStatus, isUnread: Bool, help: String, open: @escaping () -> Void) {
        self.glyph = glyph
        self.title = title
        self.message = message
        self.status = status
        self.isUnread = isUnread
        self.help = help
        self.open = open
        self.trailing = { MenuBarStatusBadge(status: status) }
    }
}

/// A status: a symbol and its label in the tone's colour for the states
/// that tell the user something, a spinner for working, plain secondary
/// text for the rest.
struct MenuBarStatusBadge: View {
    let status: MenuBarRowStatus

    var body: some View {
        HStack(spacing: 4) {
            switch status.tone {
            case .working:
                ProgressView()
                    .controlSize(.mini)
                    .scaleEffect(0.8)
                    .frame(width: 12, height: 12)
            case .attention, .done, .failed:
                Image(systemName: Self.symbol(for: status.tone))
                    .font(.system(size: 11, weight: .semibold))
            case .busy, .quiet:
                EmptyView()
            }
            Text(status.label)
                .font(.system(size: 11, weight: status.tone == .attention ? .semibold : .regular))
                .lineLimit(1)
        }
        .foregroundStyle(Self.color(for: status.tone))
        .fixedSize()
    }

    static func symbol(for tone: MenuBarRowStatus.Tone) -> String {
        switch tone {
        case .attention: "exclamationmark.circle.fill"
        case .done: "checkmark.circle.fill"
        case .failed: "xmark.octagon.fill"
        case .working, .busy, .quiet: ""
        }
    }

    static func color(for tone: MenuBarRowStatus.Tone) -> Color {
        switch tone {
        case .attention: Color(nsColor: .systemOrange)
        case .done: Color(nsColor: .systemGreen)
        case .failed: Color(nsColor: .systemRed)
        case .working: Color(nsColor: .systemBlue)
        case .busy: Color(nsColor: .secondaryLabelColor)
        case .quiet: Color(nsColor: .tertiaryLabelColor)
        }
    }
}

// A background session: its kind's glyph, its name and what it does now.
// Hovering swaps the status for End; a running session's End asks once more
// inline ("End Session"), an ended one is only removed. The confirmation takes the
// same spot, so it ignores clicks for a moment: a double click on End is not a yes.
private struct MenuBarBackgroundSessionRow: View {
    let item: BackgroundSession
    /// It had a bell or notification, or its program finished, failed or
    /// waited for the user, since it went to the background.
    let isUnread: Bool
    let open: () -> Void
    let end: () -> Void
    @State private var isConfirmingEnd = false
    @State private var confirmationShownAt = Date.distantPast

    var body: some View {
        MenuBarSessionRow(
            glyph: AnyView(glyph),
            title: BackgroundSessionPresentation.rowTitle(of: item),
            message: item.programMessage,
            status: BackgroundSessionPresentation.menuBarStatus(of: item),
            isUnread: isUnread,
            help: "Show in a tab",
            open: open,
            onHover: { if !$0 { isConfirmingEnd = false } },
            trailing: { trailing }
        )
    }

    @ViewBuilder
    private var glyph: some View {
        switch item.kind {
        case .agent:
            MenuBarAgentGlyph(agentKey: item.agentKey ?? item.title)
        case .command, .terminal:
            // What it runs, by the logo its sidebar row shows (`sc ui`,
            // `python3.15`), else its kind's symbol.
            if let name = SidebarTerminalProgramFormatter.logoResourceName(
                command: BackgroundSessionPresentation.rowTitle(of: item),
                foreground: item.foregroundName
            ), let image = AgentLogoLoader.image(named: name) {
                MenuBarLogo(image: image)
            } else {
                Image(systemName: item.kind == .command ? "play.fill" : "terminal")
                    .font(.system(size: item.kind == .command ? 10 : 11))
                    .foregroundStyle(.secondary)
            }
        }
    }

    @ViewBuilder
    private var trailing: some View {
        if item.isRunning {
            if isConfirmingEnd {
                Button {
                    guard BackgroundSessionPresentation.acceptsConfirmation(shownAt: confirmationShownAt) else { return }
                    end()
                } label: {
                    Text("End Session")
                        .font(.system(size: 11, weight: .medium))
                        .foregroundStyle(.white)
                        .padding(.horizontal, 7)
                        .padding(.vertical, 2)
                        .background(Capsule().fill(Color(nsColor: .systemRed)))
                }
                .buttonStyle(.plain)
                .help("End this session: its program stops.")
            } else {
                Button {
                    confirmationShownAt = Date()
                    isConfirmingEnd = true
                } label: {
                    Label("End", systemImage: "xmark.circle")
                        .font(.system(size: 11))
                        .foregroundStyle(.secondary)
                }
                .buttonStyle(.plain)
                .help("End this session: its program stops.")
            }
        } else {
            Button("Remove", action: end)
                .buttonStyle(.plain)
                .font(.system(size: 11))
                .foregroundStyle(.secondary)
                .help("Remove this ended session and its final screen.")
        }
    }
}

// Brand glyph for the agent (Claude, Codex, …), rendered as a template so it tints
// to the label color and reads consistently in both light and dark menus. Falls back
// to a neutral terminal glyph so the leading column stays aligned for every row.
private struct MenuBarAgentGlyph: View {
    let agentKey: String

    var body: some View {
        if let name = AgentToolBrand.logoResourceName(forAgentKey: agentKey),
           let image = AgentLogoLoader.image(named: name) {
            MenuBarLogo(image: image)
        } else {
            Image(systemName: "terminal")
                .font(.system(size: 11))
                .foregroundStyle(.secondary)
        }
    }
}

/// A logo as a template, tinted to the label colour.
private struct MenuBarLogo: View {
    let image: NSImage

    var body: some View {
        Image(nsImage: image)
            .resizable()
            .renderingMode(.template)
            .scaledToFit()
            .foregroundStyle(Color.primary.opacity(0.85))
    }
}

/// Loads an agent's or program's logo SVG (`Resources/AgentLogos`, `ProgramLogos`) for template rendering;
/// the menu-bar agent list and the Omni bar share it.
enum AgentLogoLoader {
    @MainActor private static var cache: [String: NSImage?] = [:]
    @MainActor static func image(named name: String) -> NSImage? {
        if let cached = cache[name] { return cached }
        // `.process` flattens the resource tree, so the SVGs live at the bundle root,
        // not under AgentLogos/ — try the subdirectory first, then the flattened path.
        let url = CherryResources.bundle.url(forResource: name, withExtension: "svg", subdirectory: "AgentLogos")
            ?? CherryResources.bundle.url(forResource: name, withExtension: "svg", subdirectory: "ProgramLogos")
            ?? CherryResources.bundle.url(forResource: name, withExtension: "svg")
        let image = url.flatMap { NSImage(contentsOf: $0) }
        cache[name] = image
        return image
    }
}

// A footer action row (Settings…, Quit) styled like the agent rows: label left,
// right-aligned tertiary ⌘-shortcut hint, neutral inset highlight on hover.
private struct MenuBarActionLabel: View {
    let title: String
    let shortcut: String?
    @State private var isHovering = false

    var body: some View {
        HStack(spacing: 8) {
            Text(title)
                .font(.system(size: 13))
            Spacer(minLength: 8)
            if let shortcut {
                Text(shortcut)
                    .font(.system(size: 11))
                    .foregroundStyle(.tertiary)
            }
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 6)
        .frame(maxWidth: .infinity, alignment: .leading)
        .contentShape(Rectangle())
        .background(MenuBarRowHighlight(isActive: isHovering))
        .onHover { isHovering = $0 }
        .padding(.horizontal, 6)
    }
}

private struct MenuBarRowHighlight: View {
    let isActive: Bool
    var body: some View {
        RoundedRectangle(cornerRadius: 6)
            .fill(isActive ? Color.primary.opacity(0.09) : Color.clear)
    }
}
