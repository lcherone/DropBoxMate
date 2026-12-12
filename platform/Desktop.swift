import AppKit
import SwiftUI
import UniformTypeIdentifiers

typealias Record = [String: Any]

private let storagePolicyOrder = ["backup", "sync", "linked", "archive", "reference"]
private let storagePolicyNames = [
    "backup": "Backup", "sync": "Two-way Sync", "linked": "Linked Storage",
    "archive": "Cloud Archive", "reference": "Dropbox Reference"
]
private let storagePolicySymbols = [
    "backup": "arrow.up.doc", "sync": "arrow.triangle.2.circlepath", "linked": "link",
    "archive": "archivebox", "reference": "folder"
]

/// Use the same policy names in Managed Storage, Activity and operation reports.
private func storagePolicyName(_ item: Record?) -> String? {
    guard let mode = item?["mode"] as? String else { return nil }
    return storagePolicyNames[mode] ?? mode
}

/// Describes the live service connection independently of the last dashboard snapshot.
enum ServiceConnection {
    case starting, connected, disconnected, incompatible

    var title: String {
        switch self {
        case .starting: return "Starting service…"
        case .connected: return "Service connected"
        case .disconnected: return "Service unavailable"
        case .incompatible: return "Service update needed"
        }
    }

    var symbol: String {
        switch self {
        case .starting: return "clock"
        case .connected: return "checkmark.circle.fill"
        case .disconnected, .incompatible: return "exclamationmark.circle"
        }
    }

    var message: String {
        switch self {
        case .starting: return "Waiting for the DropBoxMate background service."
        case .connected: return "The background service is ready."
        case .disconnected: return "Try connecting to the background service again."
        case .incompatible: return "Restart the background service from this DropBoxMate installation."
        }
    }
}

/// The launch agent's configuration for the current app bundle.
enum LoginStartup: String {
    case enabled, disabled, repair

    var title: String {
        switch self {
        case .enabled: return "On"
        case .disabled: return "Off"
        case .repair: return "Needs repair"
        }
    }
}

/// Talks to the separately running Rust storage service.
final class StorageModel: ObservableObject {
    /// A complete poll or a connection state to show while keeping the last data available.
    private enum RefreshResult {
        case failure(ServiceConnection)
        case snapshot(status: Record, items: [Record], jobs: [Record], conflicts: [Record]?)
    }

    @Published private(set) var connection = ServiceConnection.starting
    @Published private(set) var loginStartup: LoginStartup?
    @Published private(set) var checkingLoginStartup = false
    @Published private(set) var loginStartupError: String?
    @Published var status: Record = [:]
    @Published var items: [Record] = []
    @Published var jobs: [Record] = []
    @Published var conflicts: [Record] = []
    @Published var error = ""
    @Published var selected: String? {
        didSet { if selected != oldValue { conflicts = [] } }
    }
    private let queue = DispatchQueue(label: "local.dropboxmate.desktop", qos: .userInitiated)
    private let cleanupQueue = DispatchQueue(label: "local.dropboxmate.cleanup", qos: .userInitiated)
    private var refreshing = false
    private var launchOnNextRefresh = false
    private var startingUntil: DispatchTime?
    private var nextRefresh = DispatchTime.now()
    private let bin = Bundle.main.bundleURL.appendingPathComponent("Contents/MacOS")

    /// Start the service and optional accessory from the application bundle.
    func start() {
        if connection != .connected {
            if connection != .starting { connection = .starting }
            startingUntil = .now() + .seconds(4)
            nextRefresh = .now()
            launchOnNextRefresh = true
        }
        refresh(immediately: true)
        if ProcessInfo.processInfo.environment["DROPBOXMATE_STATE_DIR"] == nil {
            let helper = Bundle.main.bundleURL.appendingPathComponent("Contents/Helpers/DropBoxMateMenu.app")
            let configuration = NSWorkspace.OpenConfiguration()
            configuration.activates = false
            NSWorkspace.shared.openApplication(at: helper, configuration: configuration)
        }
    }

    /// Collect a complete dashboard snapshot and keep the previous one if any required read fails.
    func refresh(immediately: Bool = false) {
        guard !refreshing, immediately || DispatchTime.now() >= nextRefresh else { return }
        refreshing = true
        let selection = selected
        let shouldLaunch = launchOnNextRefresh
        let supportsSnapshot = connection == .connected && status["dashboard_snapshot"] as? Bool == true
        launchOnNextRefresh = false
        queue.async {
            let result = supportsSnapshot ? self.readDashboard(selection) : self.probeDashboard(selection, shouldLaunch: shouldLaunch)
            DispatchQueue.main.async { self.applyRefresh(result, selection: selection) }
        }
    }

    /// Probe startup or reconnection and use individual commands for older services.
    private func probeDashboard(_ selection: String?, shouldLaunch: Bool) -> RefreshResult {
        guard let status = (try? call(["command":"status"])) as? Record else {
            if shouldLaunch { launchService() }
            return .failure(.disconnected)
        }
        guard status["protocol_version"] as? Int == 1 else { return .failure(.incompatible) }
        if status["dashboard_snapshot"] as? Bool == true { return readDashboard(selection) }
        guard let items = (try? call(["command":"list"])) as? [Record],
              let jobs = (try? call(["command":"jobs"])) as? [Record] else { return .failure(.disconnected) }
        return .snapshot(status: status, items: items, jobs: jobs, conflicts: readConflicts(selection, in: items))
    }

    /// Collect status, managed items, activity and the current selection in one subprocess.
    private func readDashboard(_ selection: String?) -> RefreshResult {
        var request: Record = ["command":"dashboard"]
        if let selection { request["selected"] = selection }
        guard let response = (try? call(request)) as? Record,
              let status = response["status"] as? Record else { return .failure(.disconnected) }
        guard status["protocol_version"] as? Int == 1 else { return .failure(.incompatible) }
        guard let items = response["items"] as? [Record],
              let jobs = response["jobs"] as? [Record] else { return .failure(.disconnected) }
        return .snapshot(status: status, items: items, jobs: jobs, conflicts: response["conflicts"] as? [Record])
    }

    /// Publish only successful data for the selection still shown in the window.
    private func applyRefresh(_ result: RefreshResult, selection: String?) {
        switch result {
        case .failure(let state):
            finishUnavailable(state)
        case .snapshot(let status, let items, let jobs, let conflicts):
            refreshing = false
            startingUntil = nil
            nextRefresh = .now()
            if connection != .connected { connection = .connected }
            self.items = items
            self.status = status
            self.jobs = jobs
            if selection == selected, let conflicts { self.conflicts = conflicts }
        }
    }

    /// Start a bundled service only after the requested startup probe fails.
    private func launchService() {
        let service = Process()
        service.executableURL = bin.appendingPathComponent("dropboxmate-service")
        service.standardOutput = FileHandle.nullDevice
        service.standardError = FileHandle.nullDevice
        try? service.run()
    }

    /// Slow retry polling when the service has finished starting or is incompatible.
    private func finishUnavailable(_ state: ServiceConnection) {
        refreshing = false
        let now = DispatchTime.now()
        if state == .disconnected, let startingUntil, now < startingUntil { return }
        startingUntil = nil
        nextRefresh = now + .seconds(3)
        if connection != state { connection = state }
    }

    /// Skip the extra request when the selected item has no reported conflicts.
    private func readConflicts(_ selection: String?, in items: [Record]) -> [Record]? {
        guard let selection,
              let item = items.first(where: { ($0["item"] as? Record)?["id"] as? String == selection }),
              ((item["status"] as? Record)?["conflicts"] as? Int ?? 0) > 0 else { return [] }
        return (try? call(["command":"conflicts", "id":selection])) as? [Record]
    }

    /// Send one or more ordered requests and surface service errors.
    func send(_ requests: [Record], then: ((Any?) -> Void)? = nil) {
        send(requests, onFailure: nil, then: then)
    }

    /// Surface failures inline when a form owns the request.
    func send(_ requests: [Record], onFailure: ((String) -> Void)?, then: ((Any?) -> Void)? = nil) {
        guard connection == .connected else {
            if let onFailure { onFailure(connection.message) }
            else { error = connection.message }
            return
        }
        queue.async {
            do {
                var value: Any?
                for request in requests { value = try self.call(request) }
                let response = value
                DispatchQueue.main.async { then?(response); self.refresh(immediately: true) }
            } catch {
                DispatchQueue.main.async {
                    if let onFailure { onFailure(error.localizedDescription) }
                    else { self.error = error.localizedDescription }
                }
            }
        }
    }

    /// Build a cleanup preview without blocking normal service status updates.
    func scanCleanup(then: @escaping (Record?, String?) -> Void) {
        cleanupQueue.async {
            do {
                guard let report = try self.call(["command": "plan_cleanup"]) as? Record,
                      let token = report["token"] as? String, !token.isEmpty,
                      report["groups"] is [String: Record] else {
                    DispatchQueue.main.async { then(nil, "The service returned an invalid cleanup preview. Scan again.") }
                    return
                }
                DispatchQueue.main.async { then(report, nil) }
            } catch {
                let message = error.localizedDescription
                DispatchQueue.main.async { then(nil, message) }
            }
        }
    }

    /// Read a page from the completed scan without rewalking the storage folders.
    fileprivate func readCleanupPaths(token: String, category: String, query: String, after: Int,
                                       then: @escaping (Result<CleanupPathPage, Error>) -> Void) {
        cleanupQueue.async {
            let result = Result {
                guard let value = try self.call(["command": "cleanup_preview", "token": token,
                                                 "category": category, "query": query, "after": after]) as? Record,
                      let paths = value["paths"] as? [String],
                      let next = value["next"] as? Int, let done = value["done"] as? Bool,
                      query.isEmpty || after > 0 || (value["total"] as? Int ?? -1) >= paths.count,
                      next >= after, done || (!paths.isEmpty && next > after) else {
                    throw NSError(domain: "DropBoxMate", code: 1, userInfo: [
                        NSLocalizedDescriptionKey: "The service returned an invalid list of cleanup entries. Scan again."
                    ])
                }
                return CleanupPathPage(paths: paths, next: next, done: done, total: value["total"] as? Int)
            }
            DispatchQueue.main.async { then(result) }
        }
    }

    /// Validate and move one batch at a time off the desktop thread.
    func trashCleanup(token: String, categories: [String], progress: Progress,
                      then: @escaping (Int, Int, Int, Bool, String?, Bool) -> Void) {
        cleanupQueue.async {
            var after = 0
            var moved = 0
            var skipped = 0
            var failed = 0
            var skippedBackups = false
            var failure: String?
            var trashError: String?
            do {
                while !progress.isCancelled {
                    let result = try self.call(["command": "cleanup_batch", "token": token,
                                                "categories": categories, "after": after])
                    guard let batch = result as? Record, let paths = batch["paths"] as? [String],
                          let next = batch["next"] as? Int, let done = batch["done"] as? Bool,
                          (done || next > after) else {
                        throw NSError(domain: "DropBoxMate", code: 1, userInfo: [
                            NSLocalizedDescriptionKey: "The service returned an invalid cleanup batch. Scan again."
                        ])
                    }
                    skipped += batch["skipped"] as? Int ?? 0
                    skippedBackups = skippedBackups || (batch["skipped_backups"] as? Int ?? 0) > 0
                    for path in paths {
                        if progress.isCancelled { break }
                        do {
                            try FileManager.default.trashItem(at: URL(fileURLWithPath: path), resultingItemURL: nil)
                            moved += 1
                        } catch {
                            failed += 1
                            if trashError == nil { trashError = error.localizedDescription }
                        }
                    }
                    after = next
                    if done { break }
                    DispatchQueue.main.async { [moved, skipped, failed, skippedBackups] in
                        then(moved, skipped, failed, skippedBackups, nil, false)
                    }
                }
            } catch {
                failure = error.localizedDescription
            }
            let detail = failure ?? trashError
            DispatchQueue.main.async { [moved, skipped, failed, skippedBackups] in
                then(moved, skipped, failed, skippedBackups, detail, true)
            }
        }
    }

    /// Run the bundled command-line client with structured arguments.
    private func call(_ request: Record) throws -> Any {
        let data = try JSONSerialization.data(withJSONObject: request)
        let task = Process()
        let output = Pipe()
        let errors = Pipe()
        task.executableURL = bin.appendingPathComponent("dropboxmate-cli")
        task.arguments = [String(decoding: data, as: UTF8.self)]
        task.standardOutput = output
        task.standardError = errors
        try task.run()
        let response = output.fileHandleForReading.readDataToEndOfFile()
        let error = errors.fileHandleForReading.readDataToEndOfFile()
        task.waitUntilExit()
        if task.terminationStatus != 0 {
            throw NSError(domain: "DropBoxMate", code: Int(task.terminationStatus), userInfo: [
                NSLocalizedDescriptionKey: String(decoding: error, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
            ])
        }
        return try JSONSerialization.jsonObject(with: response, options: .fragmentsAllowed)
    }

    /// Read the launch agent, optionally after applying the user's change.
    func checkLoginStartup(after action: String? = nil) {
        guard !checkingLoginStartup else { return }
        checkingLoginStartup = true
        loginStartupError = nil
        queue.async {
            let change = action.map { action in Result { try self.runLoginCommand(action) } }
            let check = Result { () throws -> LoginStartup in
                guard let status = LoginStartup(rawValue: try self.runLoginCommand("check")) else {
                    throw CocoaError(.fileReadCorruptFile)
                }
                return status
            }
            DispatchQueue.main.async {
                self.loginStartup = try? check.get()
                self.checkingLoginStartup = false
                if case .failure(let error) = change {
                    self.loginStartupError = "Could not update login startup. \(error.localizedDescription)"
                } else if case .failure(let error) = check {
                    self.loginStartupError = "Could not check login startup. \(error.localizedDescription)"
                }
            }
        }
    }

    /// Return the bundled launch-agent script's status or combined error output.
    private func runLoginCommand(_ command: String) throws -> String {
        let task = Process()
        let output = Pipe()
        task.executableURL = Bundle.main.bundleURL.appendingPathComponent("Contents/Resources/login-agent.sh")
        switch command {
        case "disable": task.arguments = [command, "--keep-running"]
        case "enable": task.arguments = [command, Bundle.main.bundlePath, "--keep-running"]
        default: task.arguments = [command, Bundle.main.bundlePath]
        }
        task.standardOutput = output
        task.standardError = output
        try task.run()
        let data = output.fileHandleForReading.readDataToEndOfFile()
        task.waitUntilExit()
        let message = String(decoding: data, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
        guard task.terminationStatus == 0 else {
            throw NSError(domain: "DropBoxMate", code: Int(task.terminationStatus), userInfo: [
                NSLocalizedDescriptionKey: message.isEmpty ? "The launch agent command failed." : message
            ])
        }
        return message
    }
}

/// Navigation destinations for the main window.
enum Section: String, CaseIterable, Identifiable {
    case storage = "Managed Storage"
    case activity = "Activity"
    case settings = "Settings"
    var id: Self { self }
    var symbol: String {
        switch self { case .storage: return "externaldrive"; case .activity: return "clock"; case .settings: return "gearshape" }
    }
}

/// An editable storage registration.
struct Draft: Identifiable {
    var id = UUID().uuidString.lowercased()
    var path: String
    var name: String
    var destination: String
    var mode: String
    var schedule = "manual"
    var catchUp = true
    var seconds = "3600"
    var deletion = "preserve"
    var retentionDays = "30"
    var exclusions = ""
    var originalExclusions: [String] = []
    var notifications = true
    var editing = false
    var advanced = false
    var preview = false

    var checksSourceBeforeFirstRun: Bool {
        !editing && ["backup", "sync", "archive"].contains(mode)
    }

    var exclusionPatterns: [String] {
        if exclusions == originalExclusions.joined(separator: ",") { return originalExclusions }
        return exclusions.split(separator: ",")
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty }
    }
}

/// A portable revision awaiting explicit review.
struct RecoveryDraft: Identifiable {
    let id = UUID()
    let file: URL?
    let manifest: Record
    let conflicting: Bool
}

/// A path field that prepares the next action before dismissal.
struct PathEntry: Identifiable {
    let id = UUID()
    let title: String
    let label: String
    let kind: PathInputKind
    let prepare: (String, @escaping (PathSubmission) -> Void) -> Void
}

/// A service plan awaiting explicit confirmation.
private struct OperationReview: Identifiable {
    let id = UUID()
    let effects: String
    let localLabel: String
    let localPath: String?
    let dropboxPath: String?
    let referenceTarget: String?
    let estimatedSize: String?
    let confirmsUpload: Bool
    let queue: () -> Void
}

/// A source check with entries awaiting review.
private struct SourceIssuesReview: Identifiable {
    let id: Int
    let item: String
    let name: String
    let count: Int
    let issues: [Record]
    let archiveBlockers: Int
    let enabled: Bool
}

/// An entry or enclosing folder selected for exclusion.
private struct SourceIssueExclusion {
    let path: String
    var folder: String?

    var title: String { folder == nil ? "Exclude this entry?" : "Exclude this folder?" }
    var message: String {
        folder.map { "All files and folders inside \($0)/ will be skipped by future runs of this item." }
            ?? "\(path) will be skipped by future runs of this item."
    }
}

/// Review source findings and select a recovery action without crowding the item panel.
private struct SourceIssuesSheet: View {
    let review: SourceIssuesReview
    let canModify: Bool
    let exclude: (SourceIssueExclusion) -> Void
    let compressedBackup: () -> Void
    let close: () -> Void
    @Environment(\.colorScheme) private var scheme
    @State private var exclusion: SourceIssueExclusion?

    var body: some View {
        VStack(spacing: 0) {
            ScrollView {
                VStack(alignment: .leading, spacing: 12) {
                    FormHeading(title: review.count == 1 ? "1 Source Issue" : "\(review.count.formatted()) Source Issues",
                                symbol: "exclamationmark.triangle", subtitle: review.name)
                        .padding(.bottom, 4)
                    if let dependency = dependencyExclusion() {
                        Button("Exclude node_modules Folder…") { exclusion = dependency }
                            .accessibilityHint(dependency.folder ?? "")
                            .disabled(!canModify)
                    }
                    ForEach(review.issues.indices, id: \.self) { index in
                        if index > 0 { Divider() }
                        issueRow(review.issues[index])
                    }
                    if review.count > review.issues.count {
                        Text("Showing \(review.issues.count.formatted()) of \(review.count.formatted()) issues. Check again after resolving these entries.")
                            .font(.callout).foregroundStyle(.secondary)
                    }
                    if review.archiveBlockers > 0 {
                        Text("Make offline files available or exclude unsupported entries before creating a backup.")
                            .font(.callout).foregroundStyle(.secondary)
                    } else if review.enabled {
                        Text("A compressed backup can preserve these symbolic links and leave your source and existing Dropbox files in place.")
                            .font(.callout).foregroundStyle(.secondary)
                    }
                }.padding(24)
            }
            FormFooter {
                if review.archiveBlockers == 0 && review.enabled {
                    Button("Create Compressed Backup…", action: compressedBackup)
                        .disabled(!canModify)
                }
                Spacer()
                Button("Done", action: close).buttonStyle(BrandPrimaryButton()).keyboardShortcut(.cancelAction)
            }
        }
        .frame(width: 600, height: 410)
        .background(Brand.canvas(scheme))
        .alert(exclusion?.title ?? "Exclude this entry?", isPresented: Binding(
            get: { exclusion != nil }, set: { if !$0 { exclusion = nil } }
        ), presenting: exclusion) { selection in
            Button("Add to Exclusions") { exclude(selection) }.disabled(!canModify)
            Button("Cancel", role: .cancel) {}
        } message: { selection in
            Text(selection.message)
        }
    }

    /// Keep the full relative path selectable and identify its exclusion menu by entry.
    private func issueRow(_ issue: Record) -> some View {
        let path = issue["path"] as? String ?? ""
        let title = path.isEmpty ? "Source itself" : path
        return HStack(alignment: .top, spacing: 12) {
            VStack(alignment: .leading, spacing: 4) {
                Text(title).font(.system(.callout, design: .monospaced))
                    .textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
                Text(issue["reason"] as? String ?? "").font(.caption).foregroundStyle(.secondary)
            }.frame(maxWidth: .infinity, alignment: .leading)
            if issue["excludable"] as? Bool == true {
                Menu("Exclude") {
                    Button("This Entry…") { exclusion = SourceIssueExclusion(path: path) }
                    let folders = enclosingFolders(path)
                    if !folders.isEmpty {
                        Divider()
                        ForEach(folders, id: \.self) { folder in
                            Button("Folder: \(folder)…") { exclusion = SourceIssueExclusion(path: path, folder: folder) }
                        }
                    }
                }.fixedSize().accessibilityLabel("Exclude \(title)").disabled(!canModify)
            }
        }
    }

    /// Return relative enclosing folders from broadest to most specific.
    private func enclosingFolders(_ path: String) -> [String] {
        let parts = path.split(separator: "/")
        return parts.indices.dropFirst().map { parts.prefix($0).joined(separator: "/") }
    }

    /// Find the first enclosing dependency folder that the scan allows excluding.
    private func dependencyExclusion() -> SourceIssueExclusion? {
        for issue in review.issues where issue["excludable"] as? Bool == true {
            if let path = issue["path"] as? String,
               let folder = enclosingFolders(path).first(where: { $0.split(separator: "/").last == "node_modules" }) {
                return SourceIssueExclusion(path: path, folder: folder)
            }
        }
        return nil
    }
}

/// A branded review sheet with selectable paths and a separate confirmation footer.
private struct OperationReviewSheet: View {
    let review: OperationReview
    let blockedMessage: String?
    let cancel: () -> Void
    @Environment(\.colorScheme) private var scheme

    @State private var uploadConfirmed = false

    var body: some View {
        VStack(spacing: 0) {
            ScrollView {
                VStack(alignment: .leading, spacing: 15) {
                    FormHeading(title: review.confirmsUpload ? "Release Local Original" : "Review Storage Operation",
                                symbol: review.confirmsUpload ? "archivebox" : "checklist",
                                subtitle: review.effects)
                    Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 20, verticalSpacing: 0) {
                        if let path = review.localPath { row(review.localLabel, path, isPath: true) }
                        if let path = review.dropboxPath {
                            row(review.referenceTarget == nil ? "Dropbox" : "Current Dropbox location", path, isPath: true)
                        }
                        if let path = review.referenceTarget { row("New Dropbox location", path, isPath: true) }
                        if let size = review.estimatedSize { row("Estimated size", size, isPath: false) }
                    }
                    .padding(.horizontal, 16).padding(.vertical, 4)
                    .background(Brand.canvas(scheme), in: RoundedRectangle(cornerRadius: 10))
                    if let blockedMessage {
                        Label(blockedMessage, systemImage: "exclamationmark.icloud")
                            .font(.callout).foregroundStyle(Brand.warning)
                    }
                }.padding(24)
            }
            if review.confirmsUpload {
                Toggle("Dropbox shows the upload is complete", isOn: $uploadConfirmed)
                    .toggleStyle(.checkbox)
                    .padding(.horizontal, 24).padding(.vertical, 12)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            FormFooter {
                Button("Cancel", action: cancel).keyboardShortcut(.cancelAction)
                Spacer()
                Button(review.confirmsUpload ? "Release Original" : "Queue Operation", action: review.queue)
                    .buttonStyle(BrandPrimaryButton())
                    .keyboardShortcut(review.confirmsUpload ? nil : .defaultAction)
                    .disabled(blockedMessage != nil || (review.confirmsUpload && !uploadConfirmed))
            }
        }
        .frame(width: 590, height: review.confirmsUpload ? 324 : 298)
        .background(Color(nsColor: .textBackgroundColor))
    }

    /// Align the label and keep the full value selectable as it wraps.
    private func row(_ label: String, _ value: String, isPath: Bool) -> some View {
        GridRow {
            Text(label).font(.subheadline.weight(.semibold)).fixedSize(horizontal: true, vertical: false)
            Text(value)
                .font(isPath ? .system(.callout, design: .monospaced) : .callout)
                .foregroundStyle(.secondary)
                .textSelection(.enabled)
                .fixedSize(horizontal: false, vertical: true)
                .frame(maxWidth: .infinity, alignment: .leading)
        }.padding(.vertical, 10)
    }
}

/// Presents the next setup action in the Managed Storage workspace.
private struct StorageWelcome<Actions: View, Detail: View>: View {
    let title: String
    let message: String
    let symbol: String
    var highlighting = false
    @ViewBuilder let actions: () -> Actions
    @ViewBuilder let detail: () -> Detail

    var body: some View {
        VStack(alignment: .leading, spacing: 20) {
            Image(systemName: symbol)
                .font(.system(size: 27, weight: .medium))
                .foregroundStyle(Brand.accent)
                .frame(width: 56, height: 56)
                .background(Brand.accent.opacity(0.12), in: RoundedRectangle(cornerRadius: 15))
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 7) {
                Text(title).font(.largeTitle.weight(.semibold)).accessibilityAddTraits(.isHeader)
                Text(message).font(.body).foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            actions()
            detail()
        }
        .frame(maxWidth: 430, alignment: .leading)
        .padding(30)
        .background(Brand.accent.opacity(highlighting ? 0.14 : 0.035), in: RoundedRectangle(cornerRadius: 16))
        .overlay {
            RoundedRectangle(cornerRadius: 16)
                .strokeBorder(Brand.accent.opacity(highlighting ? 0.7 : 0.16))
                .allowsHitTesting(false)
        }
        .padding(28)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }
}

/// Native navigation, item details, activity and first-run recovery.
struct DesktopView: View {
    @EnvironmentObject private var desktop: DesktopDelegate
    @StateObject var model = StorageModel()
    @State private var section: Section? = .storage
    @State private var activityLinkJob: Int?
    @State private var search = ""
    @State private var descending = false
    @State private var filter = "all"
    @State private var reviewAfterCheck: (item: String, job: Int)?
    @State private var draft: Draft?
    @State private var registrationWarning: String?
    @State private var connectingDropbox = false
    @State private var onboardingError: String?
    @State private var targetingStorage = false
    @State private var recovery: RecoveryDraft?
    @State private var recoveryHistory: RecoveryHistory?
    @State private var offeredRecovery = false
    @State private var operationReview: OperationReview?
    @State private var sourceIssuesReview: SourceIssuesReview?
    @State private var sourceIssuesCompletion: (() -> Void)?
    @State private var pathEntry: PathEntry?
    @State private var pathCompletion: (() -> Void)?
    @State private var cleanup = CleanupState()
    @State private var settingsCategory: SettingsCategory = .storage
    @State private var preferenceEdits = PreferenceEdits()
    private let timer = Timer.publish(every: 1, on: .main, in: .common).autoconnect()
    private var environment: Record? { model.status["environment"] as? Record }
    private var dropboxUnavailable: Bool { model.status["dropbox_available"] as? Bool == false }
    private var storageAvailable: Bool { model.connection == .connected && !dropboxUnavailable }
    private var dropboxReconnectMessage: String {
        model.items.isEmpty ? "Reconnect the configured folder or choose a new one."
            : "Reconnect Dropbox at the configured path to resume storage operations."
    }
    @Environment(\.colorScheme) private var scheme
    private var preferredScheme: ColorScheme? {
        switch (model.status["preferences"] as? Record)?["appearance"] as? String {
        case "dark": return .dark
        case "light": return .light
        default: return nil
        }
    }

    var body: some View {
        HStack(spacing: 0) {
            sidebar
            Divider()
            VStack(spacing: 0) {
                Text((section ?? .storage).rawValue)
                    .font(.title3.weight(.semibold)).accessibilityAddTraits(.isHeader)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.horizontal, 22).padding(.vertical, 14)
                Divider()
                if model.connection != .connected && (!model.status.isEmpty || section == .settings) {
                    serviceBanner
                }
                switch section ?? .storage {
                case .storage: storage
                case .activity:
                    if model.status.isEmpty { servicePage } else { activity }
                case .settings: settings
                }
            }.frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        }
        .frame(minWidth: 760, minHeight: 520)
        .background(Color(nsColor: .textBackgroundColor))
        .accentColor(Brand.accent)
        .tint(Brand.accent)
        .onAppear { model.start() }
        .onReceive(NotificationCenter.default.publisher(for: .openDropBoxMateSettings)) { _ in
            section = .settings
        }
        .onOpenURL { url in
            guard url.scheme == "dropboxmate", url.host == "activity" else { return }
            let job = URLComponents(url: url, resolvingAgainstBaseURL: false)?.queryItems?
                .first(where: { $0.name == "job" })?.value.flatMap(Int.init)
            activityLinkJob = job.flatMap { $0 > 0 ? $0 : nil }
            section = .activity
            model.refresh(immediately: true)
        }
        .onReceive(timer) { _ in model.refresh() }
        .onReceive(desktop.$finderSelection) { selection in
            if let selection { acceptFinderSelection(selection, status: model.status) }
        }
        .onReceive(model.$status) { status in
            if let selection = desktop.finderSelection { acceptFinderSelection(selection, status: status) }
        }
        .onReceive(model.$jobs) { jobs in
            guard let review = reviewAfterCheck,
                  let job = jobs.first(where: { $0["id"] as? Int == review.job }),
                  let state = job["state"] as? String,
                  ["completed", "failed", "cancelled", "recovery_required"].contains(state) else { return }
            reviewAfterCheck = nil
            if state == "completed", (job["result"] as? Record)?["count"] as? Int == 0,
               model.selected == review.item, section == .storage {
                plan(review.item, ["kind":"reconcile"])
            }
        }
        .preferredColorScheme(preferredScheme)
        .sheet(item: $draft, onDismiss: {
            if let registrationWarning {
                self.registrationWarning = nil
                model.error = registrationWarning
            }
        }) { value in setup(value).preferredColorScheme(preferredScheme) }
        .sheet(item: $operationReview) { review in
            OperationReviewSheet(review: review, blockedMessage: dropboxUnavailable ? dropboxReconnectMessage : nil) {
                operationReview = nil
            }
                .preferredColorScheme(preferredScheme)
        }
        .sheet(item: $sourceIssuesReview, onDismiss: {
            let complete = sourceIssuesCompletion
            sourceIssuesCompletion = nil
            complete?()
        }) { review in
            SourceIssuesSheet(review: review, canModify: storageAvailable, exclude: { selection in
                sourceIssuesCompletion = { excludeIssue(review, selection) }
                sourceIssuesReview = nil
            }, compressedBackup: {
                sourceIssuesCompletion = { plan(review.item, ["kind":"compressed_backup"]) }
                sourceIssuesReview = nil
            }, close: { sourceIssuesReview = nil })
                .preferredColorScheme(preferredScheme)
        }
        .sheet(item: $recovery) { value in
            RecoveryView(draft: value, model: model) {
                recovery = nil
                section = .storage
            }.preferredColorScheme(preferredScheme)
        }
        .sheet(item: $recoveryHistory) { history in
            RecoveryHistorySheet(history: history) { recoveryHistory = nil }
                .preferredColorScheme(preferredScheme)
        }
        .onReceive(model.$status) { status in
            if !offeredRecovery, status["portable_configuration"] as? Bool == true,
               status["portable_revision"] is NSNull {
                offeredRecovery = true
                reviewRecovery(nil)
            }
        }
        .sheet(item: $pathEntry, onDismiss: {
            let complete = pathCompletion
            pathCompletion = nil
            complete?()
        }) { entry in
            LocalPathView(title: entry.title, label: entry.label, kind: entry.kind, prepare: entry.prepare) { complete in
                guard pathEntry?.id == entry.id else { return }
                pathCompletion = complete
                pathEntry = nil
            } cancel: { pathEntry = nil }
                .preferredColorScheme(preferredScheme)
        }
        .alert("DropBoxMate", isPresented: Binding(get: { !model.error.isEmpty }, set: { if !$0 { model.error = "" } })) {
            Button("OK", role: .cancel) { model.error = "" }
        } message: { Text(model.error) }
    }

    /// Keep primary navigation in the window content below the system title bar.
    private var sidebar: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 9) {
                BrandMark().frame(width: 30, height: 30)
                Text("DropBoxMate").font(.headline)
            }.padding(.horizontal, 8).padding(.bottom, 15)
            ForEach(Section.allCases) { page in
                WorkspaceNavigationButton(title: page.rawValue, symbol: page.symbol, selected: section == page) {
                    section = page
                }
            }
            Spacer(minLength: 10)
            Label(model.connection.title, systemImage: model.connection.symbol)
                .font(.caption).foregroundStyle(.secondary)
                .help(model.connection.message)
                .padding(.horizontal, 8).padding(.bottom, 3)
        }.padding(12).frame(width: 182, alignment: .leading)
            .frame(maxHeight: .infinity).background(Brand.canvas(scheme))
    }

    /// Explain the connection while the desktop is waiting for its first snapshot.
    private var servicePage: some View {
        PageMessage(title: model.connection.title, symbol: model.connection.symbol, message: model.connection.message) {
            if model.connection != .starting {
                Button("Try Again", action: model.start).buttonStyle(BrandPrimaryButton())
            }
        }
    }

    /// Keep navigation and cached data visible while indicating their refresh state.
    private var serviceBanner: some View {
        VStack(spacing: 0) {
            HStack(spacing: 12) {
                Label(model.connection.title, systemImage: model.connection.symbol)
                    .font(.callout.weight(.semibold))
                Text(model.status.isEmpty || model.connection == .incompatible
                     ? model.connection.message : "Showing the last available data.")
                    .font(.callout).foregroundStyle(.secondary)
                Spacer()
                if model.connection != .starting { Button("Try Again", action: model.start) }
            }.padding(.horizontal, 16).padding(.vertical, 9)
            Divider()
        }.background(Brand.canvas(scheme))
    }

    private var storage: some View {
        let rows = filtered
        let selection = rows.first { $0.key == model.selected }
        return VStack(alignment: .leading, spacing: 0) {
            if model.connection == .connected && dropboxUnavailable && !model.items.isEmpty {
                dropboxBanner
            }
            if model.status.isEmpty {
                servicePage
            } else if environment == nil {
                connectDropboxWelcome
            } else if model.items.isEmpty && dropboxUnavailable {
                PageMessage(title: "Dropbox folder unavailable", symbol: "exclamationmark.icloud",
                            message: dropboxReconnectMessage) {
                    Button("Storage Settings", action: openStorageSettings).buttonStyle(BrandPrimaryButton())
                }
            } else if model.items.isEmpty {
                StorageWelcome(title: "Add your first item",
                               message: "Choose a file or folder to back up, sync, or archive with Dropbox.",
                               symbol: "folder.badge.plus", highlighting: targetingStorage && storageAvailable) {
                    HStack(spacing: 10) {
                        Button("Choose File or Folder…") { choose(folder: false, then: begin) }
                            .buttonStyle(BrandPrimaryButton())
                        Button("Enter Path…", action: enterItemPath)
                    }.disabled(!storageAvailable)
                } detail: {
                    Label("You can also drop a file or folder here.", systemImage: "arrow.down.to.line")
                        .font(.callout).foregroundStyle(.secondary)
                }
            } else {
                HStack(spacing: 10) {
                    HStack(spacing: 7) {
                        Image(systemName: "magnifyingglass").foregroundStyle(.secondary).accessibilityHidden(true)
                        TextField("Search managed storage", text: $search, prompt: Text("Search items"))
                            .textFieldStyle(.plain)
                        if !search.isEmpty {
                            Button { search = "" } label: { Image(systemName: "xmark.circle.fill").foregroundStyle(.secondary) }
                                .buttonStyle(.plain).accessibilityLabel("Clear search")
                        }
                    }
                    .padding(.horizontal, 9).padding(.vertical, 6)
                    .background(Color(nsColor: .textBackgroundColor), in: RoundedRectangle(cornerRadius: 7))
                    .overlay { RoundedRectangle(cornerRadius: 7).strokeBorder(Brand.border(scheme)).allowsHitTesting(false) }
                    Button { descending.toggle() } label: { Label("Name", systemImage: descending ? "arrow.down" : "arrow.up") }
                        .accessibilityLabel(descending ? "Sort by name, Z to A" : "Sort by name, A to Z")
                        .help(descending ? "Sort A to Z" : "Sort Z to A")
                    Menu {
                        Picker("Storage policy", selection: $filter) {
                            Text("All Policies").tag("all")
                            ForEach(storagePolicyOrder, id: \.self) { mode in
                                Text(storagePolicyNames[mode] ?? mode).tag(mode)
                            }
                        }
                    } label: {
                        Label(storagePolicyNames[filter] ?? "All Policies", systemImage: "line.3.horizontal.decrease")
                    }.help("Filter by storage policy")
                    Spacer(minLength: 2)
                    Menu {
                        Button("Choose File or Folder…") { choose(folder: false, then: begin) }
                        Button("Enter Path…", action: enterItemPath)
                    } label: {
                        Label("Add Item", systemImage: "plus")
                    } primaryAction: {
                        choose(folder: false, then: begin)
                    }
                    .menuStyle(.borderedButton)
                    .disabled(!storageAvailable)
                }.padding(.horizontal, 16).padding(.vertical, 13)
                Divider()
                storageSummary(visibleCount: rows.count)
                Divider()
                if rows.isEmpty {
                    PageMessage(title: "No matching items", symbol: "magnifyingglass",
                                message: "Try another search or clear the filters.") {
                        Button("Clear Filters") { search = ""; filter = "all" }.buttonStyle(BrandPrimaryButton())
                    }
                } else {
                    GeometryReader { geometry in
                        let wide = geometry.size.width >= 805
                        let layout = wide ? AnyLayout(HStackLayout(spacing: 0)) : AnyLayout(VStackLayout(spacing: 0))
                        layout {
                            ScrollViewReader { scroll in
                                ScrollView {
                                    LazyVStack(spacing: 2) {
                                        ForEach(rows, id: \.key) { row in
                                            storageRow(id: row.key, item: row.item, value: row.value).id(row.key)
                                        }
                                    }.padding(10)
                                }
                                .onAppear {
                                    if let key = selection?.key { scroll.scrollTo(key) }
                                }
                                .onChange(of: selection?.key) { key in
                                    if let key { scroll.scrollTo(key) }
                                }
                            }
                            if wide || selection != nil {
                                Rectangle()
                                    .fill(Color(nsColor: .separatorColor))
                                    .frame(width: wide ? 1 : nil, height: wide ? nil : 1)
                                    .accessibilityHidden(true)
                                Group {
                                    if let selection {
                                        ScrollView { details(selection.key, selection.value).padding(18) }
                                            .accessibilityLabel("Managed item details")
                                    } else {
                                        Label("Select an item to see its details", systemImage: "sidebar.right")
                                            .font(.callout).foregroundStyle(.secondary)
                                            .frame(maxWidth: .infinity, maxHeight: .infinity)
                                    }
                                }
                                .frame(width: wide ? 350 : nil)
                                .frame(maxHeight: wide ? .infinity : 208)
                                .background(Brand.canvas(scheme))
                            }
                        }
                    }
                }
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .onDrop(of: [UTType.fileURL], isTargeted: $targetingStorage) { providers in
            guard storageAvailable, environment != nil, let provider = providers.first else { return false }
            _ = provider.loadObject(ofClass: URL.self) { url, _ in
                if let url { DispatchQueue.main.async { begin(url) } }
            }
            return true
        }
    }

    /// Offer Dropbox configuration directly from the workspace during first use.
    private var connectDropboxWelcome: some View {
        let detected = (model.status["discovered"] as? String).map { URL(fileURLWithPath: $0) }
        return StorageWelcome(title: "Connect Dropbox",
                              message: "Choose the Dropbox folder on this Mac to start managing your files.",
                              symbol: "externaldrive.badge.plus") {
            HStack(spacing: 10) {
                if let detected {
                    Button("Use Detected Folder") { connectDropbox(detected) }.buttonStyle(BrandPrimaryButton())
                    Button("Choose Folder…", action: chooseDropboxForSetup)
                } else {
                    Button("Choose Dropbox Folder…", action: chooseDropboxForSetup)
                        .buttonStyle(BrandPrimaryButton())
                }
                if connectingDropbox {
                    ProgressView().controlSize(.small).accessibilityLabel("Connecting Dropbox")
                }
            }.disabled(model.connection != .connected || connectingDropbox)
        } detail: {
            if let detected {
                let path = (detected.path as NSString).abbreviatingWithTildeInPath
                Label(path, systemImage: "folder")
                    .font(.callout).foregroundStyle(.secondary)
                    .lineLimit(2).truncationMode(.middle).help(detected.path)
                    .accessibilityLabel("Detected Dropbox folder: \(path)")
            }
            if let onboardingError {
                Label(onboardingError, systemImage: "exclamationmark.circle")
                    .font(.callout).foregroundStyle(Brand.warning).textSelection(.enabled)
            }
        }
    }

    /// Open a folder picker that names the Dropbox connection action.
    private func chooseDropboxForSetup() {
        choose(folder: true, prompt: "Connect", then: connectDropbox)
    }

    /// Keep setup feedback beside the folder picker until the service accepts the path.
    private func connectDropbox(_ url: URL) {
        connectingDropbox = true
        onboardingError = nil
        configure(url, onFailure: { error in
            connectingDropbox = false
            onboardingError = error
        }) {
            connectingDropbox = false
        }
    }

    /// Keep existing items visible when their configured Dropbox folder is unavailable.
    private var dropboxBanner: some View {
        VStack(spacing: 0) {
            HStack(spacing: 12) {
                Image(systemName: "exclamationmark.icloud").foregroundStyle(Brand.accent).accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 3) {
                    Text("Dropbox folder unavailable").font(.callout.weight(.semibold))
                    Text(dropboxReconnectMessage).font(.callout).foregroundStyle(.secondary)
                }.fixedSize(horizontal: false, vertical: true)
                Spacer()
                Button("Storage Settings", action: openStorageSettings)
                    .fixedSize()
            }
            .padding(.horizontal, 16).padding(.vertical, 10)
            Divider()
        }.background(Brand.canvas(scheme))
    }

    /// Start policy setup from a local path entered by the user.
    private func enterItemPath() {
        enter("Enter a local path", label: "File or folder path", kind: .existing) {
            begin(URL(fileURLWithPath: $0))
        }
    }

    /// Keep row labels and status readable at the minimum window width.
    private func storageRow(id: String, item: Record, value: Record) -> some View {
        let selected = model.selected == id
        let name = item["name"] as? String ?? ""
        let path = (value["source_override"] as? String) ?? (item["source"] as? String) ?? (item["destination"] as? String ?? "")
        let policy = storagePolicyName(item) ?? ""
        let symbol = storagePolicySymbols[item["mode"] as? String ?? ""] ?? "folder"
        return Button { model.selected = id } label: {
            HStack(spacing: 10) {
                Image(systemName: symbol).foregroundStyle(Brand.accent)
                    .frame(width: 32, height: 32)
                    .background(Brand.accent.opacity(0.09), in: RoundedRectangle(cornerRadius: 8))
                    .accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 4) {
                    Text(name).font(.body.weight(.semibold)).lineLimit(1)
                    Text(path).font(.caption).foregroundStyle(.secondary).truncationMode(.middle).lineLimit(1)
                }.frame(maxWidth: .infinity, alignment: .leading)
                VStack(alignment: .trailing, spacing: 4) {
                    Text(policy).font(.subheadline)
                    Text(itemState(id, value)).font(.caption).foregroundStyle(.secondary)
                }.multilineTextAlignment(.trailing).frame(maxWidth: 175, alignment: .trailing)
            }
            .padding(.horizontal, 10).padding(.vertical, 10)
            .contentShape(Rectangle())
            .background(selected ? Brand.accent.opacity(0.12) : .clear, in: RoundedRectangle(cornerRadius: 7))
        }.buttonStyle(.plain).accessibilityAddTraits(selected ? [.isSelected] : [])
            .help(path)
    }

    /// Show the match count beside known file sizes.
    private func storageSummary(visibleCount: Int) -> some View {
        let rows = model.items.compactMap { row -> (String, Int64)? in
            guard let item = row["item"] as? Record, let mode = item["mode"] as? String,
                  let status = row["status"] as? Record, let size = status["logical_bytes"] as? Int64 else { return nil }
            return (mode, size)
        }
        let total = rows.reduce(Int64(0)) { $0 + $1.1 }
        let archived = rows.filter { $0.0 == "archive" }.reduce(Int64(0)) { $0 + $1.1 }
        let duplicated = rows.filter { $0.0 == "backup" || $0.0 == "sync" }.reduce(Int64(0)) { $0 + $1.1 }
        return HStack(spacing: 12) {
            Text(visibleCount == model.items.count
                 ? "\(visibleCount.formatted()) \(visibleCount == 1 ? "item" : "items")"
                 : "\(visibleCount.formatted()) of \(model.items.count.formatted()) items")
                .fontWeight(.semibold)
            Spacer(minLength: 4)
            if !rows.isEmpty {
                Text(ByteCountFormatter.string(fromByteCount: total, countStyle: .file) + " managed")
                    .help("Known file size across all items before compression.")
                if archived > 0 {
                    Text(ByteCountFormatter.string(fromByteCount: archived, countStyle: .file) + " in archives")
                }
                if duplicated > 0 {
                    Text(ByteCountFormatter.string(fromByteCount: duplicated, countStyle: .file) + " estimated duplicates")
                        .help("Known file size for Backup and Two-way Sync items.")
                }
            }
        }.font(.caption).foregroundStyle(.secondary).lineLimit(1)
            .padding(.horizontal, 16).padding(.vertical, 9)
            .background(Brand.canvas(scheme))
    }

    private var filtered: [(key: String, item: Record, value: Record)] {
        model.items.compactMap { row in
            guard let item = row["item"] as? Record, let id = item["id"] as? String,
                  let name = item["name"] as? String,
                  filter == "all" || item["mode"] as? String == filter,
                  search.isEmpty || name.localizedCaseInsensitiveContains(search) else { return nil }
            return (id, item, row)
        }.sorted {
            let first = $0.item["name"] as? String ?? ""
            let second = $1.item["name"] as? String ?? ""
            return descending ? first.localizedStandardCompare(second) == .orderedDescending : first.localizedStandardCompare(second) == .orderedAscending
        }
    }

    /// Find a pending policy edit so the item can show its queue status.
    private func pendingPolicy(_ id: String) -> Record? {
        model.jobs.first { job in
            job["item"] as? String == id &&
                ["queued", "running", "paused"].contains(job["state"] as? String ?? "") &&
                ["update_policy", "exclude_path"].contains((job["action"] as? Record)?["kind"] as? String ?? "")
        }
    }

    private func itemState(_ id: String, _ row: Record) -> String {
        let status = row["status"] as? Record ?? [:]
        if let job = status["pending_unmanage_job"] as? Int { return unmanageState(job) }
        if pendingPolicy(id) != nil { return "Policy change pending" }
        if status["archive_released"] as? Bool == true { return "Original released" }
        if row["enabled"] as? Bool == false { return "Suspended" }
        if (status["conflicts"] as? Int ?? 0) > 0 { return "Conflict" }
        if status["cloud_confirmed"] is NSNumber { return "Cloud confirmed by you" }
        if status["local_verified"] is NSNumber { return "Awaiting Dropbox confirmation" }
        if status["local_present"] as? Bool == false { return "Source unavailable" }
        if let check = sourceCheck(id),
           let count = (check["result"] as? Record)?["count"] as? Int, count > 0 {
            return "Source issues"
        }
        let state = model.jobs.first {
            $0["item"] as? String == id && ( $0["action"] as? Record)?["kind"] as? String != "preflight"
        }?["state"] as? String ?? "Ready"
        if row["awaiting_review"] as? Bool == true, !["queued", "running", "paused", "cancelling"].contains(state) {
            return "First run awaiting review"
        }
        return state.replacingOccurrences(of: "_", with: " ").capitalized
    }

    /// Describe the operation identified by the service's durable Unmanage record.
    private func unmanageState(_ job: Int) -> String {
        switch model.jobs.first(where: { $0["id"] as? Int == job })?["state"] as? String {
        case "failed", "cancelled", "recovery_required": return "Unmanage needs a retry"
        case "running", "cancelling": return "Unmanage in progress"
        case "paused": return "Unmanage paused"
        case "queued": return "Unmanage queued"
        default: return "Unmanage pending"
        }
    }

    /// Offer the existing operation while Unmanage owns the item's local path.
    @ViewBuilder private func details(_ id: String, _ row: Record) -> some View {
        let status = row["status"] as? Record
        if let job = status?["pending_unmanage_job"] as? Int {
            let item = row["item"] as? Record
            VStack(alignment: .leading, spacing: 10) {
                Text(item?["name"] as? String ?? "Managed item").font(.headline)
                Label(unmanageState(job), systemImage: "exclamationmark.circle")
                    .font(.callout.weight(.semibold)).foregroundStyle(Brand.warning)
                Text("Unmanage keeps the Dropbox copy. Check Activity for the current status and any action needed.")
                    .font(.callout).foregroundStyle(.secondary)
                Button("Open Unmanage in Activity") {
                    activityLinkJob = job
                    section = .activity
                }
            }.frame(maxWidth: .infinity, alignment: .leading)
        } else {
            storageDetails(id, row)
        }
    }

    /// Show the item's normal actions when no Unmanage recovery is pending.
    private func storageDetails(_ id: String, _ row: Record) -> some View {
        let item = row["item"] as? Record ?? [:]
        let mode = item["mode"] as? String ?? ""
        let enabled = row["enabled"] as? Bool ?? false
        let status = row["status"] as? Record ?? [:]
        let originalReleased = status["archive_released"] as? Bool == true
        let canCheck = !originalReleased && ["backup", "sync", "archive"].contains(mode)
        let check = sourceCheck(id)
        let checking = ["queued", "running", "paused", "cancelling"].contains(check?["state"] as? String ?? "")
        return VStack(alignment: .leading, spacing: 10) {
            VStack(alignment: .leading, spacing: 5) {
                Text(item["name"] as? String ?? "").font(.title3.weight(.semibold)).accessibilityAddTraits(.isHeader)
                HStack(spacing: 6) {
                    Text(storagePolicyName(item) ?? "")
                    if let bytes = status["logical_bytes"] as? Int64, let count = status["files"] as? Int {
                        Text("·").accessibilityHidden(true)
                        Text("\(ByteCountFormatter.string(fromByteCount: bytes, countStyle: .file)), \(count.formatted()) \(count == 1 ? "file" : "files")")
                    }
                }.font(.callout).foregroundStyle(.secondary)
            }
            Label(item["destination"] as? String ?? "", systemImage: "externaldrive")
                .font(.callout).textSelection(.enabled)
                .accessibilityLabel("Dropbox destination: \(item["destination"] as? String ?? "")")
            HStack(spacing: 7) {
                if !originalReleased {
                    Button("Run Now") { reviewRun(id, checksSource: canCheck) }
                        .buttonStyle(BrandPrimaryButton()).fixedSize()
                        .disabled(!enabled || (canCheck && checking))
                }
                Button("Verify") { plan(id, ["kind":"verify"]) }
                Button("Restore To…") {
                    enterPlannedPath("Restore to a new location", label: "Restore destination", kind: .absolute, item: id) {
                        ["kind":"restore", "target":$0]
                    }
                }
                Menu("More") {
                    if let path = status["dropbox_path"] as? String, status["dropbox_present"] as? Bool == true {
                        Button("Show in Finder") { NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath:path)]) }
                    }
                    Button("Browse Recovery…") { browseRecovery(id, name: item["name"] as? String ?? "Managed item") }
                    Button("Edit Policy…") { edit(item) }
                    if canCheck && enabled {
                        Button("Create Compressed Backup…") { plan(id, ["kind":"compressed_backup"]) }
                    }
                    Button(enabled ? "Suspend" : "Activate") { model.send([["command":"enable", "id":id, "enabled":!enabled]]) }
                    Button("Map Local Path…") { enter("Map this Mac’s path", label: "Local path", kind: .absolute) { model.send([["command":"enable", "id":id, "enabled":enabled, "source_override":$0]]) } }
                    if mode == "linked" {
                        Button("Restore Ordinary Files…") { plan(id, ["kind":"unlink"]) }
                        Button("Release Retained Original…") { plan(id, ["kind":"release_linked_original"]) }
                    }
                    if mode == "archive" && !originalReleased {
                        Button("Confirm Upload and Release…") { plan(id, ["kind":"commit_archive", "cloud_confirmed":true]) }
                    }
                    if mode == "reference" {
                        Button("Change Dropbox Location…") {
                            enterPlannedPath("Change Dropbox location", label: "Dropbox-relative path", kind: .relative, item: id) {
                                ["kind":"remap_reference", "destination":$0]
                            }
                        }
                        Menu("Convert Reference") {
                            ForEach(["backup","sync","linked","archive"], id: \.self) { value in
                                Button(storagePolicyNames[value] ?? value) {
                                    enterPlannedPath("Set the new local copy", label: "Local destination", kind: .absolute, item: id) { path in
                                        ["kind":"convert_reference", "mode":value, "target":path,
                                         "destination":URL(fileURLWithPath:path).lastPathComponent]
                                    }
                                }
                            }
                        }
                    }
                    if mode != "reference" {
                        Menu("Change Storage Mode") {
                            ForEach(["backup","sync","linked","archive"].filter { $0 != mode }, id: \.self) { value in
                                Button(storagePolicyNames[value] ?? value) { plan(id, ["kind":"transition", "mode":value]) }
                            }
                        }
                    }
                    Divider()
                    Menu("Unmanage") {
                        Button("Keep Current Files…") { plan(id, ["kind":"unmanage","remove_link":false,"restore_original":false]) }
                        if mode != "reference" {
                            Button("Restore Original and Unmanage…") { plan(id, ["kind":"unmanage","remove_link":false,"restore_original":true]) }
                        }
                        if mode == "linked" {
                            Button("Remove Link and Unmanage…") { plan(id, ["kind":"unmanage","remove_link":true,"restore_original":false]) }
                        }
                    }
                }.fixedSize()
            }.controlSize(.small).disabled(!storageAvailable)
            if let pending = pendingPolicy(id), let job = pending["id"] as? Int {
                HStack {
                    Label("Policy change pending", systemImage: "clock").foregroundStyle(.secondary)
                    Spacer()
                    Button("View in Activity") {
                        activityLinkJob = job
                        section = .activity
                    }.fixedSize()
                }.font(.callout)
            }
            if originalReleased {
                Label("Original released", systemImage: "checkmark.circle")
                    .font(.callout.weight(.semibold)).foregroundStyle(Brand.accent)
                Text("Use Restore To… to make a new local copy of the archive.")
                    .font(.callout).foregroundStyle(.secondary)
            } else if canCheck {
                sourceNotice(id, name: item["name"] as? String ?? "", check: check, checking: checking, enabled: enabled)
            }
            ForEach(model.conflicts.indices, id: \.self) { index in
                let path = model.conflicts[index]["path"] as? String ?? ""
                HStack {
                    Label(path.isEmpty ? "Item conflict" : path, systemImage: "exclamationmark.triangle")
                    Menu("Resolve") {
                        ForEach(["local","dropbox","both","manual"], id: \.self) { choice in
                            Button(["local":"Use Local", "dropbox":"Use Dropbox", "both":"Keep Both", "manual":"Resolved Manually"][choice] ?? choice) {
                                plan(id, ["kind":"resolve", "path":path, "choice":choice])
                            }
                        }
                    }.disabled(!storageAvailable)
                }
            }
        }.frame(maxWidth: .infinity, alignment: .leading)
    }

    /// Browse retained and previous copies after the service resolves the item's history folder.
    private func browseRecovery(_ id: String, name: String) {
        guard model.status["recovery_folders"] as? Bool == true else {
            model.error = "Restart the background service from this installation to show Recovery folders."
            return
        }
        model.send([["command":"recovery_folder", "id":id]]) { result in
            let folder = (result as? String).map { URL(fileURLWithPath: $0, isDirectory: true) }
            recoveryHistory = RecoveryHistory(id: id, name: name, folder: folder)
        }
    }

    /// Find the latest completed or active source review for an item.
    private func sourceCheck(_ id: String) -> Record? {
        model.jobs.first {
            $0["item"] as? String == id && ($0["action"] as? Record)?["kind"] as? String == "preflight"
        }
    }

    /// Queue a metadata check and remember whether the user asked to run the backup.
    private func checkSource(_ id: String, runIfClear: Bool) {
        model.send([["command":"queue", "id":id, "action":["kind":"preflight"]]]) { result in
            if runIfClear, let job = result as? Int { reviewAfterCheck = (id, job) }
        }
    }

    /// Surface the latest source findings and actions on the managed item.
    private func sourceNotice(_ id: String, name: String, check: Record?, checking: Bool, enabled: Bool) -> some View {
        let checkID = check?["id"] as? Int
        let result = check?["result"] as? Record
        let count = result?["count"] as? Int
        let failure = model.jobs.first {
            $0["item"] as? String == id && ["reconcile", "incremental"].contains(
                ($0["action"] as? Record)?["kind"] as? String ?? "")
        }
        let needsReview = failure?["state"] as? String == "failed" &&
            (failure?["id"] as? Int ?? 0) > (checkID ?? 0)
        return VStack(alignment: .leading, spacing: 8) {
            HStack {
                if checking {
                    ProgressView().controlSize(.small).accessibilityLabel("Checking source")
                    Text("Checking source…")
                } else if let count, count > 0 {
                    Label(count == 1 ? "1 source issue" : "\(count) source issues", systemImage: "exclamationmark.triangle.fill")
                        .foregroundStyle(Brand.warning)
                } else if needsReview {
                    Label("Last run failed", systemImage: "exclamationmark.triangle.fill").foregroundStyle(Brand.warning)
                } else if count == 0 {
                    Label("No unsupported or offline entries found", systemImage: "checkmark.circle").foregroundStyle(Brand.accent)
                } else {
                    Label("Source check", systemImage: "checklist")
                }
                Spacer()
                if !checking, let count, count > 0, let checkID {
                    Button("Review Issues…") {
                        sourceIssuesReview = SourceIssuesReview(id: checkID, item: id, name: name, count: count,
                            issues: result?["issues"] as? [Record] ?? [],
                            archiveBlockers: result?["archive_blockers"] as? Int ?? 0, enabled: enabled)
                    }
                }
                Button(check == nil ? "Check Source" : "Check Again") { checkSource(id, runIfClear: false) }
                    .disabled(checking || !storageAvailable)
            }.font(.callout.weight(.semibold))
            if let error = check?["error"] as? String, !checking {
                Text(error).font(.caption).foregroundStyle(.secondary).textSelection(.enabled)
            } else if needsReview, let error = failure?["error"] as? String {
                Text(error).font(.caption).foregroundStyle(.secondary).textSelection(.enabled)
            }
        }
        .padding(12)
        .background(Brand.canvas(scheme), in: RoundedRectangle(cornerRadius: 9))
        .overlay { RoundedRectangle(cornerRadius: 9).strokeBorder(Brand.border(scheme)).allowsHitTesting(false) }
    }

    /// Save a confirmed exclusion and check the updated source policy.
    private func excludeIssue(_ review: SourceIssuesReview, _ selection: SourceIssueExclusion) {
        var request: Record = ["command":"exclude_path", "id":review.item, "scan":review.id, "path":selection.path]
        if let folder = selection.folder { request["folder"] = folder }
        model.send([request, ["command":"queue", "id":review.item, "action":["kind":"preflight"]]])
    }

    private var activity: some View {
        let items = Dictionary(uniqueKeysWithValues: model.items.compactMap { row -> (String, Record)? in
            guard let item = row["item"] as? Record, let id = item["id"] as? String else { return nil }
            return (id, item)
        })
        let entries = model.jobs.compactMap { job -> ActivityEntry? in
            guard let id = job["id"] as? Int else { return nil }
            let item = items[job["item"] as? String ?? ""]
            return ActivityEntry(id: id, name: item?["name"] as? String ?? "Unmanaged item",
                                 policy: storagePolicyName(item) ?? "", record: job)
        }
        return ActivityWorkspace(entries: entries, manage: { section = .storage }, copy: copyReport,
                                 revealItem: revealManagedItem, model: model, linkedJob: $activityLinkJob)
    }

    /// Reveal an item opened from Activity, clearing storage filters if they hide it.
    private func revealManagedItem(_ id: String) {
        if !filtered.contains(where: { $0.key == id }) {
            search = ""
            filter = "all"
        }
        model.selected = id
        section = .storage
    }

    /// Clear filters that would hide the new item when it reaches the storage list.
    private func revealRegistration(_ id: String, name: String, mode: String) {
        if filter != "all" && filter != mode { filter = "all" }
        if !search.isEmpty && !name.localizedCaseInsensitiveContains(search) { search = "" }
        model.selected = id
    }

    /// Copy the selected job's diagnostic metadata as plain text for support.
    private func copyReport(_ entry: ActivityEntry) -> Bool {
        let job = entry.record
        let item = model.items.first { ($0["item"] as? Record)?["id"] as? String == job["item"] as? String }
        let policy = item?["item"] as? Record ?? [:]
        let action = job["action"] as? Record ?? [:]
        let version = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "unknown"
        let service = model.status["version"] as? String ?? "unknown"
        var lines = [
            "DropBoxMate operation report",
            "App: \(version) | Service: \(service) | \(ProcessInfo.processInfo.operatingSystemVersionString)",
            "Item: \(entry.name)",
            "Job: \(job["id"] as? Int ?? 0) | Operation: \(action["kind"] as? String ?? "unknown") | Status: \(job["state"] as? String ?? "unknown")",
            "Attempts: \(job["attempts"] as? Int ?? 0)"
        ]
        if let name = storagePolicyName(policy) { lines.append("Current policy: " + name) }
        if let path = (item?["source_override"] as? String) ?? (policy["source"] as? String) { lines.append("Source: " + path) }
        if let destination = policy["destination"] as? String { lines.append("Dropbox destination: " + destination) }
        if let exclusions = policy["exclusions"] as? [String], !exclusions.isEmpty {
            lines.append("Exclusions: " + exclusions.joined(separator: ", "))
        }
        for (key, label) in [("queued","Queued"), ("started","Started"), ("finished","Finished")] {
            if let time = job[key] as? Double {
                lines.append(label + ": " + ISO8601DateFormatter().string(from: Date(timeIntervalSince1970: time)))
            }
        }
        if let count = job["processed_files"] as? Int, let total = job["total_files"] as? Int {
            lines.append("Entries checked: \(count) of \(total)")
        }
        if job["processed_bytes"] is NSNumber { lines.append("Bytes copied: \(entry.bytes)") }
        if let target = action["target"] as? String { lines.append("Target: " + target) }
        if let result = job["result"] as? Record {
            if let archive = result["archive"] as? String { lines.append("Archive: " + archive) }
            if let count = result["count"] as? Int { lines.append("Source issues: \(count)") }
            for issue in result["issues"] as? [Record] ?? [] {
                lines.append("  " + (issue["path"] as? String ?? "") + " | " + (issue["reason"] as? String ?? ""))
            }
        }
        if let current = job["current"] as? String { lines.append("Last path: " + current) }
        if let error = job["error"] as? String { lines.append("Error: " + error) }
        let home = FileManager.default.homeDirectoryForCurrentUser.path
        let report = lines.joined(separator: "\n").replacingOccurrences(of: home + "/", with: "$HOME/")
        NSPasteboard.general.clearContents()
        return NSPasteboard.general.setString(report, forType: .string)
    }

    private var settings: some View {
        SettingsWorkspace(original: model.status["preferences"] as? Record ?? [:],
                          available: model.connection == .connected,
                          category: $settingsCategory, edits: $preferenceEdits) { category in
            settingsActions(category)
                .disabled(model.connection != .connected && category != .service && category != .diagnostics && category != .cleanup)
        } save: { value, onFailure, completion in
            model.send([["command":"preferences","value":value]], onFailure: onFailure) { result in
                if let preferences = result as? Record { model.status["preferences"] = preferences }
                completion()
            }
        }
    }

    /// Open the Dropbox configuration directly from a storage message or action.
    private func openStorageSettings() {
        settingsCategory = .storage
        section = .settings
    }

    /// Render settings that act directly on storage or the service.
    @ViewBuilder private func settingsActions(_ category: SettingsCategory) -> some View {
        switch category {
        case .storage:
            Form {
                SwiftUI.Section("Dropbox") {
                    if let root = environment?["dropbox"] as? String {
                        LabeledContent("Local folder") {
                            Text((root as NSString).abbreviatingWithTildeInPath)
                                .textSelection(.enabled).multilineTextAlignment(.trailing).help(root)
                        }
                        if dropboxUnavailable {
                            Label("Dropbox folder unavailable", systemImage: "exclamationmark.icloud")
                                .foregroundStyle(Brand.warning)
                            Text(dropboxReconnectMessage).font(.callout).foregroundStyle(.secondary)
                        } else {
                            Button("Show Dropbox Folder in Finder") {
                                NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: root)])
                            }
                        }
                    }
                    if let bytes = model.status["dropbox_free_bytes"] as? Int64, !dropboxUnavailable {
                        LabeledContent("Free space on Dropbox volume",
                                       value: ByteCountFormatter.string(fromByteCount: bytes, countStyle: .file))
                    }
                    if model.items.isEmpty {
                        if environment == nil, let root = model.status["discovered"] as? String {
                            Button("Use Detected Dropbox") { configure(URL(fileURLWithPath: root)) }
                                .buttonStyle(BrandPrimaryButton())
                        }
                        Button(environment == nil ? "Choose Dropbox Folder…" : "Change Dropbox Folder…") {
                            choose(folder: true, prompt: "Choose") { configure($0) }
                        }
                    }
                }
                if let root = environment?["dropbox"] as? String, let namespace = environment?["namespace"] as? String {
                    SwiftUI.Section("Managed Directory") {
                        LabeledContent("Location inside Dropbox", value: namespace).textSelection(.enabled)
                        if model.items.isEmpty {
                            Button("Change Managed Directory…") {
                                enter("Change managed directory", label: "Dropbox-relative directory", kind: .relative) { value in
                                    model.send([["command":"configure", "dropbox":root, "namespace":value]])
                                }
                            }.disabled(dropboxUnavailable)
                        } else {
                            Text("Unmanage all items before changing the Dropbox folder or managed directory.")
                                .font(.caption).foregroundStyle(.secondary)
                        }
                    }
                }
            }.formStyle(.grouped).scrollContentBackground(.hidden)
        case .service:
            Form {
            SwiftUI.Section {
                let paused = model.status["paused"] as? Bool ?? false
                Button(paused ? "Resume Queue" : "Pause Queue") { model.send([["command":"pause", "paused":!paused]]) }
                    .disabled(model.connection != .connected)
                if model.status["battery_paused"] as? Bool == true {
                    Label("Processing paused on battery", systemImage: "battery.50")
                }
            }
            SwiftUI.Section("Login Startup") {
                LabeledContent("Start at login", value: model.checkingLoginStartup
                    ? "Checking…" : model.loginStartup?.title ?? "Unavailable")
                if let startup = model.loginStartup {
                    if startup != .enabled {
                        Button(startup == .repair ? "Repair Login Startup" : "Enable at Login") {
                            model.checkLoginStartup(after: "enable")
                        }.disabled(model.checkingLoginStartup)
                    }
                    if startup != .disabled {
                        Button("Disable at Login") { model.checkLoginStartup(after: "disable") }
                            .disabled(model.checkingLoginStartup)
                    }
                } else if !model.checkingLoginStartup {
                    Button("Check Again") { model.checkLoginStartup() }
                }
                if let error = model.loginStartupError {
                    Label(error, systemImage: "exclamationmark.circle").foregroundStyle(.red)
                }
            }
            }.formStyle(.grouped).scrollContentBackground(.hidden)
                .onAppear { model.checkLoginStartup() }
        case .recovery:
            Form {
            SwiftUI.Section {
                if model.status["configuration_changed"] as? Bool == true {
                    Label("Review the Dropbox configuration revision", systemImage: "exclamationmark.icloud")
                }
                Text("Imported items stay suspended until you review their paths and activate them.").foregroundStyle(.secondary)
                VStack(alignment: .leading, spacing: 8) {
                    Button("Review Dropbox Configuration…") { reviewRecovery(nil) }
                    Button("Import File…") {
                        let panel = NSOpenPanel()
                        panel.allowedContentTypes = [.json]
                        panel.begin { if $0 == .OK, let url = panel.url { reviewRecovery(url) } }
                    }
                    Button("Export Configuration File…") {
                        let panel = NSSavePanel()
                        panel.allowedContentTypes = [.json]
                        panel.nameFieldStringValue = "DropBoxMate Configuration.json"
                        panel.begin { if $0 == .OK, let url = panel.url {
                            model.send([["command":"export_configuration", "file":url.path]])
                        } }
                    }
                }.disabled(environment == nil)
            }
            }.formStyle(.grouped).scrollContentBackground(.hidden)
        case .cleanup:
            CleanupView(model: model, cleanup: $cleanup)
        case .diagnostics:
            Form {
            SwiftUI.Section {
                if let version = model.status["version"] as? String { LabeledContent("Service version", value:version) }
                if let device = model.status["device"] as? String {
                    LabeledContent("This Mac’s device identifier", value:device).textSelection(.enabled)
                }
                Button("Show Local Operational State") {
                    let state = ProcessInfo.processInfo.environment["DROPBOXMATE_STATE_DIR"] ??
                        FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent("Library/Application Support/DropBoxMate").path
                    NSWorkspace.shared.open(URL(fileURLWithPath:state))
                }
            }
            }.formStyle(.grouped).scrollContentBackground(.hidden)
        default:
            EmptyView()
        }
    }

    /// Open the recovery wizard using the exact reviewed revision.
    private func reviewRecovery(_ file: URL?) {
        var command: Record = ["command":"inspect_configuration"]
        if let file { command["file"] = file.path }
        model.send([command]) { response in
            if let manifest = response as? Record {
                recovery = RecoveryDraft(file: file, manifest: manifest,
                    conflicting: !model.items.isEmpty && model.status["configuration_changed"] as? Bool == true)
            }
        }
    }

    /// Resolve the selected path against fresh registrations before opening an existing workflow.
    private func acceptFinderSelection(_ selection: FinderSelection, status: Record) {
        guard model.connection == .connected, !status.isEmpty else { return }
        DispatchQueue.main.async {
            guard model.connection == .connected, desktop.finderSelection?.id == selection.id else { return }
            desktop.finderSelection = nil
            guard draft == nil, operationReview == nil, sourceIssuesReview == nil, pathEntry == nil, recovery == nil,
                  recoveryHistory == nil else {
                model.error = "Finish the current DropBoxMate review, then try the Finder action again."
                return
            }
            guard status["environment"] is Record else {
                openStorageSettings()
                model.error = "Choose your Dropbox folder in Settings, then try the Finder action again."
                return
            }
            guard !dropboxUnavailable else {
                section = .storage
                model.error = dropboxReconnectMessage
                return
            }
            model.send([["command": "list"]]) { response in
                guard let rows = response as? [Record] else { return }
                let path = storagePath(selection.url)
                let row = rows.first { row in
                    guard let entry = row["status"] as? Record else { return false }
                    let item = row["item"] as? Record
                    let source = (row["source_override"] as? String) ?? (item?["source"] as? String)
                    let dropbox = (status["environment"] as? Record)?["dropbox"] as? String
                    let localPath = (entry["local_path"] as? String) ?? source.map { source in
                        if source.hasPrefix("$HOME/") {
                            return FileManager.default.homeDirectoryForCurrentUser.path + String(source.dropFirst(5))
                        }
                        if let dropbox, source.hasPrefix("$DROPBOX/") {
                            return dropbox + String(source.dropFirst(8))
                        }
                        return source
                    }
                    return [localPath, entry["dropbox_path"] as? String].compactMap { $0 }.contains { value in
                        storagePath(URL(fileURLWithPath: value)) == path
                    }
                }
                section = .storage
                search = ""
                filter = "all"
                guard let row, let item = row["item"] as? Record, let id = item["id"] as? String else {
                    if selection.run { model.error = "Add this file or folder to DropBoxMate before running it." }
                    else { begin(selection.url) }
                    return
                }
                model.selected = id
                if selection.run {
                    if (row["status"] as? Record)?["archive_released"] as? Bool == true {
                        model.error = "The original has been released. Use Restore To… in Managed Storage to make a local copy."
                        return
                    }
                    guard row["enabled"] as? Bool == true else {
                        model.error = "Activate this item in Managed Storage before running it."
                        return
                    }
                    let checksSource = ["backup", "sync", "archive"].contains(item["mode"] as? String ?? "")
                    if checksSource, let state = sourceCheck(id)?["state"] as? String,
                       ["queued", "running", "paused", "cancelling"].contains(state) {
                        model.error = "A source check is already in progress for this item."
                    } else {
                        reviewRun(id, checksSource: checksSource)
                    }
                } else {
                    edit(item)
                }
            }
        }
    }

    /// Match the macOS system aliases normalised by the storage engine.
    private func storagePath(_ url: URL) -> String {
        let path = url.standardizedFileURL.path
        for alias in ["/tmp", "/var", "/etc"] where path == alias || path.hasPrefix(alias + "/") {
            return "/private" + path
        }
        return path
    }

    /// Find a path within a directory while preserving the selected spelling.
    private func relativeStoragePath(_ path: String, inside root: String) -> String? {
        if path == root { return "" }
        let prefix = root.hasSuffix("/") ? root : root + "/"
        if path.hasPrefix(prefix) {
            return String(path.dropFirst(prefix.count))
        }

        let rootURL = URL(fileURLWithPath: root, isDirectory: true)
        let sourceParts = URL(fileURLWithPath: path).pathComponents
        let rootParts = rootURL.pathComponents
        guard sourceParts.count >= rootParts.count,
              zip(sourceParts, rootParts).allSatisfy({ $0.0.caseInsensitiveCompare($0.1) == .orderedSame })
        else { return nil }

        let files = FileManager.default
        var candidateRoot = URL(fileURLWithPath: "/", isDirectory: true)
        // Inspect each component before continuing so an ancestor symlink cannot stand in for the configured root.
        for component in sourceParts.prefix(rootParts.count).dropFirst() {
            candidateRoot.appendPathComponent(component, isDirectory: true)
            guard let attributes = try? files.attributesOfItem(atPath: candidateRoot.path),
                  attributes[.type] as? FileAttributeType == .typeDirectory
            else { return nil }
        }
        var relationship = FileManager.URLRelationship.other
        guard (try? files.getRelationship(&relationship, ofDirectoryAt: rootURL, toItemAt: candidateRoot)) != nil,
              relationship == .same else { return nil }
        return sourceParts.dropFirst(rootParts.count).joined(separator: "/")
    }

    /// Use the same source checks and confirmation from Finder and Managed Storage.
    private func reviewRun(_ id: String, checksSource: Bool) {
        if checksSource { checkSource(id, runIfClear: true) }
        else { plan(id, ["kind": "reconcile"]) }
    }

    /// Prepare a storage draft from the native picker, manual path or drag and drop.
    private func begin(_ url: URL) {
        guard let root = environment?["dropbox"] as? String else { openStorageSettings(); return }
        guard !dropboxUnavailable else { model.error = dropboxReconnectMessage; return }
        let path = storagePath(url)
        let name = url.lastPathComponent
        let relative = relativeStoragePath(path, inside: root)
        if relative == "" || (relative == nil && relativeStoragePath(root, inside: path) != nil) {
            model.error = "Choose a file or folder inside Dropbox, or a separate local source."
            return
        }
        let defaults = model.status["preferences"] as? Record ?? [:]
        var value = Draft(path: path, name: name, destination: relative ?? name,
                          mode: relative == nil ? "backup" : "reference")
        value.deletion = defaults["default_deletion"] as? String ?? "preserve"
        value.retentionDays = String(defaults["default_retention_days"] as? Int ?? 30)
        value.exclusions = (defaults["default_exclusions"] as? [String] ?? []).joined(separator: ", ")
        draft = value
    }

    /// Edit preferences while keeping the registered source and destination.
    private func edit(_ item: Record) {
        let schedule = item["schedule"] as? Record ?? [:]
        var value = Draft(path: item["source"] as? String ?? "", name: item["name"] as? String ?? "",
            destination: item["destination"] as? String ?? "", mode: item["mode"] as? String ?? "backup")
        value.id = item["id"] as? String ?? value.id
        value.editing = true
        value.advanced = true
        value.schedule = schedule["kind"] as? String ?? "manual"
        value.catchUp = schedule["catch_up"] as? Bool ?? true
        value.seconds = String(schedule["seconds"] as? Int ?? 3600)
        value.deletion = item["deletion"] as? String ?? "preserve"
        value.retentionDays = String((item["retention_seconds"] as? Int ?? 2_592_000) / 86400)
        value.originalExclusions = item["exclusions"] as? [String] ?? []
        value.exclusions = value.originalExclusions.joined(separator: ",")
        value.notifications = item["notifications"] as? Bool ?? true
        draft = value
    }

    /// Present the draft and explicit confirmation before registration.
    private func setup(_ value: Draft) -> some View {
        SetupView(value: value, names: storagePolicyNames) { draft, onFailure in
            guard !dropboxUnavailable else { onFailure(dropboxReconnectMessage); return }
            let interval = ["hourly":3600,"daily":86400,"weekly":604800][draft.schedule] ?? Int(draft.seconds) ?? 0
            let schedule: Record = ["hourly","daily","weekly","interval"].contains(draft.schedule)
                ? ["kind":"interval", "seconds":interval, "catch_up":draft.catchUp] : ["kind":draft.schedule]
            let item: Record = ["id":draft.id, "name":draft.name, "source":draft.mode == "reference" ? NSNull() as Any : draft.path,
                                 "destination":draft.destination, "mode":draft.mode, "schedule":schedule, "deletion":draft.deletion,
                                 "notifications":draft.notifications,
                                 "retention_seconds":min(max(Int(draft.retentionDays) ?? 30, 1), 36500) * 86400,
                                 "exclusions":draft.exclusionPatterns]
            let check = draft.checksSourceBeforeFirstRun
            if check && draft.schedule != "manual" && model.status["first_run_review"] as? Bool != true {
                onFailure("Restart the DropBoxMate background service from this installation, then try again.")
                return
            }
            if draft.editing {
                model.send([["command":"update_item", "item":item]], onFailure: onFailure) { result in
                    self.draft = nil
                    self.model.selected = draft.id
                    if (result as? Record)?["queued"] as? Bool == true { section = .activity }
                }
            } else {
                register(draft, item: item, onFailure: onFailure)
            }
        } cancel: { draft = nil }
    }

    /// Keep a confirmed registration when the service cannot confirm its first queued operation.
    private func register(_ value: Draft, item: Record, onFailure: @escaping (String) -> Void) {
        let check = value.checksSourceBeforeFirstRun
        let firstRun: Record = ["command":"queue", "id":value.id, "action":["kind":check ? "preflight" : "reconcile"],
                                "first_run_confirmed":!check]
        model.send([["command":"add", "item":item, "review_first":true]], onFailure: { error in
            recoverRegistration(value, error: error, onFailure: onFailure)
        }) { _ in
            model.send([firstRun], onFailure: { error in
                let operation = check ? "the source check" : "the first operation"
                registrationWarning = "“\(value.name)” was added. DropBoxMate couldn’t confirm \(operation). Check Activity before trying again with Run Now.\n\n\(error)"
                revealRegistration(value.id, name: value.name, mode: value.mode)
                draft = nil
            }) { result in
                revealRegistration(value.id, name: value.name, mode: value.mode)
                draft = nil
                if check, let job = result as? Int { reviewAfterCheck = (value.id, job) }
            }
        }
    }

    /// Look for the exact registration if Add may have succeeded without a readable reply.
    private func recoverRegistration(_ value: Draft, error: String, onFailure: @escaping (String) -> Void) {
        model.send([["command":"list"]], onFailure: { _ in onFailure(error) }) { result in
            let items = (result as? [Record] ?? []).lazy.compactMap { $0["item"] as? Record }
            guard let item = items.first(where: { $0["id"] as? String == value.id }) else {
                onFailure(error)
                return
            }
            let name = item["name"] as? String ?? value.name
            let mode = item["mode"] as? String ?? value.mode
            registrationWarning = "“\(name)” is registered. Review its saved policy and check Activity before starting its first operation with Run Now.\n\n\(error)"
            revealRegistration(value.id, name: name, mode: mode)
            draft = nil
        }
    }

    /// Configure the namespace after selecting the local Dropbox directory.
    private func configure(_ url: URL, onFailure: ((String) -> Void)? = nil, then: (() -> Void)? = nil) {
        let namespace = environment?["namespace"] as? String
            ?? ProcessInfo.processInfo.environment["DROPBOXMATE_TEST_NAMESPACE"] ?? "DropBoxMate"
        model.send([["command":"configure", "dropbox":url.path, "namespace":namespace]], onFailure: onFailure) { _ in
            then?()
        }
    }

    /// Review the service plan before queueing it.
    private func plan(_ id: String, _ action: Record) {
        requestReview(id, action, onFailure: { model.error = $0 }) { operationReview = $0 }
    }

    /// Prepare the operation review so its caller can place any rejection next to the input.
    private func requestReview(_ id: String, _ action: Record, onFailure: @escaping (String) -> Void,
                               then: @escaping (OperationReview) -> Void) {
        guard !dropboxUnavailable else { onFailure(dropboxReconnectMessage); return }
        model.send([["command":"plan", "id":id, "action":action]], onFailure: onFailure) { result in
            let plan = result as? Record ?? [:]
            if plan["target_exists"] as? Bool == true {
                onFailure("The chosen destination already exists. Choose a different local path.")
                return
            }
            let target = action["target"] as? String
            let referenceTarget = action["kind"] as? String == "remap_reference"
                ? (plan["reference_target"] as? String ?? action["destination"] as? String) : nil
            let review = OperationReview(
                effects: plan["effects"] as? String ?? "",
                localLabel: target == nil ? "Local source" : "Local destination",
                localPath: target ?? plan["source"] as? String,
                dropboxPath: plan["destination"] as? String,
                referenceTarget: referenceTarget,
                estimatedSize: (plan["estimated_bytes"] as? Int64).map {
                    ByteCountFormatter.string(fromByteCount: $0, countStyle: .file)
                },
                confirmsUpload: action["kind"] as? String == "commit_archive"
            ) {
                operationReview = nil
                model.send([["command":"queue", "id":id, "action":action,
                             "first_run_confirmed":action["kind"] as? String == "reconcile"]])
            }
            then(review)
        }
    }

    /// Present the system picker for a single local file or folder.
    private func choose(folder: Bool, prompt: String? = nil, then: @escaping (URL) -> Void) {
        let dialog = NSOpenPanel()
        if let prompt { dialog.prompt = prompt }
        dialog.canChooseFiles = !folder
        dialog.canChooseDirectories = true
        dialog.allowsMultipleSelection = false
        dialog.begin { result in if result == .OK, let url = dialog.url { then(url) } }
    }

    private func confirm(_ title: String, _ message: String, _ button: String, _ action: @escaping () -> Void) {
        let alert = NSAlert()
        alert.messageText = title
        alert.informativeText = message
        alert.addButton(withTitle: button)
        alert.addButton(withTitle: "Cancel")
        if let window = NSApp.keyWindow {
            alert.beginSheetModal(for: window) { if $0 == .alertFirstButtonReturn { action() } }
        }
    }

    /// Present the shared path field for a storage action.
    private func enter(_ title: String, label: String, kind: PathInputKind, _ action: @escaping (String) -> Void) {
        pathEntry = PathEntry(title: title, label: label, kind: kind) { path, prepared in
            prepared(.ready { action(path) })
        }
    }

    /// Present a path field that keeps service validation errors editable.
    private func enterPlannedPath(_ title: String, label: String, kind: PathInputKind, item: String,
                                  _ request: @escaping (String) -> Record) {
        pathEntry = PathEntry(title: title, label: label, kind: kind) { path, prepared in
            requestReview(item, request(path), onFailure: { prepared(.rejected($0)) }) { review in
                prepared(.ready { operationReview = review })
            }
        }
    }

}

/// A table row backed by the service's latest operation snapshot.
private struct ActivityEntry: Identifiable {
    let id: Int
    let name: String
    let policy: String
    let record: Record

    var kind: String { (record["action"] as? Record)?["kind"] as? String ?? "" }
    var operation: String {
        switch kind {
        case "reconcile": return "Policy Run"
        case "incremental": return "Continuous Backup"
        case "preflight": return "Source Check"
        case "update_policy": return "Policy Change"
        case "exclude_path": return "Add Exclusion"
        case "commit_archive": return "Release Archived Original"
        case "unlink": return "Restore Ordinary Files"
        case "release_linked_original": return "Release Retained Original"
        case "transition": return "Change Storage Mode"
        case "convert_reference": return "Convert Dropbox Reference"
        case "remap_reference": return "Change Dropbox Location"
        case "resolve": return "Resolve Conflict"
        default: return kind.replacingOccurrences(of: "_", with: " ").capitalized
        }
    }
    var state: String { record["state"] as? String ?? "" }
    var status: String { state.replacingOccurrences(of: "_", with: " ").capitalized }
    var queued: Double { record["queued"] as? Double ?? 0 }
    var bytes: Int64 { record["processed_bytes"] as? Int64 ?? 0 }
    var canCancel: Bool { ["queued", "running", "paused"].contains(state) }
    var canRetry: Bool { ["failed", "cancelled", "recovery_required"].contains(state) }
    var statusSymbol: String {
        switch state {
        case "completed": return "checkmark.circle.fill"
        case "failed", "recovery_required": return "exclamationmark.circle.fill"
        case "paused": return "pause.circle"
        case "running": return "arrow.triangle.2.circlepath"
        case "cancelled", "cancelling": return "xmark.circle"
        default: return "clock"
        }
    }
    var statusColor: Color {
        switch state {
        case "completed", "running": return Brand.accent
        case "failed": return .red
        case "recovery_required", "paused": return Brand.warning
        default: return .secondary
        }
    }
}

/// Browse pending and recent operations with sortable columns and text and status filters.
private struct ActivityWorkspace: View {
    let entries: [ActivityEntry]
    let manage: () -> Void
    let copy: (ActivityEntry) -> Bool
    let revealItem: (String) -> Void
    @ObservedObject var model: StorageModel
    @Binding var linkedJob: Int?
    @Environment(\.colorScheme) private var scheme
    @State private var search = ""
    @State private var status = "All statuses"
    @State private var selection: Int?
    @State private var opened: ActivityEntry?
    @State private var sortOrder = [KeyPathComparator(\ActivityEntry.queued, order: .reverse)]

    private var filtered: [ActivityEntry] {
        let query = search.trimmingCharacters(in: .whitespacesAndNewlines)
        return entries.filter { entry in
            guard status == "All statuses" || entry.status == status else { return false }
            return query.isEmpty || [entry.name, entry.operation, entry.policy, entry.status, String(entry.id),
                entry.kind.replacingOccurrences(of: "_", with: " "),
                entry.record["error"] as? String ?? "", entry.record["current"] as? String ?? ""]
                .contains { $0.localizedStandardContains(query) }
        }.sorted(using: sortOrder + [KeyPathComparator(\ActivityEntry.id, order: .reverse)])
    }

    var body: some View {
        let rows = filtered
        VStack(spacing: 0) {
            queuePauseNotice
            if !entries.isEmpty {
                toolbar(rows)
                Divider()
            }
            if entries.isEmpty {
                PageMessage(title: "No activity yet", symbol: "clock", message: "Queued and completed operations will appear here.") {
                    Button("Managed Storage", action: manage).buttonStyle(BrandPrimaryButton())
                }
            } else if rows.isEmpty {
                PageMessage(title: "No matching operations", symbol: "magnifyingglass", message: "Try another search or clear the status filter.") {
                    Button("Clear Filters") { search = ""; status = "All statuses" }.buttonStyle(BrandPrimaryButton())
                }
            } else {
                Table(rows, selection: $selection, sortOrder: $sortOrder) {
                    TableColumn("Item", value: \.name) { entry in
                        VStack(alignment: .leading, spacing: 2) {
                            Text(entry.name).fontWeight(.semibold).lineLimit(2)
                            if !entry.policy.isEmpty {
                                Text(entry.policy).font(.caption).foregroundStyle(.secondary).lineLimit(2)
                                    .accessibilityLabel("Current policy: \(entry.policy)")
                            }
                        }.help(entry.policy.isEmpty ? entry.name : "\(entry.name)\nCurrent policy: \(entry.policy)")
                    }.width(min: 100, ideal: 145)
                    TableColumn("Operation", value: \.operation) { entry in
                        Text(entry.operation).lineLimit(2).help(entry.operation)
                    }.width(min: 85, ideal: 95)
                    TableColumn("Status", value: \.status) { entry in
                        Label(entry.status, systemImage: entry.statusSymbol)
                            .foregroundStyle(selection == entry.id ? AnyShapeStyle(.primary) : AnyShapeStyle(entry.statusColor))
                            .lineLimit(2).help(entry.status)
                    }.width(min: 95, ideal: 123)
                    TableColumn("Queued", value: \.queued) { entry in
                        Text(Date(timeIntervalSince1970: entry.queued), format: .dateTime.month(.abbreviated).day().hour().minute())
                            .foregroundStyle(.secondary).lineLimit(1)
                    }.width(min: 95, ideal: 105)
                    TableColumn("Copied", value: \.bytes) { entry in
                        Text(entry.record["processed_bytes"] == nil || entry.record["processed_bytes"] is NSNull
                             ? "—" : ByteCountFormatter.string(fromByteCount: entry.bytes, countStyle: .file))
                            .monospacedDigit().foregroundStyle(.secondary)
                    }.width(min: 65, ideal: 73)
                }
                .contextMenu(forSelectionType: Int.self) { ids in
                    if let entry = rows.first(where: { ids.contains($0.id) }) {
                        Button("Open Details") { opened = entry }
                        Button("Copy Debug Report") { _ = copy(entry) }
                    }
                } primaryAction: { ids in
                    opened = rows.first { ids.contains($0.id) }
                }
            }
            if !entries.isEmpty {
                Divider()
                HStack {
                    Text(rows.count == entries.count
                         ? "\(rows.count.formatted()) \(rows.count == 1 ? "operation" : "operations")"
                         : "\(rows.count.formatted()) of \(entries.count.formatted()) operations")
                    Spacer()
                }.font(.caption).foregroundStyle(.secondary).padding(.horizontal, 16).padding(.vertical, 8)
            }
        }
        .sheet(item: $opened) { entry in
            ActivityDetail(entry: entry, model: model, copy: copy, revealItem: revealItem) { opened = nil }
                .preferredColorScheme(scheme)
                .id(entry.id)
        }
        .onAppear(perform: openLinkedJob)
        .onChange(of: linkedJob.flatMap { id in entries.first { $0.id == id }?.id }) { _ in
            openLinkedJob()
        }
        .task(id: linkedJob) {
            guard let linkedJob else { return }
            do {
                try await Task.sleep(for: .seconds(5))
                if self.linkedJob == linkedJob { self.linkedJob = nil }
            } catch { return }
        }
    }

    /// Keep selection and filter controls available when active filters hide all operations.
    private func toolbar(_ rows: [ActivityEntry]) -> some View {
        HStack(spacing: 10) {
            HStack(spacing: 7) {
                Image(systemName: "magnifyingglass").foregroundStyle(.secondary).accessibilityHidden(true)
                TextField("Search activity", text: $search).textFieldStyle(.plain)
                if !search.isEmpty {
                    Button { search = "" } label: { Image(systemName: "xmark.circle.fill").foregroundStyle(.secondary) }
                        .buttonStyle(.plain).accessibilityLabel("Clear activity search")
                }
            }
            .padding(.horizontal, 9).padding(.vertical, 6)
            .background(Color(nsColor: .textBackgroundColor), in: RoundedRectangle(cornerRadius: 7))
            .overlay { RoundedRectangle(cornerRadius: 7).strokeBorder(Brand.border(scheme)).allowsHitTesting(false) }
            Picker("Status", selection: $status) {
                Text("All statuses").tag("All statuses")
                ForEach(["Queued", "Running", "Paused", "Completed", "Failed", "Recovery Required", "Cancelling", "Cancelled"], id: \.self) {
                    Text($0).tag($0)
                }
            }.labelsHidden().fixedSize()
            Button("Open Details") { opened = rows.first { $0.id == selection } }
                .disabled(!rows.contains { $0.id == selection })
        }.padding(16).background(Brand.canvas(scheme))
    }

    /// Explain why pending operations are waiting and offer manual queue recovery.
    @ViewBuilder private var queuePauseNotice: some View {
        let paused = model.status["paused"] as? Bool == true
        let batteryPaused = model.status["battery_paused"] as? Bool == true
        if model.connection == .connected && (paused || batteryPaused) {
            VStack(spacing: 0) {
                HStack(spacing: 12) {
                    Image(systemName: paused ? "pause.circle" : "battery.50")
                        .foregroundStyle(Brand.accent).accessibilityHidden(true)
                    VStack(alignment: .leading, spacing: 3) {
                        Text(paused ? "Queue paused" : "Processing paused on battery")
                            .font(.callout.weight(.semibold))
                        Text(paused && batteryPaused ? "Connect this Mac to power and resume the queue to continue."
                             : batteryPaused ? "Connect this Mac to power to resume processing."
                             : "Pending operations will wait until you resume the queue.")
                            .font(.callout).foregroundStyle(.secondary)
                    }.fixedSize(horizontal: false, vertical: true)
                    Spacer()
                    if paused {
                        Button("Resume Queue") { model.send([["command":"pause", "paused":false]]) }
                            .fixedSize()
                    }
                }.padding(.horizontal, 16).padding(.vertical, 10)
                Divider()
            }.background(Brand.canvas(scheme))
        }
    }

    /// Open the notification's operation as soon as its Activity row is available.
    private func openLinkedJob() {
        guard let linkedJob, let entry = entries.first(where: { $0.id == linkedJob }) else { return }
        if !filtered.contains(where: { $0.id == linkedJob }) {
            search = ""
            status = "All statuses"
        }
        selection = linkedJob
        opened = entry
        self.linkedJob = nil
    }
}

/// Inspect one operation, including its current progress, recorded transfers and diagnostics.
private struct ActivityDetail: View {
    /// Keep an operation button disabled until the service response reaches Activity.
    private enum JobUpdate {
        case sending, awaitingSnapshot
    }

    let entry: ActivityEntry
    @ObservedObject var model: StorageModel
    let copy: (ActivityEntry) -> Bool
    let revealItem: (String) -> Void
    let close: () -> Void
    @Environment(\.colorScheme) private var scheme
    @State private var files: [Record]?
    @State private var fileError: String?
    @State private var fileSearch = ""
    @State private var copied = false
    @State private var jobUpdate: JobUpdate?
    @State private var jobUpdateError: String?

    private var current: ActivityEntry {
        ActivityEntry(id: entry.id, name: entry.name, policy: entry.policy,
                      record: model.jobs.first { $0["id"] as? Int == entry.id } ?? entry.record)
    }

    var body: some View {
        let job = current
        let record = job.record
        let result = record["result"] as? Record ?? [:]
        let action = record["action"] as? Record ?? [:]
        let item = model.items.first { ($0["item"] as? Record)?["id"] as? String == record["item"] as? String }
        let policy = item?["item"] as? Record ?? [:]
        VStack(spacing: 0) {
            HStack(alignment: .top, spacing: 12) {
                Image(systemName: job.statusSymbol)
                    .font(.system(size: 20, weight: .semibold)).foregroundStyle(job.statusColor)
                    .frame(width: 42, height: 42)
                    .background(job.statusColor.opacity(0.12), in: RoundedRectangle(cornerRadius: 11))
                    .accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 4) {
                    Text(job.name).font(.title2.weight(.semibold)).accessibilityAddTraits(.isHeader)
                    HStack(spacing: 6) {
                        Text(job.operation).foregroundStyle(.secondary)
                        Text("·").foregroundStyle(.secondary).accessibilityHidden(true)
                        Text(job.status).fontWeight(.semibold).foregroundStyle(job.statusColor)
                    }.font(.callout)
                }
                Spacer(minLength: 8)
                if let id = policy["id"] as? String {
                    Button("Open Managed Item") { close(); revealItem(id) }
                }
            }
            .padding(.horizontal, 24).padding(.vertical, 16)
            Divider()
            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    if let error = record["error"] as? String {
                        GroupBox("Error") {
                            Text(error).textSelection(.enabled).frame(maxWidth: .infinity, alignment: .leading)
                        }.foregroundStyle(.red)
                    }
                    operationSummary(job)
                    if let target = action["target"] as? String {
                        locationRow("Destination", target)
                    }
                    if let path = (action["folder"] as? String) ?? (action["path"] as? String) {
                        locationRow("Selected path", path)
                    }
                    if let path = result["archive"] as? String {
                        locationRow("Saved archive", path)
                    }
                    if let archive = result["archive"] as? String {
                        Button("Show Archive in Finder") {
                            NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: archive)])
                        }
                    }
                    if let count = result["count"] as? Int {
                        GroupBox(count == 0 ? "Source Check Passed" : "Source Issues (\(count))") {
                            VStack(alignment: .leading, spacing: 8) {
                                ForEach(Array((result["issues"] as? [Record] ?? []).enumerated()), id: \.offset) { _, issue in
                                    detailIssue(issue)
                                }
                                if count > (result["issues"] as? [Record] ?? []).count {
                                    Text("Showing the entries recorded by this scan.").font(.caption).foregroundStyle(.secondary)
                                }
                            }.frame(maxWidth: .infinity, alignment: .leading).padding(.vertical, 6)
                        }
                    }
                    fileActivity
                    disclosure("Job Details") {
                        Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 18, verticalSpacing: 8) {
                            detailRow("Job number", job.id.formatted())
                            detailRow("Queued", timestamp(record["queued"]))
                            if let started = record["started"] as? Double {
                                detailRow("Started", timestamp(started))
                                if let finished = record["finished"] as? Double {
                                    detailRow("Finished", timestamp(finished))
                                    detailRow("Duration", Duration.seconds(max(0, finished - started))
                                        .formatted(.units(allowed: [.hours, .minutes, .seconds])))
                                }
                            }
                            detailRow("Attempts", String(record["attempts"] as? Int ?? 0))
                            if let path = record["current"] as? String {
                                detailRow(job.canCancel ? "Current path" : "Last path", path)
                            }
                        }
                    }
                    if let item {
                        disclosure("Current Storage Policy") {
                            Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 18, verticalSpacing: 8) {
                                if let name = storagePolicyName(policy) { detailRow("Policy", name) }
                                if let source = (item["source_override"] as? String) ?? (policy["source"] as? String) {
                                    detailRow("Local source", source)
                                }
                                if let destination = policy["destination"] as? String {
                                    detailRow("Dropbox destination", destination)
                                }
                                if let exclusions = policy["exclusions"] as? [String], !exclusions.isEmpty {
                                    detailRow("Exclusions", exclusions.joined(separator: ", "))
                                }
                            }
                        }
                    }
                }.padding(.horizontal, 24).padding(.vertical, 16)
            }
            if let jobUpdateError {
                Label(jobUpdateError, systemImage: "exclamationmark.circle")
                    .foregroundStyle(.red).textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.horizontal, 24).padding(.bottom, 12)
            }
            FormFooter {
                Button(copied ? "Debug Report Copied" : "Copy Debug Report") { copied = copy(job) }
                Spacer()
                if jobUpdate != nil {
                    ProgressView().controlSize(.small).accessibilityLabel("Updating job")
                }
                Group {
                    if job.canCancel {
                        Button("Cancel Job") { updateJob("cancel") }
                    } else if job.canRetry {
                        Button("Retry Job") { updateJob("retry") }
                    }
                }
                .disabled(jobUpdate != nil || model.connection != .connected)
                Button("Done", action: close).buttonStyle(BrandPrimaryButton()).keyboardShortcut(.cancelAction)
            }
        }
        .frame(width: 640, height: 540)
        .background(Color(nsColor: .textBackgroundColor))
        .onAppear(perform: loadFiles)
        .onChange(of: job.state) { _ in loadFiles() }
        .onReceive(model.$jobs.dropFirst()) { _ in
            if jobUpdate == .awaitingSnapshot { jobUpdate = nil }
        }
        .onChange(of: model.connection) { connection in
            if connection != .connected && jobUpdate == .awaitingSnapshot {
                jobUpdate = nil
                jobUpdateError = connection.message
            }
        }
    }

    /// Show overall counts and live progress before the job's technical details.
    private func operationSummary(_ job: ActivityEntry) -> some View {
        let record = job.record
        let completed = record["processed_files"] as? Int
        let total = record["total_files"] as? Int
        let finished = record["finished"] as? Double
        return VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 18) {
                if let completed, let total {
                    fact("Entries checked", "\(completed.formatted()) of \(total.formatted())")
                }
                if record["processed_bytes"] is NSNumber {
                    fact("Copied", ByteCountFormatter.string(fromByteCount: job.bytes, countStyle: .file))
                }
                fact(finished == nil ? "Queued" : "Finished", timestamp(finished ?? job.queued))
                Spacer(minLength: 0)
            }
            if job.canCancel, let completed, let total, total > 0 {
                ProgressView(value: Double(min(completed, total)), total: Double(total))
                    .accessibilityLabel("Entries checked")
            }
        }
        .padding(12).frame(maxWidth: .infinity, alignment: .leading)
        .background(Brand.canvas(scheme), in: RoundedRectangle(cornerRadius: 9))
    }

    /// Display a short operation value together with its label.
    private func fact(_ label: String, _ value: String) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(label).font(.caption).foregroundStyle(.secondary)
            Text(value).font(.callout.weight(.semibold)).monospacedDigit()
        }.accessibilityElement(children: .combine)
    }

    /// Keep operational paths visible without showing the full diagnostics panel.
    private func locationRow(_ title: String, _ path: String) -> some View {
        LabeledContent(title) {
            Text(path).textSelection(.enabled).multilineTextAlignment(.trailing)
        }.font(.callout)
    }

    /// Keep optional timing and policy metadata available in the sheet.
    private func disclosure<Content: View>(_ title: String, @ViewBuilder content: () -> Content) -> some View {
        let details = content()
        return DisclosureGroup {
            details.padding(.top, 8)
        } label: {
            Text(title).font(.callout.weight(.semibold))
        }
        .padding(12).background(Brand.canvas(scheme), in: RoundedRectangle(cornerRadius: 9))
    }

    /// Render a labelled value that remains selectable for troubleshooting.
    private func detailRow(_ label: String, _ value: String) -> some View {
        GridRow {
            Text(label).font(.subheadline.weight(.semibold)).fixedSize(horizontal: true, vertical: false)
            Text(value).textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
                .foregroundStyle(.secondary).frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    /// Render a source-check finding from the recorded scan.
    private func detailIssue(_ issue: Record) -> some View {
        let path = issue["path"] as? String ?? ""
        return VStack(alignment: .leading, spacing: 2) {
            Text(path.isEmpty ? "Source itself" : path).font(.system(.caption, design: .monospaced)).textSelection(.enabled)
            Text(issue["reason"] as? String ?? "").font(.caption).foregroundStyle(.secondary)
        }
    }

    /// Format service timestamps in the user's locale.
    private func timestamp(_ value: Any?) -> String {
        (value as? Double).map { Date(timeIntervalSince1970: $0).formatted(date: .abbreviated, time: .standard) } ?? "—"
    }

    private var fileActivity: some View {
        GroupBox("Recorded Transfers") {
            VStack(alignment: .leading, spacing: 8) {
                if let fileError {
                    Text(fileError).foregroundStyle(.red).textSelection(.enabled)
                    Button("Try Again", action: loadFiles)
                } else if let files, files.isEmpty {
                    Text("No file transfers recorded.").foregroundStyle(.secondary)
                    if current.canCancel { Button("Refresh Transfers", action: loadFiles) }
                } else if let files {
                    let matching = files.filter { fileSearch.isEmpty || ($0["path"] as? String ?? "").localizedStandardContains(fileSearch) }
                    HStack {
                        TextField("Search recorded paths", text: $fileSearch)
                        if current.canCancel { Button("Refresh", action: loadFiles) }
                    }
                    Text(matching.count == files.count
                         ? "\(files.count.formatted()) recorded"
                         : "\(matching.count.formatted()) of \(files.count.formatted()) recorded")
                        .help("Large jobs show a sample of recorded transfers.")
                        .font(.caption).foregroundStyle(.secondary)
                    ForEach(Array(matching.enumerated()), id: \.offset) { _, file in
                        HStack(alignment: .firstTextBaseline) {
                            Text(file["path"] as? String ?? "").font(.system(.caption, design: .monospaced))
                                .textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
                            Spacer()
                            Text(ByteCountFormatter.string(fromByteCount: file["bytes"] as? Int64 ?? 0, countStyle: .file))
                                .font(.caption).foregroundStyle(.secondary).fixedSize()
                        }
                    }
                } else {
                    ProgressView().controlSize(.small).accessibilityLabel("Loading recorded transfers")
                }
            }.frame(maxWidth: .infinity, alignment: .leading).padding(.vertical, 6)
        }
    }

    /// Submit one job action and show a rejection where the action was requested.
    private func updateJob(_ command: String) {
        guard jobUpdate == nil else { return }
        jobUpdate = .sending
        jobUpdateError = nil
        model.send([["command": command, "job": entry.id]], onFailure: { error in
            jobUpdate = nil
            jobUpdateError = error
        }) { _ in
            jobUpdate = .awaitingSnapshot
        }
    }

    /// Refresh the sampled transfer log without changing the selection.
    private func loadFiles() {
        fileError = nil
        model.send([["command":"job_details", "job":entry.id]], onFailure: { fileError = $0 }) {
            files = $0 as? [Record] ?? []
        }
    }
}

/// Preserve the preview, selection and active operation while navigating the window.
private struct CleanupState {
    var report: Record?
    var selected = Set<String>()
    var running = false
    var message: String?
    var error: String?
    var progress: Progress?
}

/// A page of paths from the current cleanup plan.
private struct CleanupPathPage {
    let paths: [String]
    let next: Int
    let done: Bool
    let total: Int?
}

/// Identifies one category and the scan it belongs to.
private struct CleanupPathReview: Identifiable {
    let id: String
    let title: String
    let count: Int
    let token: String
    let searchAvailable: Bool
}

/// Show the exact paths included in a cleanup category before it is moved to Trash.
private struct CleanupPathSheet: View {
    let review: CleanupPathReview
    let model: StorageModel
    let close: () -> Void
    @Environment(\.colorScheme) private var scheme
    @State private var paths: [String] = []
    @State private var next = 0
    @State private var done = false
    @State private var loading = false
    @State private var error: String?
    @State private var searchText = ""
    @State private var query = ""
    @State private var matchingCount: Int?

    private var searchTerm: String { searchText.trimmingCharacters(in: .whitespacesAndNewlines) }

    private var resultCount: String {
        if loading && paths.isEmpty { return "" }
        if error != nil && paths.isEmpty { return "" }
        let total = matchingCount ?? review.count
        if total == 0 { return "" }
        let noun = total == 1 ? "entry" : "entries"
        let label = matchingCount == nil ? noun : "matching \(noun)"
        if paths.count == total { return "\(total.formatted()) \(label)" }
        return "\(paths.count.formatted()) of \(total.formatted()) \(label)"
    }

    var body: some View {
        VStack(spacing: 0) {
            FormHeading(title: review.title, symbol: "folder",
                        subtitle: "These paths are from your last scan. The Cleanup checkbox selects the entire category.")
                .padding(20)
            if review.searchAvailable { searchControls }
            Divider()
            pathList
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .background(Color(nsColor: .textBackgroundColor))
            if let error, !paths.isEmpty {
                previewError(error).frame(maxWidth: .infinity, alignment: .leading).padding(16)
            }
            FormFooter {
                Text(resultCount).font(.caption).foregroundStyle(.secondary)
                Spacer()
                if loading && !paths.isEmpty {
                    ProgressView().controlSize(.small).accessibilityLabel("Loading more entries")
                } else if !loading && !done {
                    Button(error == nil ? "Load More" : "Try Again", action: load)
                }
                Button("Done", action: close).buttonStyle(BrandPrimaryButton()).keyboardShortcut(.cancelAction)
            }
        }
        .frame(width: 560, height: review.count > 4 ? 440 : 330)
        .background(Brand.canvas(scheme))
        .onAppear(perform: load)
    }

    /// Apply the search from its field, clear control or submit button.
    private var searchControls: some View {
        HStack(spacing: 8) {
            Image(systemName: "magnifyingglass").foregroundStyle(.secondary).accessibilityHidden(true)
            TextField("Search paths (case-sensitive)", text: $searchText)
                .textFieldStyle(.roundedBorder)
                .accessibilityLabel("Search cleanup paths")
                .accessibilityHint("Matches letter case. Press Return to search.")
                .onSubmit(applySearch)
            if !searchText.isEmpty || !query.isEmpty {
                Button {
                    searchText = ""
                    applySearch()
                } label: {
                    Label("Clear Search", systemImage: "xmark.circle.fill").labelStyle(.iconOnly)
                }.buttonStyle(.borderless).disabled(loading)
            }
            Button("Search", action: applySearch)
                .disabled(loading || searchTerm == query)
        }.padding(.horizontal, 20).padding(.bottom, 12)
    }

    /// Display every recorded path, with a dedicated state when there are no rows.
    @ViewBuilder private var pathList: some View {
        if paths.isEmpty {
            if let error {
                previewError(error).padding(20)
            } else if done {
                VStack(spacing: 8) {
                    Image(systemName: query.isEmpty ? "folder" : "magnifyingglass")
                        .font(.title3).accessibilityHidden(true)
                    Text(query.isEmpty ? "No entries in this scan" : "No paths match your search")
                        .font(.callout.weight(.medium))
                }.foregroundStyle(.secondary).padding(20)
            } else {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small).accessibilityHidden(true)
                    Text("Loading entries…").foregroundStyle(.secondary)
                }
            }
        } else {
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 0) {
                    ForEach(Array(paths.enumerated()), id: \.offset) { index, path in
                        pathLabel(path)
                            .font(.system(.callout, design: .monospaced))
                            .textSelection(.enabled)
                            .fixedSize(horizontal: false, vertical: true)
                            .padding(.vertical, 8)
                        if index + 1 < paths.count { Divider() }
                    }
                }.padding(.horizontal, 20)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            .accessibilityLabel("Recorded cleanup paths")
            .id(query)
        }
    }

    /// Emphasize the final path component while keeping the complete path selectable.
    private func pathLabel(_ path: String) -> Text {
        let nameStart = path.lastIndex(of: "/").map { path.index(after: $0) } ?? path.startIndex
        let parent = Text(String(path[..<nameStart])).foregroundColor(.secondary)
        let name = Text(String(path[nameStart...])).fontWeight(.semibold)
        return Text("\(parent)\(name)")
    }

    /// Explain a failed preview request without discarding paths already loaded.
    private func previewError(_ message: String) -> some View {
        Label(message, systemImage: "exclamationmark.circle").foregroundStyle(.red)
            .textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
    }

    /// Start the filter from the beginning of the recorded category.
    private func applySearch() {
        guard !loading, searchTerm != query else { return }
        query = searchTerm
        paths = []
        next = 0
        done = false
        matchingCount = nil
        load()
    }

    /// Append the next page and retain the current list if a request fails.
    private func load() {
        guard !loading, !done else { return }
        loading = true
        error = nil
        model.readCleanupPaths(token: review.token, category: review.id, query: query, after: next) { result in
            loading = false
            switch result {
            case .success(let page):
                paths.append(contentsOf: page.paths)
                next = page.next
                done = page.done
                if let total = page.total { matchingCount = total }
            case .failure(let failure):
                error = failure.localizedDescription
            }
        }
    }
}

/// Review cleanup categories and move selected groups to Trash in one operation.
private struct CleanupView: View {
    @ObservedObject var model: StorageModel
    @Binding var cleanup: CleanupState
    @State private var showingConfirmation = false
    @State private var pathReview: CleanupPathReview?
    @State private var showingMaintenance = false
    @State private var showingKeptGroups = false
    @Environment(\.colorScheme) private var scheme

    /// A group of entries governed by the same cleanup rule.
    private struct Group: Identifiable {
        let id: String
        let title: String
        let explanation: String
        let count: Int
        let bytes: Int64
        let partial: Bool

        var countLabel: String {
            "\(count.formatted()) \(count == 1 ? "entry" : "entries")"
        }

        var selectable: Bool { id != "history" && id != "protected" }
    }

    private var groups: [Group] {
        let protectsReferences = cleanup.report?["reference_protection"] as? Bool == true
        let definitions = [
            ("excluded_backup", "Excluded files in Dropbox backups",
             "Backups that match exclusions. If the source is missing, the backup may be the only copy."),
            ("excluded_recovery", "Recovery copies matching exclusions",
             "Earlier versions matching exclusions. Trashing them removes the versions from Recovery."),
            ("untracked", "Recovery copies without a source record",
             "Versions without a known original path. Some may be the only copy."),
            ("history", "Other Recovery history",
             "Earlier versions whose original path is still included."),
            ("protected", protectsReferences ? "Protected Recovery copies" : "Recovery copies used by conflicts",
             protectsReferences ? "Cleanup keeps versions used by conflicts or covered by a registered Dropbox Reference." :
                "Versions needed to resolve a sync conflict.")
        ]
        let values = cleanup.report?["groups"] as? [String: Record] ?? [:]
        return definitions.compactMap { id, title, explanation in
            guard let group = values[id], let count = group["count"] as? Int, count > 0 else { return nil }
            return Group(id: id, title: title, explanation: explanation, count: count, bytes: group["bytes"] as? Int64 ?? 0,
                         partial: group["partial"] as? Bool ?? false)
        }
    }

    private var selectedGroups: [Group] {
        groups.filter { cleanup.selected.contains($0.id) }
    }

    private var selectedCount: Int {
        selectedGroups.reduce(0) { $0 + $1.count }
    }

    /// Format the selected entries' combined estimate, including any incomplete group.
    private var selectedSize: String {
        let bytes = selectedGroups.reduce(Int64(0)) { $0 + $1.bytes }
        return size(bytes) + (selectedGroups.contains(where: \.partial) ? "+" : "")
    }

    private var canRun: Bool { !cleanup.running && model.connection == .connected }
    private var previewToken: String? {
        guard cleanup.report?["preview_available"] as? Bool == true else { return nil }
        return cleanup.report?["token"] as? String
    }

    var body: some View {
        let available = groups.filter(\.selectable)
        let kept = groups.filter { !$0.selectable }
        return VStack(spacing: 0) {
            VStack(alignment: .leading, spacing: 12) {
                scanControls
                if let message = cleanup.message {
                    Text(message).foregroundStyle(.secondary).textSelection(.enabled)
                }
                if let error = cleanup.error {
                    Label(error, systemImage: "exclamationmark.circle")
                        .foregroundStyle(.red).textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                }
                if let report = cleanup.report {
                    scanNotes(report)
                    if groups.isEmpty {
                        ScanState(symbol: "checkmark.circle", title: "No cleanup entries",
                                  description: "No removable copies or Recovery versions were found in the scanned folders.")
                    } else {
                        results(available: available, kept: kept)
                    }
                } else if cleanup.message == nil && cleanup.error == nil {
                    ScanState(symbol: "doc.text.magnifyingglass", title: "Find copies you can review",
                              description: "Scan Dropbox backups and Recovery. Scanning leaves your files in place.")
                }
            }
            .padding(16)
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
            if !available.isEmpty {
                FormFooter {
                    VStack(alignment: .leading, spacing: 3) {
                        Text(selectedCount == 0 ? "No entries selected" : "\(selectedCount.formatted()) selected")
                            .font(.callout.weight(.semibold))
                        if selectedCount > 0 {
                            Text("\(selectedSize) estimated on this Mac")
                                .font(.caption).foregroundStyle(.secondary)
                        }
                    }.frame(minHeight: 34, alignment: .leading)
                        .accessibilityElement(children: .combine)
                    Spacer()
                    Button("Move Selected to Trash…", role: .destructive) { showingConfirmation = true }
                        .disabled(!canRun || selectedCount == 0)
                }
            }
        }
        .sheet(item: $pathReview) { review in
            CleanupPathSheet(review: review, model: model) { pathReview = nil }
        }
        .confirmationDialog("Move \(selectedCount.formatted()) \(selectedCount == 1 ? "entry" : "entries") to Trash?",
                            isPresented: $showingConfirmation,
                            titleVisibility: .visible) {
            Button("Move to Trash", role: .destructive, action: clean)
        } message: {
            let categories = selectedGroups.map { "• \($0.title) (\($0.countLabel))" }.joined(separator: "\n")
            Text("\(categories)\n\n\(selectedSize) estimated on this Mac. Some entries may be the only copy. Local source files stay in place.\n\nDropBoxMate rechecks each entry before moving it. Dropbox can sync removals to other Macs.")
        }
    }

    /// Show a first step or completed empty scan in the workspace.
    private struct ScanState: View {
        let symbol: String
        let title: String
        let description: String

        var body: some View {
            VStack(alignment: .leading, spacing: 6) {
                Label(title, systemImage: symbol)
                    .font(.headline)
                    .accessibilityAddTraits(.isHeader)
                Text(description)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            .padding(14)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(Color(nsColor: .controlBackgroundColor), in: RoundedRectangle(cornerRadius: 8))
        }
    }

    /// Keep scanning in the foreground and make local database maintenance available after a scan.
    private var scanControls: some View {
        HStack(spacing: 10) {
            if cleanup.report == nil {
                Button("Scan Cleanup", action: scan)
                    .buttonStyle(BrandPrimaryButton())
                    .disabled(!canRun)
            } else {
                Button("Scan Again", action: scan).disabled(!canRun)
            }
            if cleanup.running {
                ProgressView().controlSize(.small).accessibilityLabel("Cleanup in progress")
            }
            if let progress = cleanup.progress {
                Button("Stop Cleanup") {
                    progress.cancel()
                    cleanup.message = "Stopping cleanup…"
                }.disabled(progress.isCancelled)
            }
            Spacer()
            if let database = cleanup.report?["database"] as? Record, cleanup.progress == nil {
                Button("Database Maintenance…") { showingMaintenance = true }
                    .buttonStyle(.borderless)
                    .disabled(!canRun)
                    .popover(isPresented: $showingMaintenance, arrowEdge: .bottom) {
                        VStack(alignment: .leading, spacing: 10) {
                            Text("Local Database").font(.headline).accessibilityAddTraits(.isHeader)
                            Text("\(size(database["bytes"] as? Int64 ?? 0)) on this Mac. Compacting can free database space and keeps job history.")
                                .foregroundStyle(.secondary)
                                .fixedSize(horizontal: false, vertical: true)
                            Button("Compact Database") {
                                showingMaintenance = false
                                compact()
                            }.disabled(!canRun)
                        }.padding(16).frame(width: 260)
                    }
            }
        }
    }

    /// Explain the limits of the scan before the user reviews the results.
    @ViewBuilder private func scanNotes(_ report: Record) -> some View {
        if report["skipped_offline"] as? Bool == true {
            Label("Some online-only folders could not be scanned.", systemImage: "icloud")
                .font(.caption).foregroundStyle(.secondary)
        }
        if let skippedBackups = report["skipped_backups"] as? Int, skippedBackups > 0 {
            Label(skippedBackups == 1
                  ? "Skipped 1 backup folder with a symbolic link in its managed path."
                  : "Skipped \(skippedBackups.formatted()) backup folders with symbolic links in their managed paths.",
                  systemImage: "exclamationmark.triangle")
                .font(.caption).foregroundStyle(Brand.warning)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    /// Separate selectable copies from versions that Cleanup keeps.
    private func results(available: [Group], kept: [Group]) -> some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 12) {
                if !available.isEmpty {
                    VStack(alignment: .leading, spacing: 4) {
                        Text("Copies Available to Review")
                            .font(.headline).accessibilityAddTraits(.isHeader)
                        Text(available.contains(where: \.partial)
                             ? "Estimated space on this Mac. A + marks an incomplete estimate."
                             : "Estimated space on this Mac.")
                            .font(.caption).foregroundStyle(.secondary)
                    }
                    groupRows(available)
                }
                if !kept.isEmpty {
                    if available.isEmpty {
                        Label("Kept in Recovery", systemImage: "lock")
                            .font(.headline).accessibilityAddTraits(.isHeader)
                        groupRows(kept)
                    } else {
                        let count = kept.reduce(0) { $0 + $1.count }
                        DisclosureGroup(isExpanded: $showingKeptGroups) {
                            groupRows(kept).padding(.top, 8)
                        } label: {
                            Text("\(count.formatted()) \(count == 1 ? "entry" : "entries") kept in Recovery")
                                .font(.callout.weight(.semibold))
                        }
                    }
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(.bottom, 1)
        }
    }

    /// Show each group's exact selection control, size and review action.
    private func groupRows(_ rows: [Group]) -> some View {
        VStack(spacing: 0) {
            ForEach(rows) { group in
                HStack(alignment: .top, spacing: 12) {
                    VStack(alignment: .leading, spacing: 3) {
                        if group.selectable {
                            Toggle(isOn: Binding(
                                get: { cleanup.selected.contains(group.id) },
                                set: { value in
                                    if value { cleanup.selected.insert(group.id) } else { cleanup.selected.remove(group.id) }
                                }
                            )) {
                                Text(group.title).font(.callout.weight(.semibold))
                            }.toggleStyle(.checkbox).disabled(!canRun)
                                .accessibilityHint(group.explanation)
                        } else {
                            Label(group.title, systemImage: "lock")
                                .font(.callout.weight(.semibold))
                        }
                        Text(group.explanation).font(.caption).foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                            .padding(.leading, 22)
                    }.frame(maxWidth: .infinity, alignment: .leading)
                    VStack(alignment: .trailing, spacing: 4) {
                        Text(size(group.bytes) + (group.partial ? "+" : ""))
                            .font(.callout.monospacedDigit())
                        Text(group.countLabel).font(.caption).foregroundStyle(.secondary)
                        if group.selectable, let token = previewToken {
                            Button("Review…") {
                                pathReview = CleanupPathReview(id: group.id, title: group.title,
                                                               count: group.count, token: token,
                                                               searchAvailable: cleanup.report?["preview_search_available"] as? Bool == true)
                            }.buttonStyle(.borderless).tint(Brand.accent).disabled(!canRun)
                                .accessibilityLabel("Review entries in \(group.title)")
                        }
                    }.fixedSize()
                }.padding(10)
                if group.id != rows.last?.id { Divider() }
            }
        }
        .background(Color(nsColor: .controlBackgroundColor), in: RoundedRectangle(cornerRadius: 8))
        .overlay {
            RoundedRectangle(cornerRadius: 8).strokeBorder(Brand.border(scheme)).allowsHitTesting(false)
        }
    }

    /// Scan once and preselect groups that currently match exclusions.
    private func scan() {
        guard canRun else { return }
        showingKeptGroups = false
        cleanup = CleanupState(running: true, message: "Scanning for cleanup candidates…")
        model.scanCleanup { result, error in
            cleanup.report = result
            cleanup.selected = Set(groups.map(\.id)).intersection(["excluded_backup", "excluded_recovery"])
            cleanup.message = nil
            cleanup.error = error
            cleanup.running = false
        }
    }

    /// Move the reviewed groups in bounded batches and report any skipped entries.
    private func clean() {
        guard canRun, selectedCount > 0, let token = cleanup.report?["token"] as? String else { return }
        cleanup.running = true
        cleanup.message = "Moving selected entries to Trash…"
        cleanup.error = nil
        let progress = Progress(totalUnitCount: Int64(selectedCount))
        cleanup.progress = progress
        model.trashCleanup(token: token, categories: cleanup.selected.sorted(), progress: progress) { moved, skipped, failed, skippedBackups, error, finished in
            if !finished {
                if !progress.isCancelled { cleanup.message = "Moved \(moved.formatted()) to Trash…" }
                return
            }
            var summary = "Moved \(moved.formatted()) to Trash."
            if skipped > 0 { summary += " Skipped \(skipped.formatted()) changed or unavailable entries." }
            if skippedBackups { summary += " Some backup folders could not be rechecked because their managed paths contain symbolic links." }
            if failed > 0 { summary += " Couldn’t move \(failed.formatted()) entries." }
            if progress.isCancelled { summary += " Cleanup stopped." }
            if moved > 0 { summary += " Emptying the Trash may free space on this Mac." }
            cleanup = CleanupState(message: summary, error: error)
        }
    }

    /// Compact the local database without changing job history.
    private func compact() {
        guard canRun else { return }
        cleanup.running = true
        cleanup.message = "Compacting database…"
        cleanup.error = nil
        model.send([["command": "compact_database"]], onFailure: { error in
            cleanup.running = false
            cleanup.message = nil
            cleanup.error = error
        }) { result in
            cleanup.running = false
            cleanup.report?["database"] = result
            cleanup.message = "Database compacted."
        }
    }

    /// Format the space allocated on this Mac.
    private func size(_ bytes: Int64) -> String {
        ByteCountFormatter.string(fromByteCount: bytes, countStyle: .file)
    }
}

/// The sections shown in the settings workspace.
enum SettingsCategory: String, CaseIterable, Identifiable {
    case storage = "Storage"
    case processing = "Processing"
    case backup = "Backup Defaults"
    case service = "Background Service"
    case appearance = "Appearance"
    case notifications = "Notifications"
    case recovery = "Machine Recovery"
    case cleanup = "Cleanup"
    case diagnostics = "Diagnostics"

    var id: Self { self }
    var symbol: String {
        switch self {
        case .storage: return "externaldrive"
        case .processing: return "slider.horizontal.3"
        case .backup: return "arrow.up.doc"
        case .service: return "gearshape"
        case .appearance: return "circle.lefthalf.filled"
        case .notifications: return "bell"
        case .recovery: return "clock.arrow.circlepath"
        case .cleanup: return "trash"
        case .diagnostics: return "stethoscope"
        }
    }

    var editsPreferences: Bool {
        switch self {
        case .processing, .backup, .appearance, .notifications: return true
        default: return false
        }
    }
}

/// Keep unsaved values and save feedback while the window displays another page.
private struct PreferenceEdits {
    var values: Record = [:]
    var pacing: String?
    var reserve: String?
    var retention: String?
    var exclusionInput: String?
    var saving = false
    var failure: String?
    var saved = false

    var modified: Bool { !values.isEmpty || pacing != nil || reserve != nil || retention != nil || exclusionInput != nil }
}

/// One workspace for app settings, preference edits and service actions.
private struct SettingsWorkspace<Actions: View>: View {
    let original: Record
    let available: Bool
    @Binding var category: SettingsCategory
    @Binding var edits: PreferenceEdits
    @ViewBuilder let actions: (SettingsCategory) -> Actions
    let save: (Record, @escaping (String) -> Void, @escaping () -> Void) -> Void
    @Environment(\.colorScheme) private var scheme

    private var value: Record { original.merging(edits.values) { _, edited in edited } }

    /// Bind one typed control to the preferences payload.
    private func binding<T>(_ key: String, _ fallback: T) -> Binding<T> {
        Binding { value[key] as? T ?? fallback } set: {
            edits.values[key] = $0
        }
    }

    /// Keep raw input visible until validation succeeds.
    private func numeric(_ input: Binding<String?>, key: String, fallback: UInt64) -> Binding<String> {
        Binding { input.wrappedValue ?? String(value[key] as? UInt64 ?? fallback) }
            set: { input.wrappedValue = $0 }
    }

    private var pacingText: Binding<String> { numeric($edits.pacing, key: "transfer_mib_per_second", fallback: 0) }
    private var reserveText: Binding<String> { numeric($edits.reserve, key: "minimum_free_mib", fallback: 0) }
    private var retentionText: Binding<String> { numeric($edits.retention, key: "default_retention_days", fallback: 30) }
    private var pacingIssue: String? { UInt64(pacingText.wrappedValue) == nil ? "Enter zero or a positive whole number." : nil }
    private var reserveIssue: String? { UInt64(reserveText.wrappedValue) == nil ? "Enter zero or a positive whole number." : nil }
    private var retentionIssue: String? { !(1...36500).contains(UInt64(retentionText.wrappedValue) ?? 0) ? "Enter between 1 and 36,500 days." : nil }
    private var invalidEdits: Bool {
        (edits.pacing != nil && pacingIssue != nil) || (edits.reserve != nil && reserveIssue != nil) ||
            (edits.retention != nil && retentionIssue != nil)
    }

    var body: some View {
        HStack(spacing: 0) {
            ScrollView {
                VStack(alignment: .leading, spacing: 4) {
                    ForEach(SettingsCategory.allCases) { item in
                        WorkspaceNavigationButton(title: item.rawValue, symbol: item.symbol, selected: category == item) {
                            category = item
                        }
                    }
                }.padding(10)
            }
            .frame(width: 184).background(Brand.canvas(scheme))
            .accessibilityLabel("Settings sections")
            Divider()
            VStack(spacing: 0) {
                Label(category.rawValue, systemImage: category.symbol)
                    .font(.title3.weight(.semibold)).accessibilityAddTraits(.isHeader)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.horizontal, 20).padding(.vertical, 15)
                Divider()
                if category.editsPreferences {
                    ScrollView {
                        VStack(alignment: .leading, spacing: 16) {
                            switch category {
                            case .backup: backupDefaults
                            case .appearance: appearance
                            case .notifications: notifications
                            default: processing
                            }
                        }.padding(20).frame(maxWidth: .infinity, alignment: .leading)
                    }.disabled(!available || edits.saving)
                } else {
                    actions(category)
                }
                if let failure = edits.failure {
                    Label(failure, systemImage: "exclamationmark.circle")
                        .foregroundStyle(.red).textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(.horizontal, 20).padding(.bottom, 12)
                }
                if category.editsPreferences || edits.modified {
                    FormFooter {
                        Button("Revert") { edits = PreferenceEdits() }.disabled(!edits.modified || edits.saving)
                        Spacer()
                        if edits.saving { ProgressView().controlSize(.small).accessibilityLabel("Saving") }
                        if edits.saved && !edits.modified { Label("Saved", systemImage: "checkmark.circle").foregroundStyle(.secondary) }
                        Button("Save Preferences", action: commit).buttonStyle(BrandPrimaryButton())
                            .keyboardShortcut(.defaultAction)
                            .disabled(!available || !edits.modified || edits.saving || invalidEdits)
                    }
                }
            }.frame(maxWidth: .infinity, maxHeight: .infinity)
        }
    }

    private var processing: some View {
        VStack(alignment: .leading, spacing: 14) {
            Stepper("Concurrent jobs: \(value["concurrent_jobs"] as? Int ?? 2)",
                    value: binding("concurrent_jobs", 2), in: 1...4)
            Text("Jobs for the same item run in order.").font(.caption).foregroundStyle(.secondary)
            HStack(alignment: .top, spacing: 12) {
                LabelledField(title: "Speed per worker", placeholder: "0", text: pacingText,
                              issue: pacingIssue, unit: "MiB/s")
                LabelledField(title: "Free-space reserve", placeholder: "0", text: reserveText,
                              issue: reserveIssue, unit: "MiB")
            }
            Text("Set either limit to zero to turn it off.").font(.caption).foregroundStyle(.secondary)
            Toggle("Pause processing on battery", isOn: binding("pause_on_battery", false))
        }
    }

    private var backupDefaults: some View {
        VStack(alignment: .leading, spacing: 14) {
            Picker("Deleted files", selection: binding("default_deletion", "preserve")) {
                Text("Preserve").tag("preserve")
                Text("Move to Recovery").tag("recover")
                Text("Retain, then move to Recovery").tag("retain")
                Text("Mirror").tag("mirror")
            }
            LabelledField(title: "Default retention", placeholder: "30", text: retentionText, issue: retentionIssue, unit: "days")
            LabelledField(title: "Default exclusions", placeholder: "*.tmp, cache/**", text: Binding(
                get: { edits.exclusionInput ?? (value["default_exclusions"] as? [String] ?? []).joined(separator: ", ") },
                set: { edits.exclusionInput = $0 }))
        }
    }

    private var appearance: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Appearance").font(.subheadline.weight(.semibold))
            FormChoices(options: [("system", "Match Mac"), ("light", "Light"), ("dark", "Dark")],
                        choice: binding("appearance", "system"))
        }
    }

    private var notifications: some View {
        VStack(alignment: .leading, spacing: 10) {
            Toggle("Send operation notifications", isOn: binding("notifications", true))
            Text("macOS controls notification permission for the DropBoxMate menu bar companion.")
                .font(.caption).foregroundStyle(.secondary)
        }
    }

    /// Send only validated values to the service.
    private func commit() {
        guard !invalidEdits else { return }
        var value = self.value
        if let input = edits.pacing, let speed = UInt64(input) { value["transfer_mib_per_second"] = speed }
        if let input = edits.reserve, let space = UInt64(input) { value["minimum_free_mib"] = space }
        if let input = edits.retention, let retention = UInt64(input) { value["default_retention_days"] = retention }
        if let exclusionInput = edits.exclusionInput {
            value["default_exclusions"] = exclusionInput.components(separatedBy: ",")
                .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }.filter { !$0.isEmpty }
        }
        edits.saving = true
        edits.failure = nil
        save(value, { error in
            edits.saving = false
            edits.failure = error
        }, {
            edits = PreferenceEdits(saved: true)
        })
    }
}

/// Reviews portable definitions first, then offers individual mapping and restore actions.
struct RecoveryView: View {
    /// Report a confirmed save or explain the service's rejection beside its input.
    private enum MappingFeedback {
        case saved
        case rejected(String)
    }

    let draft: RecoveryDraft
    @ObservedObject var model: StorageModel
    let close: () -> Void
    @State private var imported = false
    @State private var selected: String?
    @State private var path = ""
    @State private var restorePlan: Record?
    @State private var savingMapping = false
    @State private var mappingFeedback: MappingFeedback?
    @State private var working = false
    @State private var otherRevision: Record?
    private var items: [Record] { draft.manifest["items"] as? [Record] ?? [] }
    private var selection: Record? { items.first { $0["id"] as? String == selected } }
    private var mappingIssue: String? {
        if case .rejected(let message) = mappingFeedback { return message }
        return nil
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            FormHeading(title: imported ? "Map Items on This Mac" : "Review Portable Configuration",
                        symbol: "clock.arrow.circlepath",
                        subtitle: imported ? "Choose an item to map its path, restore its contents or activate its schedule." :
                            "Review the definitions before importing. New and changed items begin suspended.")
            List(selection: $selected) {
                ForEach(items.indices, id: \.self) { index in
                    let item = items[index]
                    VStack(alignment: .leading) {
                        Text(item["name"] as? String ?? "Untitled item")
                        Text(item["source"] as? String ?? item["destination"] as? String ?? "").font(.caption).foregroundStyle(.secondary)
                    }.tag(item["id"] as? String ?? "")
                }
            }.frame(height: 175)
            if !imported, let revisions = model.status["divergent_revisions"] as? [String], !revisions.isEmpty {
                Menu("Inspect Other Published Revisions") {
                    ForEach(revisions, id: \.self) { revision in
                        Button(String(revision.prefix(8))) {
                            model.send([["command":"inspect_configuration","revision":revision]]) { otherRevision = $0 as? Record }
                        }
                    }
                }
                if let otherRevision, let otherItems = otherRevision["items"] as? [Record] {
                    Text("Other revision: " + otherItems.compactMap { $0["name"] as? String }.joined(separator: ", "))
                        .font(.caption).textSelection(.enabled)
                }
            }
            if imported, let item = selection, let id = item["id"] as? String {
                LabelledField(title: "Local path", placeholder: "/Users/…", text: $path,
                              symbol: "folder", issue: PathInputKind.absolute.issue(for: path) ?? mappingIssue)
                    .onChange(of: path) { _ in
                        mappingFeedback = nil
                        restorePlan = nil
                    }
                HStack {
                    Button("Save Mapping") { saveMapping(id) }
                    Button("Activate") {
                        mappingFeedback = nil
                        model.send([["command":"enable", "id":id, "enabled":true, "source_override":path]])
                    }
                    Button("Review Restore…") {
                        model.send([["command":"plan", "id":id, "action":["kind":"restore", "target":path]]]) {
                            restorePlan = $0 as? Record
                        }
                    }
                    if savingMapping {
                        ProgressView().controlSize(.small).accessibilityLabel("Saving mapping")
                    }
                }.disabled(savingMapping || !path.hasPrefix("/"))
                if case .saved = mappingFeedback {
                    Label("Mapping saved. The item is suspended.", systemImage: "checkmark.circle.fill")
                        .font(.callout).foregroundStyle(Brand.accent)
                }
                if let restorePlan, let target = (restorePlan["action"] as? Record)?["target"] as? String {
                    let bytes = restorePlan["estimated_bytes"] as? Int64
                    Text(bytes.map { "Estimated restore size: " + ByteCountFormatter.string(fromByteCount: $0, countStyle: .file) } ?? "Estimated restore size unavailable.")
                    Text(target).font(.caption).foregroundStyle(.secondary)
                    Button("Queue Verified Restore") {
                        model.send([["command":"queue", "id":id, "action":["kind":"restore", "target":target]]])
                        self.restorePlan = nil
                    }.disabled(restorePlan["target_exists"] as? Bool == true)
                    if restorePlan["target_exists"] as? Bool == true { Text("Choose a new path. This destination contains files.") }
                }
            }
            if !model.error.isEmpty { Text(model.error).foregroundStyle(.red).textSelection(.enabled) }
            HStack {
                Button(imported ? "Done" : "Cancel", action: close).keyboardShortcut(.cancelAction)
                Spacer()
                if !imported {
                    if draft.conflicting { Button("Publish This Mac’s Definitions") { apply(keepLocal: true) } }
                    Button(draft.conflicting ? "Use Reviewed Dropbox Revision" : "Import Suspended") {
                        apply(keepLocal: false)
                    }.buttonStyle(BrandPrimaryButton()).keyboardShortcut(.defaultAction)
                }
            }.disabled(working)
        }.padding(24).frame(width: 620)
        .onChange(of: selected) { _ in
            path = ""
            mappingFeedback = nil
            restorePlan = nil
        }
        .onChange(of: model.error) { _ in working = false }
    }

    /// Save the local path with the item suspended, and show feedback for the same input.
    private func saveMapping(_ id: String) {
        let submittedPath = path
        savingMapping = true
        mappingFeedback = nil
        let finish: (MappingFeedback) -> Void = { feedback in
            savingMapping = false
            if selected == id && path == submittedPath { mappingFeedback = feedback }
        }
        model.send([["command":"enable", "id":id, "enabled":false, "source_override":submittedPath]],
                   onFailure: { finish(.rejected($0)) }) { _ in finish(.saved) }
    }

    /// Apply only the revision shown by the wizard.
    private func apply(keepLocal: Bool) {
        guard let revision = draft.manifest["revision"] as? String else { return }
        working = true
        var request: Record = ["command":"recover_configuration", "revision":revision, "keep_local":keepLocal]
        if let file = draft.file { request["file"] = file.path }
        model.send([request]) { _ in
            working = false
            if keepLocal { close() } else { imported = true }
        }
    }
}

/// Lets the user select a policy, review its effects and register the item.
struct SetupView: View {
    @State var value: Draft
    let names: [String: String]
    let save: (Draft, @escaping (String) -> Void) -> Void
    let cancel: () -> Void
    @Environment(\.colorScheme) private var scheme
    @State private var saving = false
    @State private var failure: String?

    private let summaries = ["backup":"Keep a copy of local changes.", "sync":"Keep both locations in sync.",
                             "linked":"Link the original path to Dropbox. Keep a recovery copy.",
                             "archive":"Remove the original only after you confirm the Dropbox upload.",
                             "reference":"Use an existing Dropbox item."]
    private let deletionRules = ["preserve":"Preserve Dropbox copies", "recover":"Move to Recovery",
                                 "retain":"Retain, then move to Recovery", "mirror":"Mirror deletions"]
    private let timedSchedules = ["hourly", "daily", "weekly", "interval"]
    private let schedules = ["manual":"Manually", "continuous":"When files change", "startup":"At service startup",
                             "hourly":"Hourly", "daily":"Daily", "weekly":"Weekly", "interval":"Custom interval"]
    private var effect: String {
        switch value.mode {
        case "backup": return "Keep the original and copy changes into Dropbox."
        case "sync": return "Maintain both copies and preserve independently changed versions for review."
        case "linked": return "Replace the original path with a symbolic link after verifying the copy. Keep a retained original for recovery."
        case "archive":
            return value.exclusionPatterns.isEmpty
                ? "Keep the original until you confirm Dropbox has uploaded the verified archive."
                : "Keep the original because this policy excludes some entries from the archive."
        default: return "Register this Dropbox location so you can restore copies when needed."
        }
    }
    private var nameIssue: String? {
        value.name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? "Enter a name." : nil
    }
    private var destinationIssue: String? {
        value.destination.isEmpty ? "Enter a Dropbox destination." : PathInputKind.relative.issue(for: value.destination)
    }
    private var intervalIssue: String? {
        value.schedule == "interval" && (Int(value.seconds) ?? 0) < 1 ? "Enter a positive number of seconds." : nil
    }
    private var retentionIssue: String? {
        value.mode == "backup" && value.deletion == "retain" && !(1...36500).contains(Int(value.retentionDays) ?? 0)
            ? "Enter between 1 and 36,500 days." : nil
    }
    private var exclusionIssue: String? {
        value.mode == "linked" && !value.exclusionPatterns.isEmpty
            ? "Linked Storage requires every file. Clear the exclusion patterns under Scheduling and file rules."
            : nil
    }
    private var valid: Bool {
        [nameIssue, destinationIssue, intervalIssue, retentionIssue, exclusionIssue].allSatisfy { $0 == nil }
    }
    private var policySymbol: String { storagePolicySymbols[value.mode] ?? "folder" }
    private var primaryActionTitle: String {
        if !value.preview { return "Review Policy" }
        if value.editing { return "Save Changes" }
        return value.checksSourceBeforeFirstRun ? "Add and Check Source" : "Confirm and Queue"
    }

    var body: some View {
        VStack(spacing: 0) {
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    if value.preview {
                        FormHeading(title: "Review \(names[value.mode] ?? "Storage Policy")",
                                    symbol: policySymbol, subtitle: effect)
                        review
                    } else {
                        FormHeading(title: value.editing ? "Edit Storage Policy" : "Add Managed Item",
                                    symbol: value.editing ? "slider.horizontal.3" : "folder.badge.plus",
                                    subtitle: value.editing ? "" : "Choose how this item is stored in Dropbox.")
                        if !value.path.isEmpty {
                            Label(value.path, systemImage: "folder")
                                .font(.system(.caption, design: .monospaced)).foregroundStyle(.secondary)
                                .lineLimit(2).truncationMode(.middle).textSelection(.enabled)
                                .help(value.path)
                        }
                        fields
                    }
                }.padding(24)
            }.id(value.preview)
            if let failure {
                Label(failure, systemImage: "exclamationmark.circle.fill")
                    .foregroundStyle(Brand.warning).font(.callout).textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.horizontal, 24).padding(.vertical, 10)
            }
            FormFooter {
                Button(value.preview ? "Back" : "Cancel") {
                    failure = nil
                    if value.preview { value.preview = false } else { cancel() }
                }.keyboardShortcut(.cancelAction).disabled(saving)
                Spacer()
                if saving { ProgressView().controlSize(.small).accessibilityLabel("Saving") }
                Button(primaryActionTitle) {
                    if value.preview {
                        saving = true
                        failure = nil
                        save(value) { error in
                            saving = false
                            failure = error
                        }
                    } else {
                        value.preview = true
                    }
                }.buttonStyle(BrandPrimaryButton()).keyboardShortcut(.defaultAction)
                    .disabled(!valid || saving)
            }
        }.frame(width: 590, height: value.preview ? 420 : (value.advanced ? 580 : 492))
            .background(Color(nsColor: .textBackgroundColor)).interactiveDismissDisabled(saving)
    }

    private var fields: some View {
        VStack(alignment: .leading, spacing: 16) {
            if !value.editing && value.mode != "reference" {
                VStack(alignment: .leading, spacing: 8) {
                    Text("Storage policy").font(.subheadline.weight(.semibold))
                    LazyVGrid(columns: [GridItem(.flexible()), GridItem(.flexible())], spacing: 8) {
                        ForEach(["backup", "sync", "linked", "archive"], id: \.self) { policy in policyOption(policy) }
                    }
                }
            } else {
                Label(names[value.mode] ?? value.mode, systemImage: policySymbol)
                    .font(.headline).foregroundStyle(Brand.accent)
            }
            if let exclusionIssue {
                Label(exclusionIssue, systemImage: "exclamationmark.triangle")
                    .font(.callout).foregroundStyle(Brand.warning).fixedSize(horizontal: false, vertical: true)
            }
            HStack(alignment: .top, spacing: 12) {
                LabelledField(title: "Name", placeholder: "Design files", text: $value.name, issue: nameIssue)
                LabelledField(title: "Dropbox destination", placeholder: "Projects/Design", text: $value.destination,
                              symbol: "folder", issue: destinationIssue)
                    .disabled(value.editing)
            }
            schedulingRules
        }
        .onAppear {
            if intervalIssue != nil || retentionIssue != nil { value.advanced = true }
        }
    }

    /// Keep the entire scheduling header clickable and group its controls by purpose.
    private var schedulingRules: some View {
        VStack(alignment: .leading, spacing: 0) {
            Button {
                value.advanced.toggle()
            } label: {
                HStack(spacing: 11) {
                    Image(systemName: "calendar.badge.clock").foregroundStyle(Brand.accent)
                        .frame(width: 28).accessibilityHidden(true)
                    VStack(alignment: .leading, spacing: 3) {
                        Text("Scheduling and file rules").font(.subheadline.weight(.semibold))
                        Text(scheduleSummary).font(.caption).foregroundStyle(.secondary)
                    }
                    Spacer()
                    Image(systemName: value.advanced ? "chevron.up" : "chevron.down")
                        .font(.caption.weight(.semibold)).foregroundStyle(.secondary).accessibilityHidden(true)
                }
                .padding(12)
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Scheduling and file rules")
            .accessibilityValue(value.advanced ? "Expanded" : "Collapsed")
            .accessibilityHint(value.advanced ? "Hide scheduling and file rules" : "Show scheduling and file rules")
            if value.advanced {
                Divider()
                VStack(alignment: .leading, spacing: 12) {
                    Picker("Run schedule", selection: $value.schedule) {
                        ForEach(["manual","continuous","startup","hourly","daily","weekly","interval"], id: \.self) {
                            Text(schedules[$0] ?? $0).tag($0)
                        }
                    }
                    if value.schedule == "interval" {
                        LabelledField(title: "Interval", placeholder: "3600", text: $value.seconds,
                                      issue: intervalIssue, unit: "seconds")
                    }
                    if timedSchedules.contains(value.schedule) {
                        Toggle("Catch up after downtime", isOn: $value.catchUp)
                    }
                    Divider()
                    if value.mode == "backup" {
                        Picker("Deleted files", selection: $value.deletion) {
                            ForEach(["preserve", "recover", "retain", "mirror"], id: \.self) {
                                Text(deletionRules[$0] ?? $0).tag($0)
                            }
                        }
                        if value.deletion == "retain" {
                            LabelledField(title: "Retention period", placeholder: "30", text: $value.retentionDays,
                                          issue: retentionIssue, unit: "days")
                        }
                    }
                    VStack(alignment: .leading, spacing: 5) {
                        LabelledField(title: "Exclusion patterns", placeholder: "**/node_modules, *.tmp", text: $value.exclusions)
                        Text("Use glob patterns separated by commas. For example, **/node_modules skips dependency folders at any depth.").font(.caption).foregroundStyle(.secondary)
                    }
                    Toggle("Send notifications for this item", isOn: $value.notifications)
                }.padding(14)
            }
        }
        .background(Color(nsColor: .controlBackgroundColor), in: RoundedRectangle(cornerRadius: 10))
        .overlay { RoundedRectangle(cornerRadius: 10).strokeBorder(Brand.border(scheme)).allowsHitTesting(false) }
    }

    private var scheduleSummary: String {
        if value.schedule == "interval", let seconds = Int(value.seconds), seconds > 0 {
            return "Every \(Duration.seconds(seconds).formatted(.units(allowed: [.days, .hours, .minutes, .seconds])))"
        }
        return schedules[value.schedule] ?? value.schedule
    }

    private func policyOption(_ policy: String) -> some View {
        let selected = value.mode == policy
        return Button {
            value.mode = policy
            if exclusionIssue != nil { value.advanced = true }
        } label: {
            HStack(alignment: .top, spacing: 9) {
                Image(systemName: storagePolicySymbols[policy] ?? "folder").frame(width: 18).foregroundStyle(Brand.accent)
                VStack(alignment: .leading, spacing: 3) {
                    Text(names[policy] ?? policy).font(.subheadline.weight(.semibold))
                    Text(summaries[policy] ?? "").font(.caption).foregroundStyle(.secondary)
                }
                Spacer(minLength: 1)
                if selected { Image(systemName: "checkmark.circle.fill").foregroundStyle(Brand.accent).accessibilityHidden(true) }
            }
            .padding(10).frame(maxWidth: .infinity, minHeight: 61, alignment: .leading)
            .background(selected ? Brand.accent.opacity(0.1) : Color(nsColor: .controlBackgroundColor),
                        in: RoundedRectangle(cornerRadius: 9))
            .overlay { RoundedRectangle(cornerRadius: 9).strokeBorder(selected ? Brand.accent : Brand.border(scheme)) }
            .contentShape(Rectangle())
        }.buttonStyle(.plain).accessibilityAddTraits(selected ? [.isSelected] : [])
    }

    /// Summarize the exact source, destination, and rules that will be saved.
    private var review: some View {
        var fields = [("Name", value.name)]
        if !value.path.isEmpty { fields.append(("Local source", value.path)) }
        fields.append(("Dropbox destination", value.destination))
        fields.append(("Schedule", scheduleSummary))
        if timedSchedules.contains(value.schedule) {
            fields.append(("Catch up", value.catchUp ? "On" : "Off"))
        }
        if value.mode == "backup" {
            fields.append(("Deleted files", deletionRules[value.deletion] ?? value.deletion))
            if value.deletion == "retain" { fields.append(("Retention", "\(value.retentionDays) days")) }
        }
        if !value.exclusionPatterns.isEmpty { fields.append(("Exclusions", value.exclusions)) }
        fields.append(("Notifications", value.notifications ? "On" : "Off"))

        return Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 18, verticalSpacing: 0) {
            ForEach(fields.indices, id: \.self) { index in
                GridRow {
                    Text(fields[index].0).font(.subheadline.weight(.semibold))
                        .fixedSize(horizontal: true, vertical: false)
                    Text(fields[index].1).font(.callout).foregroundStyle(.secondary)
                        .textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }.padding(.vertical, 8)
                if index < fields.count - 1 { Divider().gridCellUnsizedAxes(.horizontal) }
            }
        }
        .padding(.horizontal, 16).padding(.vertical, 8)
        .background(Brand.canvas(scheme), in: RoundedRectangle(cornerRadius: 10))
    }

}

extension Notification.Name {
    static let openDropBoxMateSettings = Self("DropBoxMate.openSettings")
}

/// A single Finder selection awaiting the desktop's current registrations.
struct FinderSelection {
    let id = UUID()
    let url: URL
    let run: Bool
}

/// Activate the main window and receive Finder Services requests.
final class DesktopDelegate: NSObject, NSApplicationDelegate, ObservableObject {
    @Published var finderSelection: FinderSelection?
    var openMainWindow: (() -> Void)?

    /// Read a single local item from Finder and hand it to the desktop.
    @objc func openFinderSelection(_ pasteboard: NSPasteboard, userData: String, error: AutoreleasingUnsafeMutablePointer<NSString?>) {
        let urls = pasteboard.readObjects(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL] ?? []
        guard urls.count == 1, let url = urls.first, url.isFileURL else {
            error.pointee = "Select one file or folder in Finder to use DropBoxMate."
            return
        }
        NSApp.activate(ignoringOtherApps: true)
        openMainWindow?()
        finderSelection = FinderSelection(url: url, run: userData == "run")
    }

    /// Register the Services provider when the application starts.
    func applicationDidFinishLaunching(_ notification: Notification) {
        NSApp.servicesProvider = self
        NSUpdateDynamicServices()
        NSApp.setActivationPolicy(.regular)
        NSApp.activate(ignoringOtherApps: true)
    }
}

@main
struct DropBoxMateApp: App {
    @NSApplicationDelegateAdaptor(DesktopDelegate.self) private var delegate
    @Environment(\.openWindow) private var openWindow
    var body: some Scene {
        Window("DropBoxMate", id: "main") {
            DesktopView()
                .environmentObject(delegate)
                .handlesExternalEvents(preferring: ["dropboxmate://activity"], allowing: ["dropboxmate://activity"])
                .onAppear { delegate.openMainWindow = { openWindow(id: "main") } }
        }
            .handlesExternalEvents(matching: ["dropboxmate://activity"])
            .defaultSize(width: 1050, height: 670)
            .windowStyle(.titleBar)
            .commands {
                CommandGroup(replacing: .appSettings) {
                    Button("Settings…") {
                        NotificationCenter.default.post(name: .openDropBoxMateSettings, object: nil)
                    }.keyboardShortcut(",", modifiers: .command)
                }
                CommandGroup(replacing: .help) {
                    if let version = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String,
                       let guide = URL(string: "https://github.com/lcherone/DropBoxMate/blob/v\(version)/docs/USING-DROPBOXMATE.md") {
                        Button("DropBoxMate User Guide") { NSWorkspace.shared.open(guide) }
                    }
                }
            }
    }
}
