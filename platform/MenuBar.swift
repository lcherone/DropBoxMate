import AppKit
import UserNotifications

/// Presents service health and common actions in the native menu bar.
final class MenuBar: NSObject, NSApplicationDelegate, UNUserNotificationCenterDelegate {
    /// Holds the inputs for one menu and notification refresh.
    private struct Snapshot {
        let status: [String: Any]
        let jobs: [[String: Any]]
        let items: [[String: Any]]
    }

    /// Separates a compatible snapshot from service availability and version errors.
    private enum SnapshotResult {
        case available(Snapshot)
        case unavailable
        case incompatible
    }

    private let statusItem = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
    /// Adapt the folder-and-drive mark to the menu bar’s monochrome appearance.
    private lazy var idleIcon: NSImage = {
        let image = NSImage(size: NSSize(width: 18, height: 16), flipped: true) { _ in
            NSColor.black.setStroke()
            let folder = NSBezierPath()
            folder.move(to: NSPoint(x: 3, y: 8.5))
            folder.line(to: NSPoint(x: 4, y: 2.5))
            folder.line(to: NSPoint(x: 7, y: 2.5))
            folder.line(to: NSPoint(x: 8.5, y: 4))
            folder.line(to: NSPoint(x: 14, y: 4))
            folder.line(to: NSPoint(x: 15, y: 8.5))
            folder.lineWidth = 1.4
            folder.lineCapStyle = .round
            folder.lineJoinStyle = .round
            folder.stroke()

            let drive = NSBezierPath(roundedRect: NSRect(x: 1.5, y: 8.5, width: 15, height: 5.2), xRadius: 1.7, yRadius: 1.7)
            drive.lineWidth = 1.4
            drive.stroke()

            NSColor.black.setFill()
            NSBezierPath(roundedRect: NSRect(x: 4, y: 10.5, width: 3.6, height: 1.2), xRadius: 0.6, yRadius: 0.6).fill()
            NSBezierPath(ovalIn: NSRect(x: 12.7, y: 10.4, width: 1.4, height: 1.4)).fill()
            return true
        }
        image.isTemplate = true
        return image
    }()
    private let worker = DispatchQueue(label: "local.dropboxmate.menu")
    private var timer: Timer?
    private var previous: Set<String>?
    private var previousAlerts = Set<String>()
    private var notificationsEnabled = true
    private var unavailableReported = false
    private var supportsDashboard = false
    private var polling = false
    private var mainBundle: URL {
        Bundle.main.bundleURL.deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
    }
    private var executable: URL {
        mainBundle.appendingPathComponent("Contents/MacOS/dropboxmate-cli")
    }

    /// Build and refresh the menu without blocking the application event loop.
    func applicationDidFinishLaunching(_ notification: Notification) {
        let notifications = UNUserNotificationCenter.current()
        notifications.delegate = self
        let retry = UNNotificationAction(identifier: "retry", title: "Retry")
        let open = UNNotificationAction(identifier: "activity", title: "View Activity", options: [.foreground])
        notifications.setNotificationCategories([
            UNNotificationCategory(identifier: "operation", actions: [open], intentIdentifiers: []),
            UNNotificationCategory(identifier: "failure", actions: [retry, open], intentIdentifiers: [])
        ])
        render(nil)
        timer = Timer.scheduledTimer(withTimeInterval: 3, repeats: true) { [weak self] _ in self?.refresh() }
        refresh()
    }

    /// Read a typed service response using the bundled command-line client.
    private func call(_ request: [String: Any]) -> Any? {
        guard let data = try? JSONSerialization.data(withJSONObject: request),
              let argument = String(data: data, encoding: .utf8) else { return nil }
        let task = Process()
        task.executableURL = executable
        task.arguments = [argument]
        let pipe = Pipe()
        task.standardOutput = pipe
        task.standardError = FileHandle.nullDevice
        do {
            try task.run()
            let result = pipe.fileHandleForReading.readDataToEndOfFile()
            task.waitUntilExit()
            guard task.terminationStatus == 0 else { return nil }
            return try JSONSerialization.jsonObject(with: result, options: .fragmentsAllowed)
        } catch { return nil }
    }

    /// Update status, active jobs and notification events.
    private func refresh() {
        guard !polling else { return }
        polling = true
        worker.async { [weak self] in
            guard let self else { return }
            let result = self.readSnapshot()
            DispatchQueue.main.async {
                self.polling = false
                switch result {
                case .available(let snapshot):
                    self.render(snapshot)
                    self.unavailableReported = false
                    self.notify(snapshot)
                case .incompatible:
                    self.render(nil, connectionTitle: "Service update needed")
                case .unavailable:
                    self.render(nil)
                    if self.previous != nil && self.notificationsEnabled && !self.unavailableReported {
                        self.unavailableReported = true
                        self.post("service", title: "DropBoxMate needs attention", body: "The background service is unavailable.")
                    }
                }
            }
        }
    }

    /// Read one dashboard on current services and require every response on older services.
    private func readSnapshot() -> SnapshotResult {
        if !supportsDashboard {
            guard let status = call(["command": "status"]) as? [String: Any] else { return .unavailable }
            guard status["protocol_version"] as? Int == 1 else { return .incompatible }
            supportsDashboard = status["dashboard_snapshot"] as? Bool == true
            if !supportsDashboard {
                guard let jobs = call(["command": "jobs"]) as? [[String: Any]],
                      let items = call(["command": "list"]) as? [[String: Any]] else { return .unavailable }
                return .available(Snapshot(status: status, jobs: jobs, items: items))
            }
        }
        guard let response = call(["command": "dashboard"]) as? [String: Any],
              let status = response["status"] as? [String: Any],
              let jobs = response["jobs"] as? [[String: Any]],
              let items = response["items"] as? [[String: Any]] else {
            // Probe capabilities again next poll in case the service was replaced.
            supportsDashboard = false
            return .unavailable
        }
        guard status["protocol_version"] as? Int == 1 else {
            supportsDashboard = false
            return .incompatible
        }
        return .available(Snapshot(status: status, jobs: jobs, items: items))
    }

    /// Display status and common operations.
    private func render(_ snapshot: Snapshot?, connectionTitle: String = "Service unavailable") {
        let status = snapshot?.status ?? [:]
        let jobs = snapshot?.jobs ?? []
        let environment = status["environment"] as? [String: Any]
        let active = jobs.filter { ["running", "paused", "cancelling"].contains($0["state"] as? String ?? "") }
        let pendingCount = active.count + jobs.filter { $0["state"] as? String == "queued" }.count
        let recovery = jobs.contains { $0["state"] as? String == "recovery_required" }
        let manuallyPaused = status["paused"] as? Bool == true
        let batteryPaused = status["battery_paused"] as? Bool == true
        let jobPaused = !active.isEmpty && active.allSatisfy { $0["state"] as? String == "paused" }
        var pauseStatuses: [String] = []
        if manuallyPaused { pauseStatuses.append("Queue paused") }
        if batteryPaused { pauseStatuses.append("Processing paused on battery") }
        if pauseStatuses.isEmpty && jobPaused { pauseStatuses.append("Processing paused") }
        let state: String
        let symbol: String?
        switch true {
        case snapshot == nil: (state, symbol) = (connectionTitle, "exclamationmark.icloud")
        case environment == nil: (state, symbol) = ("Dropbox setup required", "externaldrive")
        case status["dropbox_available"] as? Bool == false:
            (state, symbol) = ("Dropbox folder unavailable", "exclamationmark.icloud")
        case recovery: (state, symbol) = ("Recovery required", "exclamationmark.icloud")
        case jobs.first?["state"] as? String == "failed":
            (state, symbol) = ("Attention required", "exclamationmark.icloud")
        case !pauseStatuses.isEmpty: (state, symbol) = (pauseStatuses[0], "pause.circle")
        case pendingCount > 0: (state, symbol) = ("Working", "arrow.triangle.2.circlepath")
        default: (state, symbol) = ("Idle", nil)
        }
        let statuses = [state] + pauseStatuses.filter { $0 != state }
        let summary = "DropBoxMate: " + statuses.joined(separator: ". ")
        if let symbol {
            statusItem.button?.image = NSImage(systemSymbolName: symbol, accessibilityDescription: summary)
        } else {
            statusItem.button?.image = idleIcon
        }
        statusItem.button?.toolTip = summary
        statusItem.button?.setAccessibilityLabel(summary)
        let menu = NSMenu()
        for title in statuses {
            menu.addItem(withTitle: title, action: nil, keyEquivalent: "")
        }
        if pendingCount > 0 { menu.addItem(withTitle: "\(pendingCount) active or queued", action: nil, keyEquivalent: "") }
        if let job = active.first, let files = job["processed_files"] as? Int, let total = job["total_files"] as? Int {
            menu.addItem(withTitle: "\(files) of \(total) entries checked", action: nil, keyEquivalent: "")
        }
        let lastCompletion = jobs.filter { $0["state"] as? String == "completed" }
            .compactMap { $0["finished"] as? Double }.max()
        if let timestamp = lastCompletion {
            let date = Date(timeIntervalSince1970: timestamp).formatted(date: .abbreviated, time: .shortened)
            menu.addItem(withTitle: "Last completed: \(date)", action: nil, keyEquivalent: "")
        }
        menu.addItem(.separator())
        append("Open DropBoxMate", #selector(openApp), to: menu)
        append("Review Activity", #selector(openActivity), to: menu)
        if snapshot != nil {
            let pause = append(manuallyPaused ? "Resume Queue" : "Pause Queue", #selector(toggleQueue(_:)), to: menu)
            pause.representedObject = !manuallyPaused
            if status["dropbox_available"] as? Bool != false,
               let dropbox = environment?["dropbox"] as? String, let namespace = environment?["namespace"] as? String {
                if snapshot?.items.contains(where: isReadyToReconcile) == true {
                    append("Run Ready Items", #selector(reconcile), to: menu)
                }
                let item = append("Open Managed Folder", #selector(openFolder(_:)), to: menu)
                item.representedObject = URL(fileURLWithPath: dropbox).appendingPathComponent(namespace)
            }
        }
        menu.addItem(.separator())
        append("Notification Permission…", #selector(notificationPermission), to: menu)
        append("Close Menu Bar Item", #selector(closeMenu), to: menu)
        statusItem.menu = menu
    }

    /// Register a menu selector on this application delegate.
    @discardableResult
    private func append(_ title: String, _ action: Selector, to menu: NSMenu) -> NSMenuItem {
        let item = menu.addItem(withTitle: title, action: action, keyEquivalent: "")
        item.target = self
        return item
    }

    /// Notify on state transitions and significant completed operations.
    private func notify(_ snapshot: Snapshot) {
        let status = snapshot.status
        let items = snapshot.items
        let preferences = status["preferences"] as? [String: Any] ?? [:]
        notificationsEnabled = preferences["notifications"] as? Bool ?? true
        let terminal = snapshot.jobs.filter { ["failed", "completed", "recovery_required"].contains($0["state"] as? String ?? "") }
        let token: ([String: Any]) -> String = { job in
            "\(job["id"] as? Int ?? 0)-\(job["attempts"] as? Int ?? 0)-\(job["state"] as? String ?? "")"
        }
        let captured = Set(terminal.map(token))
        let previous = self.previous
        self.previous = captured
        var alerts: [String: String] = [:]
        if status["configuration_changed"] as? Bool == true, status["portable_revision"] is String {
            alerts["configuration"] = "A Dropbox configuration revision needs review."
        }
        if status["dropbox_available"] as? Bool == false {
            alerts["dropbox"] = "The selected local Dropbox directory is unavailable."
        }
        for row in items {
            guard let item = row["item"] as? [String: Any], let id = item["id"] as? String,
                  item["notifications"] as? Bool != false else { continue }
            let name = item["name"] as? String ?? "Managed item"
            let availability = row["status"] as? [String: Any] ?? [:]
            if (availability["conflicts"] as? Int ?? 0) > 0 { alerts["conflict-\(id)"] = "\(name) has versions that need reconciliation." }
            if item["mode"] as? String == "archive",
               (item["exclusions"] as? [String] ?? []).isEmpty,
               availability["local_verified"] is NSNumber, availability["cloud_confirmed"] is NSNull {
                alerts["archive-\(id)"] = "\(name) is verified locally and awaits Dropbox confirmation."
            }
            if availability["backup_overdue"] as? Bool == true { alerts["overdue-\(id)"] = "\(name) is overdue for a backup." }
        }
        defer { previousAlerts = Set(alerts.keys) }
        guard notificationsEnabled, let previous else { return }
        for (key, message) in alerts where !previousAlerts.contains(key) {
            post(key, title: "DropBoxMate needs attention", body: message)
        }
        for job in terminal.prefix(40) {
            guard !previous.contains(token(job)), let id = job["id"] as? Int,
                  let state = job["state"] as? String,
                  let action = job["action"] as? [String: Any],
                  let kind = action["kind"] as? String else { continue }
            let item = items.compactMap { $0["item"] as? [String: Any] }
                .first { $0["id"] as? String == job["item"] as? String }
            guard item?["notifications"] as? Bool != false else { continue }
            let major = ["restore", "commit_archive", "transition", "unlink", "convert_reference"].contains(kind)
                || (job["processed_bytes"] as? Int64 ?? 0) >= 1_073_741_824
                || (kind == "reconcile" && !terminal.contains {
                    $0["item"] as? String == job["item"] as? String &&
                    ($0["id"] as? Int ?? id) < id && $0["state"] as? String == "completed"
                })
            guard state != "completed" || major else { continue }
            let operation = ["reconcile": "Policy Run", "incremental": "Continuous Backup"][kind]
                ?? kind.replacingOccurrences(of: "_", with: " ").capitalized
            post("job-\(id)", title: state == "completed" ? "DropBoxMate operation completed" : "DropBoxMate needs attention",
                body: job["error"] as? String ?? operation,
                job: id, canRetry: state != "completed")
        }
    }

    /// Store the operation identifier for opening or retrying the related job.
    private func post(_ identifier: String, title: String, body: String, job: Int? = nil, canRetry: Bool = false) {
        let content = UNMutableNotificationContent()
        content.title = title
        content.body = body
        content.categoryIdentifier = canRetry ? "failure" : "operation"
        if let job { content.userInfo = ["job":job] }
        UNUserNotificationCenter.current().add(UNNotificationRequest(identifier: identifier, content: content, trigger: nil))
    }

    func userNotificationCenter(_ center: UNUserNotificationCenter, didReceive response: UNNotificationResponse,
                                withCompletionHandler completion: @escaping () -> Void) {
        let job = response.notification.request.content.userInfo["job"] as? Int
        if response.actionIdentifier == "retry", let job {
            worker.async { [weak self] in _ = self?.call(["command":"retry", "job":job]); completion() }
        } else {
            showActivity(job: job)
            completion()
        }
    }

    @objc private func openActivity() {
        showActivity(job: nil)
    }

    /// Open Activity directly on the job linked to a notification when available.
    private func showActivity(job: Int?) {
        var location = URLComponents()
        location.scheme = "dropboxmate"
        location.host = "activity"
        if let job { location.queryItems = [URLQueryItem(name: "job", value: String(job))] }
        guard let url = location.url else { return }
        NSWorkspace.shared.open([url], withApplicationAt: mainBundle, configuration: NSWorkspace.OpenConfiguration(), completionHandler: nil)
    }

    @objc private func openApp() {
        NSWorkspace.shared.openApplication(at: mainBundle, configuration: .init())
    }

    @objc private func openFolder(_ sender: NSMenuItem) {
        if let url = sender.representedObject as? URL { NSWorkspace.shared.open(url) }
    }

    @objc private func toggleQueue(_ sender: NSMenuItem) {
        let paused = sender.representedObject as? Bool ?? false
        worker.async { [weak self] in _ = self?.call(["command": "pause", "paused": paused]) }
    }

    @objc private func reconcile() {
        worker.async { [weak self] in
            guard let self, let rows = self.call(["command": "list"]) as? [[String: Any]] else { return }
            for row in rows where self.isReadyToReconcile(row) {
                if let item = row["item"] as? [String: Any], let id = item["id"] as? String {
                    _ = self.call(["command": "queue", "id": id, "action": ["kind": "reconcile"]])
                }
            }
        }
    }

    /// Keep the quick action aligned with the registrations it can reconcile.
    private func isReadyToReconcile(_ row: [String: Any]) -> Bool {
        guard row["enabled"] as? Bool == true, row["awaiting_review"] as? Bool != true else { return false }
        let status = row["status"] as? [String: Any]
        if let released = status?["archive_released"] as? Bool { return !released }
        let item = row["item"] as? [String: Any]
        return item?["mode"] as? String != "archive" || status?["local_present"] as? Bool != false
            || !(status?["cloud_confirmed"] is NSNumber)
    }

    /// Show the current macOS permission or request it if the user has yet to decide.
    @objc private func notificationPermission() {
        let center = UNUserNotificationCenter.current()
        center.getNotificationSettings { [weak self] settings in
            if settings.authorizationStatus == .notDetermined {
                center.requestAuthorization(options: [.alert, .sound]) { granted, error in
                    if let error {
                        self?.showPermissionAlert("Couldn’t request notification permission", detail: error.localizedDescription)
                    } else if !granted {
                        self?.showNotificationsDisabled()
                    }
                }
            } else if settings.authorizationStatus == .denied {
                self?.showNotificationsDisabled()
            } else {
                self?.showPermissionAlert("macOS allows DropBoxMate notifications",
                                          detail: "You can choose which DropBoxMate alerts to send in the app’s notification settings.")
            }
        }
    }

    /// Explain how to change a denied permission after macOS has already shown its prompt.
    private func showNotificationsDisabled() {
        showPermissionAlert("Notifications are off in macOS",
                            detail: "In System Settings → Notifications, select DropBoxMate Menu and turn on Allow Notifications.")
    }

    /// Present permission feedback from the accessory application on the main thread.
    private func showPermissionAlert(_ title: String, detail: String) {
        DispatchQueue.main.async {
            let alert = NSAlert()
            alert.messageText = title
            alert.informativeText = detail
            alert.addButton(withTitle: "OK")
            NSApplication.shared.activate(ignoringOtherApps: true)
            alert.runModal()
        }
    }

    @objc private func closeMenu() {
        NSApplication.shared.terminate(nil)
    }
}

let menuApp = NSApplication.shared
let delegate = MenuBar()
if ProcessInfo.processInfo.arguments.contains("--probe") {
    print(Bundle.main.bundleIdentifier ?? "missing bundle identifier")
} else {
    menuApp.setActivationPolicy(.accessory)
    menuApp.delegate = delegate
    menuApp.run()
}
