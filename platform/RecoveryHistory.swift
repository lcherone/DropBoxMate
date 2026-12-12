import AppKit
import Darwin
import SwiftUI

/// Identifies the selected item's Recovery folder, if it has previous copies.
struct RecoveryHistory: Identifiable {
    let id: String
    let name: String
    let folder: URL?
}

/// A saved file or folder inside a Recovery version directory.
struct RecoveryVersion: Identifiable, Equatable {
    let url: URL
    let saved: Date
    let isDirectory: Bool
    let device: dev_t
    let inode: ino_t

    var id: URL { url }
    var name: String { url.lastPathComponent }
    var savedSecond: Double { saved.timeIntervalSince1970.rounded(.down) }
}

/// Read version names and timestamps without following aliases or opening file contents.
struct RecoveryContents {
    let versions: [RecoveryVersion]
    let limited: Bool
    let skipped: Bool

    /// Inspect a bounded set of version folders, then read their newest copies first.
    static func load(_ folder: URL, limit: Int = 2_000) throws -> Self {
        try checkDirectoryChain(folder.deletingLastPathComponent())
        let rootInfo = try directoryMetadata(folder)
        var folders: [(url: URL, device: dev_t, inode: ino_t, saved: Date)] = []
        var visitedFolders = 0
        var limited = false
        var skipped = false
        let items = FileManager.default.enumerator(at: folder, includingPropertiesForKeys: [],
            options: .skipsSubdirectoryDescendants) { _, _ in
            skipped = true
            return true
        }
        while let version = items?.nextObject() as? URL {
            try Task.checkCancellation()
            guard visitedFolders < limit else { limited = true; break }
            visitedFolders += 1
            guard UUID(uuidString: version.lastPathComponent) != nil else { continue }
            guard let info = try? directoryMetadata(version) else { skipped = true; continue }
            let time = info.st_birthtimespec.tv_sec > 0 ? info.st_birthtimespec : info.st_mtimespec
            let saved = Date(timeIntervalSince1970: Double(time.tv_sec) + Double(time.tv_nsec) / 1_000_000_000)
            folders.append((version, info.st_dev, info.st_ino, saved))
        }
        folders.sort {
            if $0.saved != $1.saved { return $0.saved > $1.saved }
            return $0.url.lastPathComponent < $1.url.lastPathComponent
        }

        try checkDirectoryChain(folder.deletingLastPathComponent())
        let currentRoot = try directoryMetadata(folder)
        guard currentRoot.st_dev == rootInfo.st_dev, currentRoot.st_ino == rootInfo.st_ino else {
            return Self(versions: [], limited: limited, skipped: true)
        }

        // Bound saved-copy entries separately so a large folder list cannot use their entire budget.
        var versions: [RecoveryVersion] = []
        var visitedCopies = 0
        scan: for version in folders {
            try Task.checkCancellation()
            guard let current = try? directoryMetadata(version.url),
                  current.st_dev == version.device, current.st_ino == version.inode else {
                skipped = true
                continue
            }
            let files = FileManager.default.enumerator(at: version.url, includingPropertiesForKeys: [],
                options: .skipsSubdirectoryDescendants) { _, _ in
                skipped = true
                return true
            }
            while let entry = files?.nextObject() as? URL {
                try Task.checkCancellation()
                guard visitedCopies < limit else { limited = true; break scan }
                visitedCopies += 1
                let name = entry.lastPathComponent
                if name.hasPrefix(".dropboxmate-"), name.hasSuffix(".tmp"),
                   UUID(uuidString: String(name.dropFirst(13).dropLast(4))) != nil { continue }
                guard let info = try? metadata(entry) else { skipped = true; continue }
                let kind = info.st_mode & mode_t(S_IFMT)
                guard kind == mode_t(S_IFREG) || kind == mode_t(S_IFDIR) else { continue }
                versions.append(RecoveryVersion(url: entry, saved: version.saved, isDirectory: kind == mode_t(S_IFDIR),
                                                device: info.st_dev, inode: info.st_ino))
            }
        }
        versions.sort {
            if $0.saved != $1.saved { return $0.saved > $1.saved }
            let order = $0.name.localizedStandardCompare($1.name)
            return order == .orderedSame ? $0.url.path < $1.url.path : order == .orderedAscending
        }
        return Self(versions: versions, limited: limited, skipped: skipped)
    }

    /// Confirm the scanned entry and its containing directories before revealing it.
    static func canReveal(_ version: RecoveryVersion, inside folder: URL) -> Bool {
        let versionFolder = version.url.deletingLastPathComponent()
        guard versionFolder.deletingLastPathComponent().path == folder.path, canOpen(versionFolder),
              let info = try? metadata(version.url),
              info.st_dev == version.device, info.st_ino == version.inode else { return false }
        let kind = info.st_mode & mode_t(S_IFMT)
        return kind == mode_t(S_IFREG) || kind == mode_t(S_IFDIR)
    }

    /// Recheck the folder and its ancestors before handing a path to Finder.
    static func canOpen(_ folder: URL) -> Bool {
        (try? checkDirectoryChain(folder)) != nil
    }

    /// Reject an ancestor replaced with a symbolic link after the service verified the path.
    private static func checkDirectoryChain(_ folder: URL) throws {
        let components = folder.pathComponents
        guard folder.isFileURL, components.first == "/" else { throw POSIXError(.EINVAL) }
        var current = URL(fileURLWithPath: "/", isDirectory: true)
        for component in components.dropFirst() {
            current.appendPathComponent(component, isDirectory: true)
            guard try metadata(current).st_mode & mode_t(S_IFMT) == mode_t(S_IFDIR) else {
                throw POSIXError(.ENOTDIR)
            }
        }
    }

    /// Check a directory's offline flag before asking Foundation to enumerate it.
    private static func directoryMetadata(_ folder: URL) throws -> stat {
        let info = try metadata(folder)
        guard info.st_mode & mode_t(S_IFMT) == mode_t(S_IFDIR) else { throw POSIXError(.ENOTDIR) }
        // macOS marks a dataless File Provider directory with this flag.
        guard info.st_flags & 0x4000_0000 == 0 else {
            throw NSError(domain: "DropBoxMate", code: 1, userInfo: [
                NSLocalizedDescriptionKey: "Make the Recovery folder available offline in Dropbox, then refresh."
            ])
        }
        return info
    }

    /// Read metadata for the entry itself, including symbolic links.
    private static func metadata(_ url: URL) throws -> stat {
        var info = stat()
        let status = url.withUnsafeFileSystemRepresentation { path in
            path.map { lstat($0, &info) } ?? -1
        }
        if status != 0 {
            throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
        }
        return info
    }
}

/// Browse previous copies and reveal them in Finder without changing stored files.
struct RecoveryHistorySheet: View {
    /// Copies with the same name that need a more precise timestamp in the table.
    private struct SaveSecond: Hashable {
        let name: String
        let second: Double
    }

    let history: RecoveryHistory
    let close: () -> Void
    @Environment(\.colorScheme) private var scheme
    @State private var scan: RecoveryContents?
    @State private var search = ""
    @FocusState private var searchFocused: Bool
    @State private var selection: URL?
    @State private var sortOrder = [KeyPathComparator(\RecoveryVersion.saved, order: .reverse)]
    @State private var refresh = 0
    @State private var scanError: String?
    @State private var revealError: String?

    private var query: String { search.trimmingCharacters(in: .whitespacesAndNewlines) }

    private var matches: [RecoveryVersion] {
        scan?.versions.filter { query.isEmpty || $0.name.localizedStandardContains(query) } ?? []
    }

    var body: some View {
        let rows = matches
        let selected = rows.first { $0.id == selection }
        let date = Date.FormatStyle.dateTime.year().month(.abbreviated).day().hour().minute().second()
        let exactDate = date.secondFraction(.fractional(3))
        let repeated = Self.repeatedSaveLabels(rows, format: exactDate)
        VStack(spacing: 0) {
            FormHeading(title: "Recovery Versions", symbol: "clock.arrow.circlepath", subtitle: history.name)
                .padding(20)
            Divider()
            if history.folder == nil {
                message("No previous copies", detail: "Previous copies appear here as they are saved.")
            } else {
                searchControls(matching: rows.count)
                Divider()
                if let scanError {
                    message("Couldn’t read Recovery", detail: scanError)
                } else if let scan {
                    let notice = scanNotice(scan)
                    if rows.isEmpty {
                        if let notice {
                            message(scan.versions.isEmpty ? "Recovery scan incomplete" : "No matches in scanned versions",
                                    detail: notice)
                        } else if scan.versions.isEmpty {
                            message("No previous copies found", detail: "")
                        } else {
                            message("No matching filenames", detail: "Try another search.")
                        }
                    } else {
                        Table(rows.sorted(using: sortOrder), selection: $selection, sortOrder: $sortOrder) {
                            TableColumn("Name", value: \.name) { row in
                                Label(row.name, systemImage: row.isDirectory ? "folder" : "doc")
                                    .lineLimit(1).help(row.name)
                            }
                            TableColumn("Saved", value: \.saved) { row in
                                let label = repeated[row.id]
                                let exact = label?.time ?? row.saved.formatted(exactDate)
                                let detail = label?.copy.map { "\(exact), \($0)" } ?? exact
                                HStack(spacing: 8) {
                                    Text(label?.time ?? row.saved.formatted(date)).lineLimit(1)
                                    if let copy = label?.copy {
                                        Text(copy).font(.caption).fixedSize()
                                    }
                                }
                                .foregroundStyle(.secondary)
                                .help(detail)
                                .accessibilityElement(children: .ignore)
                                .accessibilityLabel(detail)
                            }.width(min: 210, ideal: 235)
                        }
                        .tableStyle(.inset(alternatesRowBackgrounds: false))
                        .contextMenu(forSelectionType: URL.self) { selection in
                            if let version = rows.first(where: { selection.contains($0.id) }) {
                                Button("Show in Finder") { reveal(version) }
                            }
                        } primaryAction: { selection in
                            if let version = rows.first(where: { selection.contains($0.id) }) {
                                reveal(version)
                            }
                        }
                        if let notice {
                            Text(notice)
                                .font(.caption).foregroundStyle(.secondary)
                                .frame(maxWidth: .infinity, alignment: .leading).padding(12)
                        }
                    }
                } else {
                    ProgressView().accessibilityLabel("Reading Recovery versions")
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            }
            if let revealError {
                Label(revealError, systemImage: "exclamationmark.circle")
                    .foregroundStyle(.red).padding(12)
            }
            FormFooter {
                if let folder = history.folder {
                    Button("Open Recovery Folder") {
                        revealError = RecoveryContents.canOpen(folder) && NSWorkspace.shared.open(folder)
                            ? nil : "Couldn’t open Recovery in Finder."
                    }
                }
                Spacer()
                if history.folder == nil {
                    Button("Done", action: close)
                        .buttonStyle(BrandPrimaryButton()).keyboardShortcut(.cancelAction)
                } else {
                    Button("Done", action: close).keyboardShortcut(.cancelAction)
                    Button("Show in Finder") {
                        if let selected { reveal(selected) }
                    }.buttonStyle(BrandPrimaryButton()).disabled(selected == nil)
                }
            }
        }
        .frame(width: 620, height: history.folder == nil ? 220 : 440)
        .background(Brand.canvas(scheme))
        .task(id: refresh) { await load() }
    }

    /// Filter the scanned copies and show how many versions match.
    private func searchControls(matching: Int) -> some View {
        HStack(spacing: 8) {
            Image(systemName: "magnifyingglass").foregroundStyle(.secondary).accessibilityHidden(true)
            TextField("Search filenames", text: $search)
                .textFieldStyle(.roundedBorder).focused($searchFocused)
                .accessibilityLabel("Search Recovery filenames")
            if !search.isEmpty {
                Button {
                    search = ""
                    searchFocused = true
                } label: {
                    Label("Clear Search", systemImage: "xmark.circle.fill").labelStyle(.iconOnly)
                }.buttonStyle(.borderless)
            }
            if let scan, !scan.versions.isEmpty {
                let total = scan.versions.count
                let noun = total == 1 ? "version" : "versions"
                Text(query.isEmpty ? "\(total.formatted()) \(noun)" : "\(matching.formatted()) of \(total.formatted()) \(noun)")
                    .font(.caption.monospacedDigit()).foregroundStyle(.secondary)
            }
            Button("Refresh") { refresh += 1 }
                .disabled(scan == nil && scanError == nil)
        }.padding(.horizontal, 20).padding(.vertical, 12)
    }

    /// Recheck a saved copy immediately before handing its path to Finder.
    private func reveal(_ version: RecoveryVersion) {
        guard let folder = history.folder, RecoveryContents.canReveal(version, inside: folder) else {
            revealError = "This version is unavailable. Refresh the list and try again."
            return
        }
        revealError = nil
        NSWorkspace.shared.activateFileViewerSelecting([version.url])
    }

    /// Index same-name versions by saved second and label any copies that still share a displayed time.
    private static func repeatedSaveLabels(
        _ rows: [RecoveryVersion], format: Date.FormatStyle
    ) -> [URL: (time: String, copy: String?)] {
        let groups = Dictionary(grouping: rows) { SaveSecond(name: $0.name, second: $0.savedSecond) }
        var labels: [URL: (time: String, copy: String?)] = [:]
        for group in groups.values where group.count > 1 {
            let times = Dictionary(grouping: group) { $0.saved.formatted(format) }
            for (time, copies) in times {
                for (offset, copy) in copies.enumerated() {
                    let position = copies.count > 1 ? "Copy \(offset + 1) of \(copies.count)" : nil
                    labels[copy.id] = (time, position)
                }
            }
        }
        return labels
    }

    /// Explain why the list cannot confirm what is in the entire Recovery folder.
    private func scanNotice(_ scan: RecoveryContents) -> String? {
        if scan.limited {
            return "The scan reached its limit. Open the Recovery folder in Finder to browse all versions."
        }
        if scan.skipped {
            return "Some Recovery folders or copies couldn’t be read. Open the Recovery folder in Finder to check them."
        }
        return nil
    }

    /// Present an empty or failed scan state in the list area.
    private func message(_ title: String, detail: String) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(title).font(.headline).accessibilityAddTraits(.isHeader)
            if !detail.isEmpty { Text(detail).foregroundStyle(.secondary) }
        }.padding(20).frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .leading)
    }

    /// Scan off the interface thread and discard work when the sheet closes or reloads.
    @MainActor private func load() async {
        guard let folder = history.folder else { return }
        let selectedBeforeRefresh = scan?.versions.first { $0.id == selection }
        scan = nil
        scanError = nil
        revealError = nil
        let worker = Task.detached(priority: .userInitiated) { try RecoveryContents.load(folder) }
        do {
            let result = try await withTaskCancellationHandler {
                try await worker.value
            } onCancel: {
                worker.cancel()
            }
            if !Task.isCancelled {
                scan = result
                selection = selectedBeforeRefresh.flatMap { selected in
                    result.versions.contains(selected) ? selected.id : nil
                }
            }
        } catch {
            if !Task.isCancelled {
                selection = nil
                scanError = error.localizedDescription
            }
        }
    }
}
