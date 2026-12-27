import Darwin
import Foundation
import UserNotifications

public struct NotificationDispatchResult: Sendable, Equatable {
    public let backend: String
    public let delivered: Bool
    public let error: String?

    public init(backend: String, delivered: Bool, error: String? = nil) {
        self.backend = backend
        self.delivered = delivered
        self.error = error
    }
}

public struct LocalNotificationSpoolItem: Codable, Sendable, Equatable {
    public let id: String
    public let title: String
    public let body: String
    public let createdAt: String

    enum CodingKeys: String, CodingKey {
        case id, title, body
        case createdAt = "created_at"
    }

    public init(id: String, title: String, body: String, createdAt: String = "") {
        self.id = id
        self.title = title
        self.body = body
        self.createdAt = createdAt
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let rawId = try c.decodeIfPresent(String.self, forKey: .id)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        self.id = rawId.isEmpty ? UUID().uuidString : rawId
        self.title = try c.decodeIfPresent(String.self, forKey: .title) ?? ""
        self.body = try c.decodeIfPresent(String.self, forKey: .body) ?? ""
        self.createdAt = try c.decodeIfPresent(String.self, forKey: .createdAt) ?? ""
    }
}

public enum LocalNotifier {
    /// Returns true ONLY when running inside a real macOS `.app` bundle with a bundle identifier.
    /// In unbundled CLI (`workbench-helper`) or `swift test` contexts, touching
    /// `UNUserNotificationCenter.current()` throws an uncatchable ObjC assertion.
    public static func isBundledAppContext() -> Bool {
        guard let bundleId = Bundle.main.bundleIdentifier, !bundleId.isEmpty else {
            return false
        }
        return Bundle.main.bundleURL.pathExtension == "app"
    }

    @discardableResult
    public static func send(
        title: String,
        body: String,
        identifier: String = UUID().uuidString,
        userInfo: [String: String] = [:],
        allowAppleScriptFallback: Bool = true
    ) async -> NotificationDispatchResult {
        await send(
            title: title,
            body: body,
            identifier: identifier,
            userInfo: userInfo,
            allowAppleScriptFallback: allowAppleScriptFallback,
            osascriptPath: "/usr/bin/osascript"
        )
    }

    internal static func send(
        title: String,
        body: String,
        identifier: String = UUID().uuidString,
        userInfo: [String: String] = [:],
        allowAppleScriptFallback: Bool = true,
        osascriptPath: String
    ) async -> NotificationDispatchResult {
        var errors: [String] = []

        if isBundledAppContext() {
            let (ok, err) = await sendViaUserNotificationCenter(
                title: title,
                body: body,
                identifier: identifier,
                userInfo: userInfo
            )
            if ok {
                return NotificationDispatchResult(backend: "un_user_notification_center", delivered: true, error: nil)
            }
            if let err, !err.isEmpty {
                errors.append("UNUserNotificationCenter: \(err)")
            } else {
                errors.append("UNUserNotificationCenter delivery failed")
            }
        } else {
            errors.append("UNUserNotificationCenter unavailable in unbundled context")
        }

        if allowAppleScriptFallback {
            let (ok, err) = await sendViaAppleScript(title: title, body: body, executablePath: osascriptPath)
            if ok {
                return NotificationDispatchResult(backend: "osascript", delivered: true, error: nil)
            }
            if let err, !err.isEmpty {
                errors.append("osascript: \(err)")
            } else {
                errors.append("osascript delivery failed")
            }
        } else {
            errors.append("AppleScript fallback disabled")
        }

        let notice = "[workbench-notify] \(title): \(body)\n"
        if let data = notice.data(using: .utf8) {
            FileHandle.standardError.write(data)
        }
        let combinedError = errors.joined(separator: "; ")
        return NotificationDispatchResult(
            backend: "none",
            delivered: false,
            error: combinedError.isEmpty ? "Notification delivery failed" : combinedError
        )
    }

    public static func requestAuthorizationIfBundled() async {
        guard isBundledAppContext() else { return }
        let center = UNUserNotificationCenter.current()
        _ = try? await center.requestAuthorization(options: [.alert, .sound, .badge])
    }

    public static func spoolDirectoryURL(assistantHome: URL) -> URL {
        assistantHome
            .appendingPathComponent("run", isDirectory: true)
            .appendingPathComponent("local_notifications", isDirectory: true)
    }

    /// Defense-in-depth Markdown cleaner so macOS native notification banners always display crisp plain text.
    public static func stripMarkdownForBanner(title: String, body: String) -> (title: String, body: String) {
        let cleanTitle = cleanMarkdownText(title, singleLine: true, maxLength: 140)
        let cleanBody = cleanMarkdownText(body, singleLine: false, maxLength: 500)
        return (cleanTitle, cleanBody)
    }

    /// Atomically claims and removes `*.json` spool files sorted by filename from
    /// `$ASSISTANT_HOME/run/local_notifications/` so each notification is delivered at most once.
    public static func consumeSpoolItems(
        assistantHome: URL,
        limit: Int = 50,
        maxFileBytes: Int = 65_536
    ) -> [LocalNotificationSpoolItem] {
        let fm = FileManager.default
        let spoolDir = spoolDirectoryURL(assistantHome: assistantHome)
        guard fm.fileExists(atPath: spoolDir.path) else { return [] }

        let resolvedDir = spoolDir.resolvingSymlinksInPath().standardizedFileURL.path
        let dirPrefix = resolvedDir.hasSuffix("/") ? resolvedDir : resolvedDir + "/"
        guard let entries = try? fm.contentsOfDirectory(
            at: spoolDir,
            includingPropertiesForKeys: [.isRegularFileKey, .isSymbolicLinkKey, .fileSizeKey],
            options: [.skipsHiddenFiles]
        ) else {
            return []
        }

        let sortedJSONs = entries
            .filter { url in
                let name = url.lastPathComponent
                return url.pathExtension.lowercased() == "json"
                    && !name.hasPrefix(".")
                    && !name.contains(".tmp.")
            }
            .sorted { $0.lastPathComponent < $1.lastPathComponent }

        let safeLimit = max(1, limit)
        let safeMaxBytes = max(1024, maxFileBytes)
        var consumed: [LocalNotificationSpoolItem] = []

        for entry in sortedJSONs {
            if consumed.count >= safeLimit { break }
            guard let vals = try? entry.resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey, .fileSizeKey]),
                  vals.isRegularFile == true,
                  vals.isSymbolicLink != true else {
                continue
            }
            let resolvedEntry = entry.resolvingSymlinksInPath().standardizedFileURL.path
            guard resolvedEntry.hasPrefix(dirPrefix) else { continue }

            // Atomically claim via POSIX rename so concurrent watchers/polls never double-deliver.
            let claimedURL = spoolDir.appendingPathComponent(".claimed.\(UUID().uuidString).json", isDirectory: false)
            guard Darwin.rename(entry.path, claimedURL.path) == 0 else {
                continue
            }
            defer { try? fm.removeItem(at: claimedURL) }

            guard let handle = try? FileHandle(forReadingFrom: claimedURL),
                  let data = try? handle.read(upToCount: safeMaxBytes + 1) else {
                continue
            }
            try? handle.close()
            guard data.count <= safeMaxBytes,
                  let decoded = try? JSONDecoder().decode(LocalNotificationSpoolItem.self, from: data) else {
                continue
            }
            let cleaned = stripMarkdownForBanner(title: decoded.title, body: decoded.body)
            guard !cleaned.title.isEmpty || !cleaned.body.isEmpty else { continue }
            consumed.append(
                LocalNotificationSpoolItem(
                    id: decoded.id,
                    title: cleaned.title.isEmpty ? "AI助理" : cleaned.title,
                    body: cleaned.body,
                    createdAt: decoded.createdAt
                )
            )
        }
        return consumed
    }

    private static let markdownLinkRegex: NSRegularExpression? = try? NSRegularExpression(pattern: #"\[([^\]]+)\]\(([^)\s]+)\)"#)
    private static let markdownInlineRegexes: [NSRegularExpression] = [
        #"\*\*([^\*\n]+)\*\*"#,
        #"__([^_\n]+)__"#,
        #"(?<![\w])\*([^\*\n]+)\*(?![\w])"#,
        #"(?<![\w])_([^_\n]+)_(?![\w])"#,
        #"~~([^~\n]+)~~"#,
        #"`([^`\n]+)`"#
    ].compactMap { try? NSRegularExpression(pattern: $0) }

    private static func cleanMarkdownText(_ input: String, singleLine: Bool, maxLength: Int) -> String {
        var text = input
            .replacingOccurrences(of: "\0", with: "")
            .replacingOccurrences(of: "\r\n", with: "\n")
            .replacingOccurrences(of: "\r", with: "\n")

        // Replace Markdown links [label](url) -> label
        if let linkRegex = markdownLinkRegex {
            let range = NSRange(text.startIndex..<text.endIndex, in: text)
            text = linkRegex.stringByReplacingMatches(in: text, options: [], range: range, withTemplate: "$1")
        }
        // Strip fenced code delimiters
        text = text.replacingOccurrences(of: "```", with: "")
        // Strip bold/italic/strikethrough/inline-code wrappers without breaking snake_case identifiers
        for regex in markdownInlineRegexes {
            let range = NSRange(text.startIndex..<text.endIndex, in: text)
            text = regex.stringByReplacingMatches(in: text, options: [], range: range, withTemplate: "$1")
        }

        // Clean line-leading Markdown syntax (# headings, > quotes, - / * bullets, horizontal rules)
        var cleanedLines: [String] = []
        for rawLine in text.components(separatedBy: "\n") {
            var line = rawLine.trimmingCharacters(in: .whitespaces)
            if line.isEmpty { continue }
            if line == "---" || line == "***" || line == "___" { continue }
            while line.hasPrefix("#") {
                line.removeFirst()
            }
            line = line.trimmingCharacters(in: .whitespaces)
            if line.hasPrefix("> ") {
                line = String(line.dropFirst(2)).trimmingCharacters(in: .whitespaces)
            } else if line.hasPrefix("- ") || line.hasPrefix("* ") {
                line = "· " + String(line.dropFirst(2)).trimmingCharacters(in: .whitespaces)
            }
            if !line.isEmpty {
                cleanedLines.append(line)
            }
        }

        let joined = singleLine
            ? cleanedLines.joined(separator: " ")
            : cleanedLines.joined(separator: "\n")
        let trimmed = joined.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.count > maxLength {
            return String(trimmed.prefix(max(1, maxLength - 1))) + "…"
        }
        return trimmed
    }

    private static func sendViaUserNotificationCenter(
        title: String,
        body: String,
        identifier: String,
        userInfo: [String: String]
    ) async -> (Bool, String?) {
        let center = UNUserNotificationCenter.current()
        let settings = await center.notificationSettings()
        if settings.authorizationStatus == .notDetermined {
            do {
                let granted = try await center.requestAuthorization(options: [.alert, .sound, .badge])
                if !granted {
                    return (false, "authorization not granted")
                }
            } catch {
                return (false, error.localizedDescription)
            }
        } else if settings.authorizationStatus == .denied {
            return (false, "authorization denied")
        }

        let cleaned = stripMarkdownForBanner(title: title, body: body)
        let content = UNMutableNotificationContent()
        content.title = cleaned.title.isEmpty ? "AI助理" : cleaned.title
        content.body = cleaned.body
        content.sound = .default
        if !userInfo.isEmpty {
            content.userInfo = userInfo
        }

        let request = UNNotificationRequest(identifier: identifier, content: content, trigger: nil)
        do {
            try await center.add(request)
            return (true, nil)
        } catch {
            return (false, error.localizedDescription)
        }
    }

    internal static func sendViaAppleScript(
        title: String,
        body: String,
        executablePath: String = "/usr/bin/osascript",
        timeoutSec: TimeInterval = 10
    ) async -> (Bool, String?) {
        let safeTitle = title.replacingOccurrences(of: "\0", with: "")
        let safeBody = body.replacingOccurrences(of: "\0", with: "")

        // Pass title & body as argv items to prevent AppleScript string-interpolation injection.
        let arguments = [
            "-e", "on run argv",
            "-e", "display notification (item 1 of argv) with title (item 2 of argv)",
            "-e", "end run",
            "--",
            safeBody,
            safeTitle
        ]

        do {
            let result = try await CLIRunner.execute(
                executablePath: executablePath,
                arguments: arguments,
                assistantHome: ConfigStore.resolveAssistantHome(),
                timeoutSec: max(0.5, timeoutSec),
                maxOutputBytes: 64 * 1024
            )
            if result.exitCode == 0 {
                return (true, nil)
            }
            let errText = result.stderr.trimmingCharacters(in: .whitespacesAndNewlines)
            let detail = errText.isEmpty
                ? "exit status \(result.exitCode)"
                : "exit status \(result.exitCode): \(errText)"
            return (false, detail)
        } catch let err as CLIRunnerError {
            if case .timedOut = err {
                return (false, "timed out after \(Int(timeoutSec))s")
            }
            return (false, err.localizedDescription)
        } catch {
            return (false, error.localizedDescription)
        }
    }

    public static func escapeAppleScriptString(_ input: String) -> String {
        input
            .replacingOccurrences(of: "\\", with: "\\\\")
            .replacingOccurrences(of: "\"", with: "\\\"")
            .replacingOccurrences(of: "\n", with: " ")
            .replacingOccurrences(of: "\r", with: " ")
    }
}
