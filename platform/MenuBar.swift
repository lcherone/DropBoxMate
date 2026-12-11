import AppKit
import UserNotifications

/// Presents service health and common actions in the native menu bar.
final class MenuBar: NSObject, NSApplicationDelegate, UNUserNotificationCenterDelegate {
    private let statusItem = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
    private let worker = DispatchQueue(label: "local.dropboxmate.menu")
    private var timer: Timer?
    private var previous: Set<String>?
    private var previousAlerts = Set<String>()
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
        render(status: [:], jobs: [])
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
            let status = self.call(["command": "status"]) as? [String: Any] ?? [:]
            let jobs = self.call(["command": "jobs"]) as? [[String: Any]] ?? []
            let items = self.call(["command": "list"]) as? [[String: Any]] ?? []
            DispatchQueue.main.async {
                self.polling = false
                self.render(status: status, jobs: jobs)
                self.notify(jobs, items: items, status: status)
            }
        }
    }

    /// Display status and common operations.
    private func render(status: [String: Any], jobs: [[String: Any]]) {
        let active = jobs.filter { ["queued", "running"].contains($0["state"] as? String ?? "") }
        let latest = jobs.first?["state"] as? String
        let paused = status["paused"] as? Bool == true || status["battery_paused"] as? Bool == true
        let warning = latest == "failed" || latest == "recovery_required"
        let state = status.isEmpty ? "Service unavailable" : paused ? "Paused" : warning
            ? "Attention required" : active.isEmpty ? "Idle" : "Working"
        let symbol = status.isEmpty || warning ? "exclamationmark.icloud" : paused ? "pause.circle"
            : active.isEmpty ? "externaldrive" : "arrow.triangle.2.circlepath"
        statusItem.button?.image = NSImage(systemSymbolName: symbol, accessibilityDescription: "DropBoxMate: \(state)")
        statusItem.button?.toolTip = "DropBoxMate: \(state)"
        let menu = NSMenu()
        menu.addItem(withTitle: state, action: nil, keyEquivalent: "")
        if !active.isEmpty { menu.addItem(withTitle: "\(active.count) active or queued", action: nil, keyEquivalent: "") }
        if let job = active.first, let files = job["processed_files"] as? Int, let total = job["total_files"] as? Int {
            menu.addItem(withTitle: "\(files) of \(total) entries transferred", action: nil, keyEquivalent: "")
        }
        if let timestamp = jobs.first(where: { $0["state"] as? String == "completed" })?["finished"] as? Double {
            let date = Date(timeIntervalSince1970: timestamp).formatted(date: .abbreviated, time: .shortened)
            menu.addItem(withTitle: "Last completed: \(date)", action: nil, keyEquivalent: "")
        }
        menu.addItem(.separator())
        append("Open DropBoxMate", #selector(openApp), to: menu)
        append("Review Activity", #selector(openActivity), to: menu)
        if !status.isEmpty {
            let manuallyPaused = status["paused"] as? Bool ?? false
            let pause = append(manuallyPaused ? "Resume Queue" : "Pause Queue", #selector(toggleQueue(_:)), to: menu)
            pause.representedObject = !manuallyPaused
            append("Reconcile Active Items", #selector(reconcile), to: menu)
            if let environment = status["environment"] as? [String: Any],
               let dropbox = environment["dropbox"] as? String, let namespace = environment["namespace"] as? String {
                let item = append("Open Managed Folder", #selector(openFolder(_:)), to: menu)
                item.representedObject = URL(fileURLWithPath: dropbox).appendingPathComponent(namespace)
            }
        }
        menu.addItem(.separator())
        append("Enable Notifications…", #selector(enableNotifications), to: menu)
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
    private func notify(_ jobs: [[String: Any]], items: [[String: Any]], status: [String: Any]) {
        let preferences = status["preferences"] as? [String: Any] ?? [:]
        let enabled = preferences["notifications"] as? Bool ?? true
        let terminal = jobs.filter { ["failed", "completed", "recovery_required"].contains($0["state"] as? String ?? "") }
        let token: ([String: Any]) -> String = { job in
            "\(job["id"] as? Int ?? 0)-\(job["attempts"] as? Int ?? 0)-\(job["state"] as? String ?? "")"
        }
        let captured = Set(terminal.map(token))
        let previous = self.previous
        if !status.isEmpty { self.previous = captured }
        var alerts: [String: String] = [:]
        if status.isEmpty && previous != nil { alerts["service"] = "The background service is unavailable." }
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
            if availability["local_verified"] is NSNumber && availability["cloud_confirmed"] is NSNull {
                alerts["archive-\(id)"] = "\(name) is verified locally and awaits Dropbox confirmation."
            }
            if availability["backup_overdue"] as? Bool == true { alerts["overdue-\(id)"] = "\(name) is overdue for a backup." }
        }
        defer { previousAlerts = Set(alerts.keys) }
        guard enabled, let previous else { return }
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
            post("job-\(id)", title: state == "completed" ? "DropBoxMate operation completed" : "DropBoxMate needs attention",
                body: job["error"] as? String ?? kind.replacingOccurrences(of: "_", with: " ").capitalized,
                retry: state == "completed" ? nil : id)
        }
    }

    private func post(_ identifier: String, title: String, body: String, retry: Int? = nil) {
        let content = UNMutableNotificationContent()
        content.title = title
        content.body = body
        content.categoryIdentifier = retry == nil ? "operation" : "failure"
        if let retry { content.userInfo = ["job":retry] }
        UNUserNotificationCenter.current().add(UNNotificationRequest(identifier: identifier, content: content, trigger: nil))
    }

    func userNotificationCenter(_ center: UNUserNotificationCenter, didReceive response: UNNotificationResponse,
                                withCompletionHandler completion: @escaping () -> Void) {
        if response.actionIdentifier == "retry", let job = response.notification.request.content.userInfo["job"] as? Int {
            worker.async { [weak self] in _ = self?.call(["command":"retry", "job":job]); completion() }
        } else {
            openActivity()
            completion()
        }
    }

    @objc private func openActivity() {
        guard let url = URL(string: "dropboxmate://activity") else { return }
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
            for row in rows where row["enabled"] as? Bool == true && row["awaiting_review"] as? Bool != true {
                if let item = row["item"] as? [String: Any], let id = item["id"] as? String {
                    _ = self.call(["command": "queue", "id": id, "action": ["kind": "reconcile"]])
                }
            }
        }
    }

    @objc private func enableNotifications() {
        UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound]) { _, _ in }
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
