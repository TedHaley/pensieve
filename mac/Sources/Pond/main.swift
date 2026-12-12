import AppKit

/// The daemon's HTTP routes on this Mac. A call waits for the answer.
enum Daemon {
    static let base: URL = {
        let env = ProcessInfo.processInfo.environment
        // PENSIEVE_*: the names before the rename, read for one release
        if let u = (env["PONDWIKI_URL"] ?? env["PENSIEVE_URL"]).flatMap(URL.init(string:)) { return u }
        return URL(string: "http://127.0.0.1:\(env["PONDWIKI_PORT"] ?? env["PENSIEVE_PORT"] ?? "8790")")!
    }()

    static func call(_ path: String, post body: [String: Any]? = nil) -> [String: Any]? {
        var r = URLRequest(url: base.appendingPathComponent(path))
        // A daemon that does not run refuses the connection at once. A daemon that runs answers /status from
        // memory, so 3 s is a hung daemon, not a busy one.
        r.timeoutInterval = 3
        if let body {
            r.httpMethod = "POST"
            r.httpBody = try? JSONSerialization.data(withJSONObject: body)
        }
        var out: [String: Any]?
        let done = DispatchSemaphore(value: 0)
        URLSession.shared.dataTask(with: r) { data, _, _ in
            out = data.flatMap { try? JSONSerialization.jsonObject(with: $0) } as? [String: Any]
            done.signal()
        }.resume()
        done.wait()
        return out
    }

    /// The answer of /status in one line. Before the daemon's first count, the counts are absent.
    static func statusLine(_ s: [String: Any]?) -> String {
        guard let s else { return "pond.wiki is not running" }
        if s["opening"] as? Bool == true { return "pond.wiki opens its index…" }
        if s["sessions"] == nil { return "Running · counting the index…" }
        let n = { (k: String) in (s[k] as? Int) ?? 0 }
        return "Running · \(n("sessions")) sessions · \(n("thoughts")) thoughts · \(n("repos")) repos"
    }

    /// One window of /stats in one line:
    /// "Last week · 42 queries · tokens ~31k saved, ~11k spent · time ~9 min saved, ~2 min spent".
    static func statsLine(_ label: String, _ w: [String: Any]?) -> String {
        let n = { (k: String) in (w?[k] as? Int) ?? 0 }
        // lookups only: read, list_repos and name_thought calls are not queries and earn no saving
        let lookups = n("lookups")
        if lookups == 0 { return "\(label) · no queries" }
        return "\(label) · \(lookups) \(lookups == 1 ? "query" : "queries")"
            + " · tokens ~\(tokens(n("tokens_saved"))) saved, ~\(tokens(n("tokens_spent"))) spent"
            + " · time ~\(duration(n("seconds_saved"))) saved, ~\(duration(n("seconds_spent"))) spent"
    }

    static func tokens(_ t: Int) -> String {
        switch t {
        case ..<1_000: return "\(t)"
        case ..<1_000_000: return String(format: t < 10_000 ? "%.1fk" : "%.0fk", Double(t) / 1_000)
        default: return String(format: "%.1fM", Double(t) / 1_000_000)
        }
    }

    static func duration(_ s: Int) -> String {
        switch s {
        case ..<60: return "\(s) s"
        case ..<3_600: return "\(s / 60) min"
        default: return String(format: "%.1f h", Double(s) / 3_600)
        }
    }
}

/// The `pondwiki` program: in the app when build.sh put it there, else the copy that install made.
@MainActor
enum Program {
    static var path: String? {
        let inApp = Bundle.main.bundleURL.appendingPathComponent("Contents/Helpers/pondwiki").path
        let installed = ("~/.pondwiki/bin/pondwiki" as NSString).expandingTildeInPath
        // the copy that install made before the rename, until install runs again
        let old = ("~/.pensieve/bin/pensieve" as NSString).expandingTildeInPath
        return [inApp, installed, old].first { FileManager.default.isExecutableFile(atPath: $0) }
    }

    static func install() {
        confirmAndRun(["install"], "Install pond.wiki?",
                      "This starts the daemon at login, adds the MCP server to Claude Code and Codex, and adds the pond.wiki skills. "
                      + "It also adds a memory block to ~/.claude/CLAUDE.md and a prompt hook to ~/.claude/settings.json. "
                      + "The hook starts in shadow mode: it logs what it would show and shows nothing.")
    }

    static func uninstall() {
        confirmAndRun(["uninstall"], "Uninstall pond.wiki?",
                      "This stops the daemon and removes the MCP server, the skills, the memory block in CLAUDE.md and the "
                      + "prompt hook. The index stays in ~/.pondwiki.")
    }

    static func openData() {
        NSWorkspace.shared.open(URL(fileURLWithPath: ("~/.pondwiki" as NSString).expandingTildeInPath))
    }

    private static func confirmAndRun(_ args: [String], _ title: String, _ text: String) {
        guard let path else { return }
        let ask = NSAlert()
        ask.messageText = title
        ask.informativeText = text
        ask.addButton(withTitle: "Continue")
        ask.addButton(withTitle: "Cancel")
        NSApp.activate(ignoringOtherApps: true)
        guard ask.runModal() == .alertFirstButtonReturn else { return }
        let p = Process()
        p.executableURL = URL(fileURLWithPath: path)
        p.arguments = args
        let pipe = Pipe()
        p.standardOutput = pipe
        p.standardError = pipe
        do {
            try p.run()
            let out = String(data: pipe.fileHandleForReading.readDataToEndOfFile(), encoding: .utf8) ?? ""
            p.waitUntilExit()
            tell(p.terminationStatus == 0 ? "Done" : "The command failed", out)
        } catch {
            tell("The command did not start", error.localizedDescription)
        }
    }

    static func tell(_ title: String, _ text: String) {
        let a = NSAlert()
        a.messageText = title
        a.informativeText = text
        NSApp.activate(ignoringOtherApps: true)
        a.runModal()
    }
}

/// pond.wiki has no Dock icon. The menu bar item shows what the daemon does and opens the settings window. All other
/// use is through the `pondwiki` command and the agents' MCP tools.
@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate, NSMenuDelegate {
    private let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)

    func applicationDidFinishLaunching(_ notification: Notification) {
        NSApp.setActivationPolicy(.accessory)
        item.button?.image = Mark.menuBarImage()
        let menu = NSMenu()
        menu.delegate = self
        item.menu = menu
        // The install script runs install before it opens the app. An app from the disk image offers it here, once.
        let agent = ("~/Library/LaunchAgents/wiki.pond.plist" as NSString).expandingTildeInPath
        if !FileManager.default.fileExists(atPath: agent), !UserDefaults.standard.bool(forKey: "installOffered") {
            UserDefaults.standard.set(true, forKey: "installOffered")
            DispatchQueue.main.async { Program.install() }
        }
    }

    func menuNeedsUpdate(_ menu: NSMenu) {
        menu.removeAllItems()
        let status = Daemon.call("status")
        menu.addItem(note(Daemon.statusLine(status)))
        if let busy = status?["busy"] as? [String], !busy.isEmpty {
            menu.addItem(note("Indexing: \(busy.joined(separator: ", "))"))
        }
        // A daemon older than /stats answers "not found": it has no "day", and the menu shows no stats.
        if status != nil, let stats = Daemon.call("stats"), stats["day"] != nil {
            menu.addItem(.separator())
            menu.addItem(note("Query stats (estimated savings)"))
            for (key, label) in [("day", "Last day"), ("week", "Last week"), ("month", "Last month")] {
                menu.addItem(note(Daemon.statsLine(label, stats[key] as? [String: Any])))
            }
        }
        menu.addItem(.separator())
        menu.addItem(action("Settings…", #selector(openSettings), key: ","))
        menu.addItem(.separator())
        menu.addItem(action("Quit pond.wiki Menu", #selector(quit), key: "q"))
    }

    @objc private func openSettings() {
        SettingsWindow.show()
    }

    @objc private func quit() {
        NSApp.terminate(nil)
    }

    private func note(_ title: String) -> NSMenuItem {
        let i = NSMenuItem(title: title, action: nil, keyEquivalent: "")
        i.isEnabled = false
        return i
    }

    private func action(_ title: String, _ selector: Selector, key: String = "") -> NSMenuItem {
        let i = NSMenuItem(title: title, action: selector, keyEquivalent: key)
        i.target = self
        return i
    }
}

MainActor.assumeIsolated {
    let app = NSApplication.shared
    let delegate = AppDelegate()
    app.delegate = delegate
    app.run()
}
