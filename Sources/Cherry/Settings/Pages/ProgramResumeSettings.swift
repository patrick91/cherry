import SwiftUI

/// Settings › Sessions › Resume programs: whether a tab the system ended
/// (a restart or log out of the Mac, a lost holder) runs its program's
/// reported resume command by itself (`TerminalSettings.resumePrograms`),
/// the built-in rules (`ProgramResumeRule.builtIns`, each can be turned
/// off) and the user's own (`CustomProgramResumeRule`), as Rex's trust
/// rules (https://www.superlogical.com/rex/docs/customize/resume-rules).
struct ProgramResumeSettingsSection: View {
    @ObservedObject var settings: TerminalSettings

    @State private var isAddingRule = false

    var body: some View {
        let automatic = SettingsSourceState.terminal(.resumePrograms, in: settings)
        SettingsSection("Resume programs", caption: Self.caption) {
            SettingsLinkButton("+ Add Rule…") { isAddingRule = true }
        } content: {
            SettingsItem(
                id: .sessionsResumePrograms,
                TerminalSettings.Setting.resumePrograms.title,
                help: Self.automaticHelp,
                source: automatic
            ) {
                Toggle(TerminalSettings.Setting.resumePrograms.title, isOn: $settings.resumePrograms)
                    .settingsSwitch()
                    .disabled(!automatic.source.isEditable)
            }
            ForEach(ProgramResumeRule.builtIns, id: \.name) { rule in
                SettingsListItem {
                    SettingsListLabel(
                        Self.displayName(of: rule), subtitle: rule.commandText, monospacedSubtitle: true
                    ) {
                        SettingsTag("Built in")
                    }
                } trailing: {
                    Toggle("Trust \(Self.displayName(of: rule))", isOn: builtInBinding(rule.name))
                        .settingsSwitch()
                        .disabled(!settings.resumePrograms)
                }
                .help(Self.builtInHelp(rule))
            }
            ForEach(settings.resumeRules.custom) { rule in
                SettingsListItem {
                    SettingsListLabel(
                        rule.rule?.name ?? rule.command,
                        subtitle: Self.subtitle(of: rule),
                        monospacedSubtitle: true
                    ) {
                        if let problem = rule.problem {
                            SettingsTag("Not a rule", style: .warning)
                                .help(problem)
                        }
                    }
                } trailing: {
                    Toggle("Trust \(rule.command)", isOn: customBinding(rule.id))
                        .settingsSwitch()
                        .disabled(!settings.resumePrograms || rule.problem != nil)
                    SettingsIconButton("Remove Rule", systemImage: "minus", accessibilityLabel: "Remove \(rule.command)") {
                        settings.resumeRules.custom.removeAll { $0.id == rule.id }
                    }
                }
            }
        }
        .sheet(isPresented: $isAddingRule) {
            AddProgramResumeRuleSheet { rule in
                settings.resumeRules.custom.append(rule)
            }
        }
    }

    private func builtInBinding(_ name: String) -> Binding<Bool> {
        Binding {
            !settings.resumeRules.disabledBuiltIns.contains(name)
        } set: { on in
            settings.resumeRules.disabledBuiltIns.removeAll { $0 == name }
            if !on { settings.resumeRules.disabledBuiltIns.append(name) }
        }
    }

    private func customBinding(_ id: UUID) -> Binding<Bool> {
        Binding {
            settings.resumeRules.custom.first { $0.id == id }?.enabled ?? false
        } set: { on in
            guard let index = settings.resumeRules.custom.firstIndex(where: { $0.id == id }) else { return }
            settings.resumeRules.custom[index].enabled = on
        }
    }

    static func displayName(of rule: ProgramResumeRule) -> String {
        switch rule.name {
        case "claude": "Claude Code"
        case "codex": "Codex"
        case "opencode": "OpenCode"
        default: rule.name
        }
    }

    static func subtitle(of rule: CustomProgramResumeRule) -> String {
        rule.directories.isEmpty ? rule.command : "\(rule.command)  ·  in \(rule.directories.joined(separator: ", "))"
    }

    static func builtInHelp(_ rule: ProgramResumeRule) -> String {
        switch rule.name {
        case "claude":
            "Resumes Claude Code in its conversation, with the flags that shape a session (--model, --permission-mode, …). One started with --print, or a flag the rule does not list, is not resumed. Also resumes the conversation of a Claude Code agent tab."
        case "codex":
            "Resumes Codex in its session. Also resumes the conversation of a Codex agent tab."
        default:
            "Resumes \(displayName(of: rule)) when it reports \(rule.commandText)."
        }
    }

    static let automaticHelp = "After the Mac restarts or logs out, or a session's host crashes, a tab whose program said how to bring it back (OSC 7577) runs that command by itself when a rule below trusts it. Others say Resume."

    static let caption = "A rule is the start of the command, such as nvim -S <path under ~/.local/state/nvim/sessions>, with <uuid>, <id>, <path under FOLDER> and a|b for either, and nothing after it. Cherry also checks that the program that reported is the one the command starts, and that only a shell runs it. Cherry never resumes a program by itself twice in a row."
}

/// Adds a resume rule: its command and, optionally, the folders it may
/// resume in; Add is enabled once the command is a rule.
private struct AddProgramResumeRuleSheet: View {
    let add: (CustomProgramResumeRule) -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var command = ""
    @State private var folders = ""

    var body: some View {
        let rule = CustomProgramResumeRule(command: command, directories: directories)
        let problem = command.trimmingCharacters(in: .whitespaces).isEmpty ? nil : rule.problem
        VStack(alignment: .leading, spacing: 14) {
            Text("Add Resume Rule")
                .font(.headline)
            VStack(alignment: .leading, spacing: 6) {
                Text("Command")
                    .font(SettingsDesign.Fonts.rowTitle)
                TextField("nvim -S <path under ~/.local/state/nvim/sessions>", text: $command)
                    .settingsTextField(mono: true)
                    .labelsHidden()
                Text(problem ?? "The start of the command the program reports. Nothing may follow it.")
                    .font(SettingsDesign.Fonts.help)
                    .foregroundStyle(problem == nil ? AnyShapeStyle(.secondary) : AnyShapeStyle(.red))
                    .fixedSize(horizontal: false, vertical: true)
            }
            VStack(alignment: .leading, spacing: 6) {
                Text("Only in folders")
                    .font(SettingsDesign.Fonts.rowTitle)
                TextField("Any folder", text: $folders)
                    .settingsTextField(mono: true)
                    .labelsHidden()
                Text("Separate folders with commas, such as ~/code. The program resumes in one of them or a folder inside.")
                    .font(SettingsDesign.Fonts.help)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Button("Add") {
                    add(rule)
                    dismiss()
                }
                .keyboardShortcut(.defaultAction)
                .disabled(rule.rule == nil)
            }
        }
        .padding(20)
        .frame(width: 460)
    }

    private var directories: [String] {
        folders.split(separator: ",").map { $0.trimmingCharacters(in: .whitespaces) }.filter { !$0.isEmpty }
    }
}

extension SettingsRowID {
    static let sessionsResumePrograms: Self = "sessions.resume.automatic"
}
