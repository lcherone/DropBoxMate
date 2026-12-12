import AppKit
import SwiftUI

/// Shared colors for the desktop interface and application mark.
enum Brand {
    static let ink = Color(red: 21/255, green: 42/255, blue: 36/255)
    static let forest = Color(red: 23/255, green: 98/255, blue: 76/255)
    static let mint = Color(red: 169/255, green: 243/255, blue: 203/255)
    static let accent = Color(nsColor: NSColor(name: nil) { appearance in
        appearance.bestMatch(from: [.darkAqua, .aqua]) == .darkAqua
            ? NSColor(srgbRed: 169/255, green: 243/255, blue: 203/255, alpha: 1)
            : NSColor(srgbRed: 23/255, green: 98/255, blue: 76/255, alpha: 1)
    })
    static let warning = Color(nsColor: NSColor(name: nil) { appearance in
        appearance.bestMatch(from: [.darkAqua, .aqua]) == .darkAqua
            ? NSColor(srgbRed: 255/255, green: 180/255, blue: 94/255, alpha: 1)
            : NSColor(srgbRed: 133/255, green: 67/255, blue: 0, alpha: 1)
    })

    /// Use a neutral secondary surface behind navigation and forms.
    static func canvas(_ scheme: ColorScheme) -> Color {
        scheme == .dark ? Color(white: 37/255) : Color(white: 245/255)
    }

    /// Set the field border according to appearance.
    static func border(_ scheme: ColorScheme) -> Color {
        scheme == .dark ? .white.opacity(0.15) : Color(white: 217/255)
    }
}

/// A folder and drive shared by the app icon and sidebar.
struct BrandMark: View {
    var body: some View {
        GeometryReader { proxy in
            let side = min(proxy.size.width, proxy.size.height)
            ZStack {
                RoundedRectangle(cornerRadius: side * 0.24)
                    .fill(LinearGradient(
                        colors: [Color(red: 38/255, green: 77/255, blue: 63/255), Brand.ink],
                        startPoint: .topLeading, endPoint: .bottomTrailing
                    ))
                Path { path in
                    path.move(to: CGPoint(x: side * 0.24, y: side * 0.52))
                    path.addLine(to: CGPoint(x: side * 0.28, y: side * 0.29))
                    path.addLine(to: CGPoint(x: side * 0.41, y: side * 0.29))
                    path.addLine(to: CGPoint(x: side * 0.48, y: side * 0.36))
                    path.addLine(to: CGPoint(x: side * 0.72, y: side * 0.36))
                    path.addLine(to: CGPoint(x: side * 0.76, y: side * 0.52))
                }.stroke(.white, style: StrokeStyle(lineWidth: side * 0.055, lineCap: .round, lineJoin: .round))
                RoundedRectangle(cornerRadius: side * 0.065)
                    .fill(Brand.mint)
                    .frame(width: side * 0.61, height: side * 0.25)
                    .position(x: side * 0.5, y: side * 0.62)
                Capsule()
                    .fill(Brand.ink)
                    .frame(width: side * 0.16, height: side * 0.044)
                    .position(x: side * 0.35, y: side * 0.62)
                Circle()
                    .fill(Brand.forest)
                    .frame(width: side * 0.064, height: side * 0.064)
                    .position(x: side * 0.68, y: side * 0.62)
            }.frame(width: side, height: side)
        }.aspectRatio(1, contentMode: .fit).accessibilityHidden(true)
    }
}

/// A form heading with an optional instruction.
struct FormHeading: View {
    let title: String
    let symbol: String
    let subtitle: String

    var body: some View {
        HStack(alignment: .top, spacing: 12) {
            Image(systemName: symbol)
                .font(.system(size: 18, weight: .semibold))
                .foregroundStyle(Brand.accent)
                .frame(width: 38, height: 38)
                .background(Brand.accent.opacity(0.11), in: RoundedRectangle(cornerRadius: 10))
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 4) {
                Text(title).font(.title2.weight(.semibold)).accessibilityAddTraits(.isHeader)
                if !subtitle.isEmpty { Text(subtitle).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true) }
            }
        }.frame(maxWidth: .infinity, alignment: .leading)
    }
}

/// A labelled text input with room for an inline validation error.
struct LabelledField: View {
    let title: String
    let placeholder: String
    @Binding var text: String
    var symbol: String? = nil
    var issue: String? = nil
    var unit: String? = nil
    @Environment(\.colorScheme) private var scheme
    @FocusState private var focused: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(title).font(.subheadline.weight(.semibold))
            HStack(spacing: 8) {
                if let symbol { Image(systemName: symbol).foregroundStyle(.secondary).accessibilityHidden(true) }
                TextField(title, text: $text, prompt: Text(placeholder))
                    .textFieldStyle(.plain).labelsHidden().focused($focused)
                    .accessibilityLabel(title).accessibilityHint(issue ?? "")
                if let unit { Text(unit).font(.caption).foregroundStyle(.secondary) }
            }
            .padding(.horizontal, 10).padding(.vertical, 8)
            .background(Color(nsColor: .textBackgroundColor), in: RoundedRectangle(cornerRadius: 7))
            .overlay {
                RoundedRectangle(cornerRadius: 7)
                    .strokeBorder(issue == nil ? (focused ? Brand.accent : Brand.border(scheme)) : .red,
                                  lineWidth: focused ? 1.5 : 1)
                    .allowsHitTesting(false)
            }
            if let issue { Text(issue).font(.caption).foregroundStyle(.red) }
        }
    }
}

/// An action row with consistent sheet spacing.
struct FormFooter<Actions: View>: View {
    @ViewBuilder let actions: () -> Actions

    var body: some View {
        VStack(spacing: 0) {
            Divider()
            HStack(spacing: 10, content: actions).padding(.horizontal, 24).padding(.vertical, 14)
        }.background(.regularMaterial)
    }
}

/// Path formats accepted by the desktop forms.
enum PathInputKind: Equatable {
    case existing, absolute, relative
    case restore(suggestedName: String)

    var placeholder: String {
        self == .relative ? "Projects/Design" : "/Users/…"
    }

    /// Validate the shape of the path while leaving permissions and ownership to the service.
    func issue(for path: String) -> String? {
        if path.isEmpty { return nil }
        if self == .relative {
            let parts = path.split(separator: "/", omittingEmptySubsequences: false)
            return parts.contains { $0.isEmpty || $0 == ".." || $0 == "." }
                ? "Enter a path relative to Dropbox, such as Projects/Design." : nil
        }
        if !path.hasPrefix("/") { return "Enter an absolute path starting with /." }
        if self == .existing && !FileManager.default.fileExists(atPath: path) {
            return "Choose an existing file or folder."
        }
        return nil
    }
}

/// The action to run after dismissal or the error to display by the path field.
enum PathSubmission {
    case ready(() -> Void)
    case rejected(String)
}

/// A path-entry sheet that preserves keyboard navigation and exposes validation.
struct LocalPathView: View {
    let title: String
    let label: String
    let kind: PathInputKind
    let prepare: (String, @escaping (PathSubmission) -> Void) -> Void
    let select: (@escaping () -> Void) -> Void
    let cancel: () -> Void
    @State private var path = ""
    @State private var submitting = false
    @State private var submissionIssue: String?
    @Environment(\.colorScheme) private var scheme

    private var canContinue: Bool { !submitting && !path.isEmpty && kind.issue(for: path) == nil }

    var body: some View {
        VStack(spacing: 0) {
            VStack(alignment: .leading, spacing: 16) {
                FormHeading(title: title, symbol: "folder",
                            subtitle: restoreName == nil ? "" : "Choose a folder or enter a new path outside Dropbox.")
                if let restoreName {
                    Button("Choose Folder…") { chooseRestoreFolder(for: restoreName) }
                        .disabled(submitting)
                }
                LabelledField(title: label, placeholder: kind.placeholder, text: $path, symbol: "folder",
                              issue: kind.issue(for: path) ?? submissionIssue)
                    .onChange(of: path) { _ in submissionIssue = nil }
                    .onSubmit(continueWithPath)
            }.padding(24)
            FormFooter {
                Button("Cancel", action: cancel).keyboardShortcut(.cancelAction)
                Spacer()
                if submitting {
                    ProgressView().controlSize(.small).accessibilityLabel("Checking path")
                }
                Button("Continue", action: continueWithPath)
                    .buttonStyle(BrandPrimaryButton()).keyboardShortcut(.defaultAction)
                    .disabled(!canContinue)
            }
        }.frame(width: 490).background(Brand.canvas(scheme))
    }

    /// Returns the original item's name for a new restore destination.
    private var restoreName: String? {
        guard case .restore(let suggestedName) = kind else { return nil }
        return suggestedName
    }

    /// Fill in a path under the chosen folder for review before sending it to the service.
    private func chooseRestoreFolder(for name: String) {
        let panel = NSOpenPanel()
        panel.canChooseFiles = false
        panel.canChooseDirectories = true
        panel.allowsMultipleSelection = false
        panel.prompt = "Use Folder"
        if path.hasPrefix("/") {
            panel.directoryURL = URL(fileURLWithPath: path).deletingLastPathComponent()
        }
        panel.begin { result in
            if result == .OK, let folder = panel.url {
                path = folder.appendingPathComponent(name).path
            }
        }
    }

    /// Submit from either the path field or the Continue button after validating the same value.
    private func continueWithPath() {
        guard canContinue else { return }
        let submittedPath = path
        submitting = true
        submissionIssue = nil
        prepare(submittedPath) { result in
            submitting = false
            guard path == submittedPath else { return }
            switch result {
            case .ready(let complete): select(complete)
            case .rejected(let error): submissionIssue = error
            }
        }
    }
}

/// A primary button that uses brand colors in both appearances.
struct BrandPrimaryButton: ButtonStyle {
    @Environment(\.isEnabled) private var enabled
    @Environment(\.colorScheme) private var scheme
    @Environment(\.isFocused) private var focused

    func makeBody(configuration: Configuration) -> some View {
        let dark = scheme == .dark
        let fill = dark ? Brand.mint : Brand.forest
        configuration.label
            .font(.body.weight(.semibold))
            .foregroundStyle(enabled ? (dark ? Brand.ink : .white) : Color.secondary)
            .padding(.horizontal, 13).padding(.vertical, 6)
            .background(enabled ? fill.opacity(configuration.isPressed ? 0.78 : 1) :
                Color(nsColor: .controlBackgroundColor), in: RoundedRectangle(cornerRadius: 7))
            .overlay {
                RoundedRectangle(cornerRadius: 7)
                    .strokeBorder(focused && enabled ? Brand.accent : Brand.border(scheme),
                                  lineWidth: focused ? 2 : 1)
                    .allowsHitTesting(false)
            }
            .contentShape(Rectangle())
    }
}

/// A compact single-selection control using the application's accent.
struct FormChoices: View {
    let options: [(id: String, title: String)]
    @Binding var choice: String
    @Environment(\.colorScheme) private var scheme

    var body: some View {
        HStack(spacing: 3) {
            ForEach(options, id: \.id) { option in
                let selected = choice == option.id
                Button { choice = option.id } label: {
                    Text(option.title)
                        .font(.subheadline.weight(selected ? .semibold : .regular))
                        .foregroundStyle(selected ? Brand.accent : .primary)
                        .frame(maxWidth: .infinity).padding(.vertical, 6)
                        .background(selected ? Brand.accent.opacity(0.12) : .clear, in: RoundedRectangle(cornerRadius: 5))
                        .contentShape(Rectangle())
                }.buttonStyle(.plain).accessibilityAddTraits(selected ? [.isSelected] : [])
            }
        }.padding(3)
            .background(Color(nsColor: .controlBackgroundColor), in: RoundedRectangle(cornerRadius: 8))
            .overlay { RoundedRectangle(cornerRadius: 8).strokeBorder(Brand.border(scheme)).allowsHitTesting(false) }
    }
}

/// A selection row for sidebars owned by the window content.
struct WorkspaceNavigationButton: View {
    let title: String
    let symbol: String
    let selected: Bool
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            HStack(spacing: 8) {
                Image(systemName: symbol).frame(width: 17).accessibilityHidden(true)
                Text(title).fixedSize(horizontal: false, vertical: true)
                Spacer(minLength: 0)
            }
            .font(.subheadline.weight(selected ? .semibold : .regular))
            .foregroundStyle(selected ? Brand.accent : .primary)
            .padding(.horizontal, 8).padding(.vertical, 8)
            .background(selected ? Brand.accent.opacity(0.12) : .clear, in: RoundedRectangle(cornerRadius: 7))
            .contentShape(Rectangle())
        }.buttonStyle(.plain).accessibilityAddTraits(selected ? [.isSelected] : [])
    }
}

/// Allows the active workspace's search field to receive the Find command.
private struct WorkspaceFindKey: FocusedValueKey {
    typealias Value = () -> Void
}

extension FocusedValues {
    fileprivate var workspaceFind: (() -> Void)? {
        get { self[WorkspaceFindKey.self] }
        set { self[WorkspaceFindKey.self] = newValue }
    }
}

/// Exposes Find when the current workspace has a search field.
struct WorkspaceSearchCommands: Commands {
    @FocusedValue(\.workspaceFind) private var find

    var body: some Commands {
        CommandGroup(after: .textEditing) {
            Button("Find…") { find?() }
                .keyboardShortcut("f")
                .disabled(find == nil)
        }
    }
}

/// A workspace search field with consistent focus and a keyboard-accessible clear action.
struct WorkspaceSearchField: View {
    let title: String
    let prompt: String
    @Binding var query: String
    @Environment(\.colorScheme) private var scheme
    @FocusState private var focused: Bool

    var body: some View {
        HStack(spacing: 7) {
            Image(systemName: "magnifyingglass").foregroundStyle(.secondary).accessibilityHidden(true)
            TextField(title, text: $query, prompt: Text(prompt))
                .textFieldStyle(.plain)
                .accessibilityLabel(title)
                .focused($focused)
            if !query.isEmpty {
                Button {
                    query = ""
                    focused = true
                } label: {
                    Image(systemName: "xmark.circle.fill").foregroundStyle(.secondary)
                }.buttonStyle(.plain).accessibilityLabel("Clear search")
            }
        }
        .padding(.horizontal, 9).padding(.vertical, 6)
        .background(Color(nsColor: .textBackgroundColor), in: RoundedRectangle(cornerRadius: 7))
        .overlay {
            RoundedRectangle(cornerRadius: 7)
                .strokeBorder(focused ? Brand.accent : Brand.border(scheme), lineWidth: focused ? 1.5 : 1)
                .allowsHitTesting(false)
        }
        .focusedSceneValue(\.workspaceFind) { focused = true }
    }
}

/// A visible next step when a page has no rows to show.
struct PageMessage<Actions: View>: View {
    let title: String
    let symbol: String
    let message: String
    @ViewBuilder let actions: () -> Actions

    var body: some View {
        VStack(alignment: .leading, spacing: 15) {
            FormHeading(title: title, symbol: symbol, subtitle: message)
            actions()
        }.padding(24).frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }
}
