import Darwin
import Foundation

public enum CLIRunnerError: Error, LocalizedError, Sendable {
    case binaryNotFound(String)
    case nonZeroExit(Int32, String)
    case timedOut(String)
    case cancelled(String)
    case spawnFailed(Int32, String)
    case ioFailed(String)
    case invalidOutput(String)

    public var errorDescription: String? {
        switch self {
        case .binaryNotFound(let bin): return "CLI binary not found: \(bin)"
        case .nonZeroExit(let code, let err): return "Command exited with status \(code): \(err)"
        case .timedOut(let cmd): return "Command timed out: \(cmd)"
        case .cancelled(let cmd): return "Command cancelled: \(cmd)"
        case .spawnFailed(let code, let msg): return "Failed to spawn CLI process (errno \(code)): \(msg)"
        case .ioFailed(let msg): return "CLI I/O error: \(msg)"
        case .invalidOutput(let msg): return "Invalid CLI JSON output: \(msg)"
        }
    }
}

public struct CLIExecutionResult: Sendable, Equatable {
    public let exitCode: Int32
    public let stdout: String
    public let stderr: String
    public let truncated: Bool

    public init(exitCode: Int32, stdout: String, stderr: String, truncated: Bool = false) {
        self.exitCode = exitCode
        self.stdout = stdout
        self.stderr = stderr
        self.truncated = truncated
    }
}

public typealias CLIResult = CLIExecutionResult

private final class RunningProcessHandle: @unchecked Sendable {
    let pid: pid_t
    private let lock = NSLock()
    private var killed = false
    private var reaped = false

    init(pid: pid_t) {
        self.pid = pid
    }

    var isKilled: Bool {
        lock.lock()
        defer { lock.unlock() }
        return killed
    }

    @discardableResult
    func signalTerminate() -> Bool {
        lock.lock()
        defer { lock.unlock() }
        guard !reaped else { return false }
        killed = true
        _ = Darwin.kill(-pid, SIGTERM)
        return true
    }

    func signalKillIfNotReaped() {
        lock.lock()
        defer { lock.unlock() }
        guard !reaped else { return }
        _ = Darwin.kill(-pid, SIGKILL)
    }

    func markReaped() {
        lock.lock()
        reaped = true
        lock.unlock()
    }
}

private final class ActiveProcessRegistry: @unchecked Sendable {
    static let shared = ActiveProcessRegistry()

    private let lock = NSLock()
    private var byKey: [String: [ObjectIdentifier: RunningProcessHandle]] = [:]

    func register(_ handle: RunningProcessHandle, key: String) {
        lock.lock()
        var bucket = byKey[key] ?? [:]
        bucket[ObjectIdentifier(handle)] = handle
        byKey[key] = bucket
        lock.unlock()
    }

    func unregister(_ handle: RunningProcessHandle, key: String) {
        lock.lock()
        if var bucket = byKey[key] {
            bucket.removeValue(forKey: ObjectIdentifier(handle))
            if bucket.isEmpty {
                byKey.removeValue(forKey: key)
            } else {
                byKey[key] = bucket
            }
        }
        lock.unlock()
    }

    func terminateAll(forKey key: String) -> Bool {
        lock.lock()
        let handles = Array(byKey[key]?.values ?? Dictionary<ObjectIdentifier, RunningProcessHandle>().values)
        lock.unlock()

        var signaledAny = false
        for handle in handles {
            if handle.signalTerminate() {
                signaledAny = true
            }
        }
        return signaledAny
    }
}

public struct CLIRunner: Sendable {
    public static let requiredPathEntries: [String] = [
        "/opt/homebrew/bin",
        "/usr/local/bin",
        "/usr/bin",
        "/bin"
    ]
    public static let maxCapturedBytes: Int = 2 * 1024 * 1024
    public static let sigkillGraceSeconds: TimeInterval = 2.0
    public static let postExitPipeGraceSeconds: TimeInterval = 2.0

    public let assistantHome: URL
    public let binaryPath: String?

    public init(assistantHome: URL? = nil, binaryPath: String? = nil) {
        self.assistantHome = assistantHome ?? ConfigStore.resolveAssistantHome()
        self.binaryPath = binaryPath
    }

    public static func mergedChildPath(existing: String?) -> String {
        var entries: [String] = []
        if let existing, !existing.isEmpty {
            for part in existing.split(separator: ":") {
                let trimmed = String(part).trimmingCharacters(in: .whitespacesAndNewlines)
                if !trimmed.isEmpty && !entries.contains(trimmed) {
                    entries.append(trimmed)
                }
            }
        }
        for required in requiredPathEntries where !entries.contains(required) {
            entries.append(required)
        }
        return entries.joined(separator: ":")
    }

    public func resolveBinary(
        named name: String,
        configuredPath: String? = nil,
        envOverrideKey: String? = nil
    ) -> String? {
        let fm = FileManager.default
        var candidates: [String] = []

        if let configuredPath, !configuredPath.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            candidates.append((configuredPath as NSString).expandingTildeInPath)
        }
        if let envOverrideKey,
           let envBin = ProcessInfo.processInfo.environment[envOverrideKey],
           !envBin.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            candidates.append((envBin as NSString).expandingTildeInPath)
        }
        if let exeDir = Bundle.main.executableURL?.deletingLastPathComponent() {
            candidates.append(exeDir.appendingPathComponent(name).path)
        }
        candidates.append(
            URL(fileURLWithPath: Bundle.main.bundlePath, isDirectory: true)
                .appendingPathComponent("Contents/MacOS/\(name)", isDirectory: false).path
        )

        let mergedPath = Self.mergedChildPath(existing: ProcessInfo.processInfo.environment["PATH"])
        for dir in mergedPath.split(separator: ":") {
            candidates.append(URL(fileURLWithPath: String(dir), isDirectory: true).appendingPathComponent(name).path)
        }

        let userHome = fm.homeDirectoryForCurrentUser
        candidates.append(userHome.appendingPathComponent(".local/bin/\(name)").path)

        var seen: Set<String> = []
        for candidate in candidates {
            guard seen.insert(candidate).inserted else { continue }
            var isDir: ObjCBool = false
            if fm.fileExists(atPath: candidate, isDirectory: &isDir),
               !isDir.boolValue,
               fm.isExecutableFile(atPath: candidate) {
                return candidate
            }
        }
        return nil
    }

    public func resolveBinaryPath() -> String? {
        resolveBinary(named: "assistant-core", configuredPath: binaryPath, envOverrideKey: "ASSISTANT_CORE_BIN")
    }

    public func resolveHelperBinaryPath(configuredPath: String? = nil) -> String? {
        resolveBinary(named: "workbench-helper", configuredPath: configuredPath, envOverrideKey: "WORKBENCH_HELPER_BIN")
    }

    public func run(
        arguments: [String],
        timeoutSec: TimeInterval = 30,
        taskId: String? = nil,
        stdinData: Data? = nil
    ) async throws -> CLIExecutionResult {
        guard let bin = resolveBinaryPath() else {
            throw CLIRunnerError.binaryNotFound(binaryPath ?? "assistant-core")
        }
        return try await Self.execute(
            executablePath: bin,
            arguments: arguments,
            assistantHome: assistantHome,
            timeoutSec: timeoutSec,
            taskId: taskId,
            stdinData: stdinData
        )
    }

    /// Writes input to a 0o600 temporary file (cleaned up in defer) and passes `--file`,
    /// never exposing sensitive text in process argv (`ps`).
    public func redactTest(text: String) async throws -> RedactTestResponse {
        let tmpURL = FileManager.default.temporaryDirectory
            .appendingPathComponent("wb-redact-\(UUID().uuidString).txt", isDirectory: false)
        let tmpPath = tmpURL.path
        let fd = Darwin.open(tmpPath, O_WRONLY | O_CREAT | O_EXCL, 0o600)
        guard fd >= 0 else {
            throw CLIRunnerError.ioFailed("Failed to create 0600 temp file for redact-test (errno \(errno))")
        }
        defer { try? FileManager.default.removeItem(atPath: tmpPath) }

        let payload = Data(text.utf8)
        let writeOk = payload.withUnsafeBytes { raw -> Bool in
            guard let base = raw.baseAddress else { return true }
            var offset = 0
            while offset < raw.count {
                let n = Darwin.write(fd, base.advanced(by: offset), raw.count - offset)
                if n < 0 {
                    if errno == EINTR { continue }
                    return false
                }
                offset += n
            }
            return true
        }
        Darwin.close(fd)
        guard writeOk else {
            throw CLIRunnerError.ioFailed("Failed to write redact-test temp file (errno \(errno))")
        }

        let result = try await run(arguments: ["redact-test", "--file", tmpPath, "--json"], timeoutSec: 15)
        guard result.exitCode == 0 else {
            throw CLIRunnerError.nonZeroExit(result.exitCode, result.stderr)
        }
        guard let data = result.stdout.data(using: .utf8) else {
            throw CLIRunnerError.invalidOutput("non-UTF-8 stdout")
        }
        return try JSONDecoder().decode(RedactTestResponse.self, from: data)
    }

    public func invoiceUnlock(jobId: Int64, resolution: String, approvalCode: String? = nil) async throws -> CLIExecutionResult {
        var args = ["invoice", "unlock", "--job-id", String(jobId), "--resolution", resolution]
        if let approvalCode, !approvalCode.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            args.append("--approval-code=\(approvalCode)")
        }
        let result = try await run(arguments: args, timeoutSec: 20)
        guard result.exitCode == 0 else {
            throw CLIRunnerError.nonZeroExit(result.exitCode, result.stderr)
        }
        return result
    }

    public func updateItem(
        id: Int64,
        status: String? = nil,
        resolutionNote: String? = nil,
        snoozedUntil: String? = nil
    ) async throws -> CLIExecutionResult {
        var args = ["item-update", "--id", String(id)]
        if let status { args.append("--status=\(status)") }
        if let resolutionNote { args.append("--note=\(resolutionNote)") }
        if let snoozedUntil { args.append("--snooze-until=\(snoozedUntil)") }
        args.append("--json")
        return try await runMutationCommand(args: args, label: "item-update")
    }

    public func updatePromise(
        id: Int64,
        status: String? = nil,
        resolutionNote: String? = nil
    ) async throws -> CLIExecutionResult {
        var args = ["promise-update", "--id", String(id)]
        if let status { args.append("--status=\(status)") }
        if let resolutionNote { args.append("--note=\(resolutionNote)") }
        args.append("--json")
        return try await runMutationCommand(args: args, label: "promise-update")
    }

    public func updateRecurringIssue(
        id: Int64,
        rootCauseOrFix: String
    ) async throws -> CLIExecutionResult {
        let args = ["issue-update", "--id", String(id), "--fix=\(rootCauseOrFix)", "--json"]
        return try await runMutationCommand(args: args, label: "issue-update")
    }

    public func deleteRecurringIssue(id: Int64) async throws {
        let args = ["issue-delete", "--id", String(id), "--json"]
        let result = try await runMutationCommand(args: args, label: "issue-delete")
        let trimmed = result.stdout.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
              let data = trimmed.data(using: .utf8),
              let obj = (try? JSONDecoder().decode(JSONValue.self, from: data))?.objectValue else {
            throw CLIRunnerError.invalidOutput("Expected JSON object from issue-delete --json")
        }
        if let ok = obj["ok"]?.boolValue, !ok {
            throw CLIRunnerError.invalidOutput(obj["error"]?.stringValue ?? "issue-delete returned ok=false")
        }
        guard obj["deleted"]?.boolValue == true else {
            throw CLIRunnerError.invalidOutput(obj["error"]?.stringValue ?? "issue-delete --json did not confirm deleted=true")
        }
    }

    public func upsertPersonaRule(
        audienceBucket: String,
        category: String,
        ruleText: String,
        status: String,
        sourceNote: String = ""
    ) async throws -> CLIExecutionResult {
        let args = [
            "persona-rule-upsert",
            "--bucket=\(audienceBucket)",
            "--category=\(category)",
            "--text=\(ruleText)",
            "--status=\(status)",
            "--note=\(sourceNote)",
            "--json"
        ]
        return try await runMutationCommand(args: args, label: "persona-rule-upsert")
    }

    public func updatePersonaRule(
        id: Int64,
        status: String? = nil,
        ruleText: String? = nil
    ) async throws -> CLIExecutionResult {
        var args = ["persona-rule-update", "--id", String(id)]
        if let status { args.append("--status=\(status)") }
        if let ruleText { args.append("--text=\(ruleText)") }
        args.append("--json")
        return try await runMutationCommand(args: args, label: "persona-rule-update")
    }

    public func deletePersonaRule(id: Int64) async throws {
        let args = ["persona-rule-delete", "--id", String(id), "--json"]
        let result = try await runMutationCommand(args: args, label: "persona-rule-delete")
        let trimmed = result.stdout.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
              let data = trimmed.data(using: .utf8),
              let obj = (try? JSONDecoder().decode(JSONValue.self, from: data))?.objectValue else {
            throw CLIRunnerError.invalidOutput("Expected JSON object from persona-rule-delete --json")
        }
        if let ok = obj["ok"]?.boolValue, !ok {
            throw CLIRunnerError.invalidOutput(obj["error"]?.stringValue ?? "persona-rule-delete returned ok=false")
        }
        guard obj["deleted"]?.boolValue == true else {
            throw CLIRunnerError.invalidOutput(obj["error"]?.stringValue ?? "persona-rule-delete --json did not confirm deleted=true")
        }
    }

    public func deleteBehaviorEpisode(id: Int64) async throws {
        let args = ["persona-episode-delete", "--id", String(id), "--json"]
        let result = try await runMutationCommand(args: args, label: "persona-episode-delete")
        let trimmed = result.stdout.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
              let data = trimmed.data(using: .utf8),
              let obj = (try? JSONDecoder().decode(JSONValue.self, from: data))?.objectValue else {
            throw CLIRunnerError.invalidOutput("Expected JSON object from persona-episode-delete --json")
        }
        if let ok = obj["ok"]?.boolValue, !ok {
            throw CLIRunnerError.invalidOutput(obj["error"]?.stringValue ?? "persona-episode-delete returned ok=false")
        }
        guard obj["deleted"]?.boolValue == true else {
            throw CLIRunnerError.invalidOutput(obj["error"]?.stringValue ?? "persona-episode-delete --json did not confirm deleted=true")
        }
    }

    private func runMutationCommand(args: [String], label: String) async throws -> CLIExecutionResult {
        let result = try await run(arguments: args, timeoutSec: 15)
        guard result.exitCode == 0 else {
            throw CLIRunnerError.nonZeroExit(result.exitCode, result.stderr)
        }
        let trimmed = result.stdout.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmed.isEmpty,
           let data = trimmed.data(using: .utf8),
           let obj = (try? JSONDecoder().decode(JSONValue.self, from: data))?.objectValue,
           obj["ok"]?.boolValue == false {
            let err = obj["error"]?.stringValue ?? "\(label) returned ok=false"
            throw CLIRunnerError.invalidOutput(err)
        }
        return result
    }

    public func runTaskOnce(
        taskId: String,
        dryRun: Bool,
        forceDigest: Bool = false,
        timeoutSec: TimeInterval = 120
    ) async throws -> CLIExecutionResult {
        var args = ["run", "--task", taskId]
        if dryRun {
            args.append("--dry-run")
        }
        if forceDigest {
            args.append("--force-digest")
        }
        let result = try await run(arguments: args, timeoutSec: max(1, timeoutSec), taskId: taskId)
        guard result.exitCode == 0 else {
            throw CLIRunnerError.nonZeroExit(result.exitCode, result.stderr)
        }
        return result
    }

    /// Advances the task cursor to now without replaying downtime history.
    /// Aligned with live `pion/wb_cli/src/cli_commands.pion`: `assistant-core run --task <taskId> --from-now --json`.
    /// Fails closed unless exitCode == 0 AND decoded JSON `"status"` is `"ok"`.
    public func advanceFromNow(taskId: String) async throws -> CLIResult {
        let result = try await run(
            arguments: ["run", "--task", taskId, "--from-now", "--json"],
            timeoutSec: 20,
            taskId: taskId
        )
        guard result.exitCode == 0 else {
            throw CLIRunnerError.nonZeroExit(result.exitCode, result.stderr)
        }
        let trimmed = result.stdout.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
              let data = trimmed.data(using: .utf8),
              let decoded = try? JSONDecoder().decode(JSONValue.self, from: data),
              let obj = decoded.objectValue else {
            throw CLIRunnerError.invalidOutput("Expected JSON object from --from-now --json")
        }
        guard let status = obj["status"]?.stringValue else {
            throw CLIRunnerError.invalidOutput("Missing 'status' field in --from-now --json output")
        }
        guard status == "ok" else {
            let detail = obj["error_summary"]?.stringValue.flatMap { $0.isEmpty ? nil : $0 }
                ?? obj["summary"]?.stringValue.flatMap { $0.isEmpty ? nil : $0 }
                ?? "status=\(status)"
            throw CLIRunnerError.invalidOutput("advanceFromNow rejected status '\(status)': \(detail)")
        }
        return result
    }

    /// Tests LLM endpoint connectivity via `assistant-core llm-test --base-url ... --model ... --json`,
    /// which enforces Pion's PinningResolver + `.no_proxy()` to eliminate DNS-rebinding TOCTOU.
    /// When `explicitProbeKey` is `.some(keyOpt)`, passes `--api-key-stdin` and pipes the key strictly
    /// via stdin (never argv/env) so unsaved or cross-origin keys can be tested safely.
    public func testLlmConnectivity(
        baseUrl: String,
        model: String,
        allowInsecureLocalTest: Bool = false,
        timeoutSec: TimeInterval = 15,
        explicitProbeKey: String?? = nil
    ) async throws -> LlmConnectivityResult {
        var args = ["llm-test", "--base-url", baseUrl]
        let trimmedModel = model.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmedModel.isEmpty {
            args.append(contentsOf: ["--model", trimmedModel])
        }
        if allowInsecureLocalTest {
            args.append("--allow-insecure-local-test")
        }
        var stdinPayload: Data? = nil
        if let probeKeyOpt = explicitProbeKey {
            let trimmedKey = (probeKeyOpt ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmedKey.isEmpty {
                let validated = try KeychainStore.validateAPIKey(trimmedKey)
                args.append("--api-key-stdin")
                stdinPayload = Data((validated + "\n").utf8)
            } else {
                args.append("--api-key-stdin")
                stdinPayload = Data("\n".utf8)
            }
        }
        defer {
            if var payload = stdinPayload, !payload.isEmpty {
                payload.resetBytes(in: 0..<payload.count)
                stdinPayload = nil
            }
        }
        args.append("--json")

        let result = try await run(arguments: args, timeoutSec: max(1, timeoutSec), stdinData: stdinPayload)
        let trimmedOut = result.stdout.trimmingCharacters(in: .whitespacesAndNewlines)
        let parsedObj = trimmedOut.data(using: .utf8)
            .flatMap { try? JSONDecoder().decode(JSONValue.self, from: $0) }?
            .objectValue

        if result.exitCode != 0 {
            let stderrText = result.stderr.trimmingCharacters(in: .whitespacesAndNewlines)
            if stderrText.localizedCaseInsensitiveContains("unrecognized subcommand")
                || stderrText.localizedCaseInsensitiveContains("unknown subcommand")
                || stderrText.localizedCaseInsensitiveContains("unexpected argument 'llm-test'") {
                throw CLIRunnerError.nonZeroExit(result.exitCode, stderrText)
            }
            let detail = parsedObj?["error"]?.stringValue
                ?? parsedObj?["message"]?.stringValue
                ?? (stderrText.isEmpty ? "exit status \(result.exitCode)" : stderrText)
            if detail.localizedCaseInsensitiveContains("redirect") {
                let code = parsedObj?["status_code"]?.intValue.map(Int.init)
                    ?? Self.extractRedirectCode(from: detail)
                    ?? 302
                throw ConfigStoreError.redirectBlocked(code)
            }
            if detail.localizedCaseInsensitiveContains("ssrf")
                || detail.localizedCaseInsensitiveContains("blocked") {
                throw ConfigStoreError.ssrfBlocked(detail)
            }
            throw CLIRunnerError.nonZeroExit(result.exitCode, detail)
        }

        guard let obj = parsedObj else {
            throw CLIRunnerError.invalidOutput("Expected JSON object from llm-test --json")
        }

        let reachable = obj["reachable"]?.boolValue ?? (obj["ok"]?.boolValue == true)
        if !reachable {
            let detail = obj["error"]?.stringValue ?? obj["message"]?.stringValue ?? "llm-test reported unreachable"
            if detail.localizedCaseInsensitiveContains("redirect") {
                let code = obj["status_code"]?.intValue.map(Int.init) ?? 302
                throw ConfigStoreError.redirectBlocked(code)
            }
            if detail.localizedCaseInsensitiveContains("ssrf")
                || detail.localizedCaseInsensitiveContains("blocked") {
                throw ConfigStoreError.ssrfBlocked(detail)
            }
            throw ConfigStoreError.ioFailed(detail)
        }

        let statusCode: Int
        if let code = obj["status_code"]?.intValue ?? obj["http_status"]?.intValue ?? obj["status"]?.intValue {
            statusCode = Int(code)
        } else if obj["ok"]?.boolValue == true {
            statusCode = 200
        } else {
            throw CLIRunnerError.invalidOutput("Missing status_code/ok in llm-test --json output")
        }

        if (300...399).contains(statusCode) {
            throw ConfigStoreError.redirectBlocked(statusCode)
        }
        let resolved = (obj["resolved_addresses"]?.arrayValue ?? obj["resolved_ips"]?.arrayValue ?? [])
            .compactMap(\.stringValue)
        let models = (obj["models"]?.arrayValue ?? [])
            .compactMap(\.stringValue)
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty }
        let message = obj["message"]?.stringValue.flatMap { $0.isEmpty ? nil : $0 }
            ?? obj["detail"]?.stringValue.flatMap { $0.isEmpty ? nil : $0 }
            ?? "连通性响应 HTTP \(statusCode)"
        return LlmConnectivityResult(statusCode: statusCode, resolvedAddresses: resolved, message: message, models: models)
    }

    /// Terminates any locally spawned `CLIRunner` child process groups tracked for `taskId`.
    @discardableResult
    public func killTask(taskId: String) -> Bool {
        ActiveProcessRegistry.shared.terminateAll(
            forKey: Self.registryKey(assistantHome: assistantHome, taskId: taskId)
        )
    }

    /// Single-owner Feishu operations delegated exclusively to `assistant-core` (F4, F16).
    private func requireAssistantCoreBin() throws -> String {
        guard let bin = resolveBinaryPath() else {
            throw CLIRunnerError.binaryNotFound(binaryPath ?? "assistant-core")
        }
        return bin
    }

    /// Validates a Feishu OAuth verification URI against an explicit HTTPS host allowlist with zero userinfo (B-F2).
    public static func trustedFeishuAuthURL(from raw: String) -> URL? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
              let comps = URLComponents(string: trimmed),
              comps.scheme?.lowercased() == "https",
              comps.user == nil,
              comps.password == nil,
              let host = comps.host?.lowercased(),
              host == "accounts.feishu.cn" || host == "accounts.larksuite.com" else {
            return nil
        }
        return comps.url
    }

    public func fetchFeishuChats(
        asIdentity: String = "user",
        expectedTransportMode: FeishuTransportMode? = nil,
        timeoutSec: TimeInterval = 45
    ) async throws -> [FeishuChatListEntry] {
        let bin = try requireAssistantCoreBin()
        let result = try await Self.execute(
            executablePath: bin,
            arguments: ["--home", assistantHome.path, "feishu-chats", "--as", asIdentity, "--json"],
            assistantHome: assistantHome,
            timeoutSec: timeoutSec,
            maxOutputBytes: 4 * 1024 * 1024
        )
        guard result.exitCode == 0 else {
            let err = result.stderr.trimmingCharacters(in: .whitespacesAndNewlines)
            throw CLIRunnerError.nonZeroExit(result.exitCode, err.isEmpty ? "feishu-chats exited \(result.exitCode)" : err)
        }
        struct Wrapper: Codable {
            let ok: Bool?
            let transportMode: String?
            let chats: [FeishuChatListEntry]?
            enum CodingKeys: String, CodingKey {
                case ok
                case transportMode = "transport_mode"
                case chats
            }
        }
        guard let data = result.stdout.data(using: .utf8) else {
            throw CLIRunnerError.invalidOutput("feishu-chats stdout is not UTF-8")
        }
        let decoded = try JSONDecoder().decode(Wrapper.self, from: data)
        // B-F4: Require explicit ok == true and matching transport_mode before accepting chat list.
        guard decoded.ok == true else {
            throw CLIRunnerError.invalidOutput("feishu-chats returned ok != true")
        }
        if let expected = expectedTransportMode,
           let actual = decoded.transportMode,
           !actual.isEmpty,
           actual != expected.rawValue {
            throw CLIRunnerError.invalidOutput("feishu-chats transport_mode mismatch (expected \(expected.rawValue), got \(actual))")
        }
        return decoded.chats ?? []
    }

    public func fetchFeishuAuthStatus(timeoutSec: TimeInterval = 15) async throws -> FeishuAuthStatusResponse {
        let bin = try requireAssistantCoreBin()
        let result = try await Self.execute(
            executablePath: bin,
            arguments: ["--home", assistantHome.path, "feishu-auth", "--status", "--json"],
            assistantHome: assistantHome,
            timeoutSec: timeoutSec
        )
        guard result.exitCode == 0 else {
            let err = result.stderr.trimmingCharacters(in: .whitespacesAndNewlines)
            throw CLIRunnerError.nonZeroExit(result.exitCode, err.isEmpty ? "feishu-auth --status exited \(result.exitCode)" : err)
        }
        guard let data = result.stdout.data(using: .utf8) else {
            throw CLIRunnerError.invalidOutput("feishu-auth --status stdout is not UTF-8")
        }
        return try JSONDecoder().decode(FeishuAuthStatusResponse.self, from: data)
    }

    /// Pipes App Secret strictly over stdin to `assistant-core feishu-auth --set-secret-stdin` (F4 / B-F1: single Keychain owner).
    public func setFeishuAppSecret(_ secret: String, timeoutSec: TimeInterval = 15) async throws {
        let trimmed = secret.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            throw CLIRunnerError.invalidOutput("App Secret 不能为空")
        }
        // B-F1: Reject secrets exceeding assistant-core's 4096-byte stdin cap before spawning.
        guard trimmed.utf8.count <= 4096 else {
            throw CLIRunnerError.invalidOutput("App Secret 超过 4096 字节上限")
        }
        let bin = try requireAssistantCoreBin()
        var payload = Data((trimmed + "\n").utf8)
        defer {
            payload.resetBytes(in: 0..<payload.count)
        }
        let result = try await Self.execute(
            executablePath: bin,
            arguments: ["--home", assistantHome.path, "feishu-auth", "--set-secret-stdin", "--json"],
            assistantHome: assistantHome,
            timeoutSec: timeoutSec,
            stdinData: payload
        )
        guard result.exitCode == 0 else {
            let err = result.stderr.trimmingCharacters(in: .whitespacesAndNewlines)
            throw CLIRunnerError.nonZeroExit(result.exitCode, err.isEmpty ? "feishu-auth --set-secret-stdin exited \(result.exitCode)" : err)
        }
    }

    public func logoutFeishuAuth(timeoutSec: TimeInterval = 15) async throws {
        let bin = try requireAssistantCoreBin()
        let result = try await Self.execute(
            executablePath: bin,
            arguments: ["--home", assistantHome.path, "feishu-auth", "--logout", "--json"],
            assistantHome: assistantHome,
            timeoutSec: timeoutSec
        )
        guard result.exitCode == 0 else {
            let err = result.stderr.trimmingCharacters(in: .whitespacesAndNewlines)
            throw CLIRunnerError.nonZeroExit(result.exitCode, err.isEmpty ? "feishu-auth --logout exited \(result.exitCode)" : err)
        }
    }

    public func startFeishuDeviceAuthNoWait(timeoutSec: TimeInterval = 20) async throws -> FeishuDeviceAuthStartResponse {
        let bin = try requireAssistantCoreBin()
        let result = try await Self.execute(
            executablePath: bin,
            arguments: ["--home", assistantHome.path, "feishu-auth", "--no-wait", "--json"],
            assistantHome: assistantHome,
            timeoutSec: timeoutSec
        )
        guard result.exitCode == 0 else {
            let err = result.stderr.trimmingCharacters(in: .whitespacesAndNewlines)
            throw CLIRunnerError.nonZeroExit(result.exitCode, err.isEmpty ? "feishu-auth --no-wait exited \(result.exitCode)" : err)
        }
        guard let data = result.stdout.data(using: .utf8) else {
            throw CLIRunnerError.invalidOutput("feishu-auth --no-wait stdout is not UTF-8")
        }
        return try JSONDecoder().decode(FeishuDeviceAuthStartResponse.self, from: data)
    }

    public func resumeFeishuDeviceAuth(timeoutSec: TimeInterval = 260) async throws {
        let bin = try requireAssistantCoreBin()
        let result = try await Self.execute(
            executablePath: bin,
            arguments: ["--home", assistantHome.path, "feishu-auth", "--resume", "--json"],
            assistantHome: assistantHome,
            timeoutSec: timeoutSec
        )
        guard result.exitCode == 0 else {
            let err = result.stderr.trimmingCharacters(in: .whitespacesAndNewlines)
            throw CLIRunnerError.nonZeroExit(result.exitCode, err.isEmpty ? "feishu-auth --resume exited \(result.exitCode)" : err)
        }
    }

    public static func execute(
        executablePath: String,
        arguments: [String],
        assistantHome: URL,
        timeoutSec: TimeInterval = 30,
        taskId: String? = nil,
        maxOutputBytes: Int = maxCapturedBytes,
        stdinData: Data? = nil
    ) async throws -> CLIExecutionResult {
        let envKeys = ["PATH", "HOME", "LANG", "LC_ALL", "USER", "TMPDIR", KeychainStore.accessGroupEnvKey]
        var cleanEnv: [String: String] = [:]
        let parentEnv = ProcessInfo.processInfo.environment
        for key in envKeys {
            if let v = parentEnv[key] {
                cleanEnv[key] = v
            }
        }
        cleanEnv["PATH"] = mergedChildPath(existing: cleanEnv["PATH"])
        cleanEnv["ASSISTANT_HOME"] = assistantHome.path

        let spawnBox = SpawnHandleBox()
        let cmdSummary = Self.redactedCommandSummary(executablePath: executablePath, arguments: arguments)

        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                DispatchQueue.global(qos: .userInitiated).async {
                    do {
                        let result = try runPosixSpawnBlocking(
                            executablePath: executablePath,
                            arguments: arguments,
                            environment: cleanEnv,
                            assistantHome: assistantHome,
                            timeoutSec: timeoutSec,
                            taskId: taskId,
                            maxOutputBytes: max(1024, maxOutputBytes),
                            stdinData: stdinData,
                            handleBox: spawnBox,
                            cmdSummary: cmdSummary
                        )
                        continuation.resume(returning: result)
                    } catch {
                        continuation.resume(throwing: error)
                    }
                }
            }
        } onCancel: {
            spawnBox.cancel()
        }
    }

    private static func redactedCommandSummary(executablePath: String, arguments: [String]) -> String {
        let bin = URL(fileURLWithPath: executablePath).lastPathComponent
        var parts = [bin]
        var skipNextValue = false
        for arg in arguments {
            if skipNextValue {
                skipNextValue = false
                continue
            }
            if arg.hasPrefix("--") {
                if let eq = arg.firstIndex(of: "=") {
                    parts.append(String(arg[..<eq]))
                } else {
                    parts.append(arg)
                    if arg != "--json" && arg != "--force" && arg != "--force-digest" && arg != "--dry-run" && arg != "--allow-insecure-local-test" && arg != "--page-all" {
                        skipNextValue = true
                    }
                }
            } else if arg.hasPrefix("-") {
                parts.append(arg)
            } else if parts.count == 1 || (parts.count == 2 && !parts[1].hasPrefix("-")) {
                parts.append(arg)
            }
        }
        return parts.joined(separator: " ")
    }

    // MARK: - Private posix_spawn Process-Group Execution

    private final class SpawnHandleBox: @unchecked Sendable {
        private let lock = NSLock()
        private var handle: RunningProcessHandle?
        private var cancelledBeforeStart = false

        func attach(_ handle: RunningProcessHandle) -> Bool {
            lock.lock()
            self.handle = handle
            let wasCancelled = cancelledBeforeStart
            lock.unlock()
            if wasCancelled {
                handle.signalTerminate()
            }
            return wasCancelled
        }

        func cancel() {
            lock.lock()
            cancelledBeforeStart = true
            let current = handle
            lock.unlock()
            current?.signalTerminate()
        }

        var isCancelled: Bool {
            lock.lock()
            defer { lock.unlock() }
            return cancelledBeforeStart
        }
    }

    private static func registryKey(assistantHome: URL, taskId: String) -> String {
        "\(assistantHome.standardizedFileURL.path)::\(taskId)"
    }

    private static func runPosixSpawnBlocking(
        executablePath: String,
        arguments: [String],
        environment: [String: String],
        assistantHome: URL,
        timeoutSec: TimeInterval,
        taskId: String?,
        maxOutputBytes: Int,
        stdinData: Data?,
        handleBox: SpawnHandleBox,
        cmdSummary: String
    ) throws -> CLIExecutionResult {
        if handleBox.isCancelled {
            throw CLIRunnerError.cancelled(cmdSummary)
        }

        var inFds: [Int32] = [-1, -1]
        if stdinData != nil {
            guard Darwin.pipe(&inFds) == 0 else {
                throw CLIRunnerError.spawnFailed(errno, "stdin pipe failed")
            }
            _ = Darwin.fcntl(inFds[0], F_SETFD, FD_CLOEXEC)
            _ = Darwin.fcntl(inFds[1], F_SETFD, FD_CLOEXEC)
        }

        var outFds: [Int32] = [-1, -1]
        var errFds: [Int32] = [-1, -1]
        guard Darwin.pipe(&outFds) == 0 else {
            if inFds[0] >= 0 { Darwin.close(inFds[0]); Darwin.close(inFds[1]) }
            throw CLIRunnerError.spawnFailed(errno, "stdout pipe failed")
        }
        guard Darwin.pipe(&errFds) == 0 else {
            if inFds[0] >= 0 { Darwin.close(inFds[0]); Darwin.close(inFds[1]) }
            Darwin.close(outFds[0]); Darwin.close(outFds[1])
            throw CLIRunnerError.spawnFailed(errno, "stderr pipe failed")
        }

        _ = Darwin.fcntl(outFds[0], F_SETFD, FD_CLOEXEC)
        _ = Darwin.fcntl(outFds[1], F_SETFD, FD_CLOEXEC)
        _ = Darwin.fcntl(errFds[0], F_SETFD, FD_CLOEXEC)
        _ = Darwin.fcntl(errFds[1], F_SETFD, FD_CLOEXEC)

        var fileActions: posix_spawn_file_actions_t?
        posix_spawn_file_actions_init(&fileActions)
        defer { posix_spawn_file_actions_destroy(&fileActions) }
        let faInRc: Int32
        if inFds[0] >= 0 {
            faInRc = posix_spawn_file_actions_adddup2(&fileActions, inFds[0], STDIN_FILENO)
        } else {
            faInRc = posix_spawn_file_actions_addopen(&fileActions, STDIN_FILENO, "/dev/null", O_RDONLY, 0)
        }
        let faOutRc = posix_spawn_file_actions_adddup2(&fileActions, outFds[1], STDOUT_FILENO)
        let faErrRc = posix_spawn_file_actions_adddup2(&fileActions, errFds[1], STDERR_FILENO)
        if faInRc != 0 || faOutRc != 0 || faErrRc != 0 {
            let rc = faInRc != 0 ? faInRc : (faOutRc != 0 ? faOutRc : faErrRc)
            if inFds[0] >= 0 { Darwin.close(inFds[0]); Darwin.close(inFds[1]) }
            Darwin.close(outFds[0]); Darwin.close(outFds[1])
            Darwin.close(errFds[0]); Darwin.close(errFds[1])
            throw CLIRunnerError.spawnFailed(rc, "posix_spawn_file_actions failed")
        }

        var spawnAttr: posix_spawnattr_t?
        posix_spawnattr_init(&spawnAttr)
        defer { posix_spawnattr_destroy(&spawnAttr) }
        // Place child in its own process group (pgid = pid) and close all non-explicit FDs.
        let flags = Int16(POSIX_SPAWN_SETPGROUP | POSIX_SPAWN_CLOEXEC_DEFAULT)
        posix_spawnattr_setflags(&spawnAttr, flags)
        posix_spawnattr_setpgroup(&spawnAttr, 0)

        let argvStrings = [executablePath] + arguments
        let envStrings = environment.map { "\($0.key)=\($0.value)" }
        var argv: [UnsafeMutablePointer<CChar>?] = argvStrings.map { strdup($0) } + [nil]
        var envp: [UnsafeMutablePointer<CChar>?] = envStrings.map { strdup($0) } + [nil]
        defer {
            for ptr in argv { if let ptr { free(ptr) } }
            for ptr in envp { if let ptr { free(ptr) } }
        }

        var pid: pid_t = 0
        let spawnRc = executablePath.withCString { execC in
            Darwin.posix_spawn(&pid, execC, &fileActions, &spawnAttr, &argv, &envp)
        }

        // Close child-side ends in parent immediately.
        if inFds[0] >= 0 { Darwin.close(inFds[0]) }
        Darwin.close(outFds[1])
        Darwin.close(errFds[1])

        guard spawnRc == 0, pid > 0 else {
            if inFds[1] >= 0 { Darwin.close(inFds[1]) }
            Darwin.close(outFds[0])
            Darwin.close(errFds[0])
            throw CLIRunnerError.spawnFailed(spawnRc, String(cString: strerror(spawnRc)))
        }

        if let stdinBytes = stdinData, inFds[1] >= 0 {
            let writeFd = inFds[1]
            // B-F1: Suppress SIGPIPE on write end so an early-exiting child (EPIPE) NEVER terminates the app.
            _ = Darwin.fcntl(writeFd, F_SETNOSIGPIPE, 1)
            DispatchQueue.global(qos: .userInitiated).async {
                var sigpipeSet = sigset_t()
                var oldSet = sigset_t()
                sigemptyset(&sigpipeSet)
                sigaddset(&sigpipeSet, SIGPIPE)
                _ = pthread_sigmask(SIG_BLOCK, &sigpipeSet, &oldSet)
                var copy = stdinBytes
                defer {
                    copy.resetBytes(in: 0..<copy.count)
                    Darwin.close(writeFd)
                    _ = pthread_sigmask(SIG_SETMASK, &oldSet, nil)
                }
                copy.withUnsafeBytes { raw in
                    guard let base = raw.baseAddress else { return }
                    var off = 0
                    while off < raw.count {
                        let n = Darwin.write(writeFd, base.advanced(by: off), raw.count - off)
                        if n < 0 {
                            if errno == EINTR { continue }
                            // EPIPE or other write failure: child closed stdin early; exit cleanly.
                            break
                        }
                        if n == 0 { break }
                        off += n
                    }
                }
            }
        }

        let handle = RunningProcessHandle(pid: pid)
        let regKey = taskId.map { registryKey(assistantHome: assistantHome, taskId: $0) }
        if let regKey {
            ActiveProcessRegistry.shared.register(handle, key: regKey)
        }
        defer {
            handle.markReaped()
            if let regKey {
                ActiveProcessRegistry.shared.unregister(handle, key: regKey)
            }
        }

        let wasPreCancelled = handleBox.attach(handle)

        // Drain stdout & stderr concurrently with a hard byte cap to avoid pipe deadlock or OOM.
        let ioGroup = DispatchGroup()
        let outCapture = StreamCapture()
        let errCapture = StreamCapture()

        ioGroup.enter()
        DispatchQueue.global(qos: .utility).async {
            readCappedAndClose(fd: outFds[0], maxBytes: maxOutputBytes, into: outCapture)
            ioGroup.leave()
        }

        ioGroup.enter()
        DispatchQueue.global(qos: .utility).async {
            readCappedAndClose(fd: errFds[0], maxBytes: maxOutputBytes, into: errCapture)
            ioGroup.leave()
        }

        var status: Int32 = 0
        var timedOut = false
        var cancelled = wasPreCancelled
        var termSentAt: Date? = wasPreCancelled ? Date() : nil
        let deadline = Date().addingTimeInterval(max(0.05, timeoutSec))

        while true {
            let w = Darwin.waitpid(pid, &status, WNOHANG)
            if w == pid || (w < 0 && errno == ECHILD) {
                // Mark reaped immediately upon waitpid completion so neither killTask nor
                // post-exit cleanup can ever signal(-pid) a recycled OS PID.
                handle.markReaped()
                break
            }

            let now = Date()
            if termSentAt == nil {
                if handle.isKilled {
                    cancelled = true
                    termSentAt = now
                } else if now >= deadline {
                    timedOut = true
                    _ = handle.signalTerminate()
                    termSentAt = now
                }
            } else if let sent = termSentAt, now.timeIntervalSince(sent) >= sigkillGraceSeconds {
                handle.signalKillIfNotReaped()
                _ = waitpidBlocking(pid, status: &status)
                handle.markReaped()
                break
            }

            Thread.sleep(forTimeInterval: 0.025)
        }

        // Bound post-exit pipe drain to a short grace window (2.0s) so a detached grandchild
        // keeping stdout/stderr open cannot block the caller for minutes.
        if ioGroup.wait(timeout: .now() + Self.postExitPipeGraceSeconds) == .timedOut {
            handle.signalKillIfNotReaped()
            outCapture.requestStop()
            errCapture.requestStop()
            _ = ioGroup.wait(timeout: .now() + 0.5)
        }

        if timedOut {
            throw CLIRunnerError.timedOut(cmdSummary)
        }
        if cancelled || handle.isKilled {
            throw CLIRunnerError.cancelled(cmdSummary)
        }

        let exitCode = decodeExitCode(status)
        let (outData, outTrunc) = outCapture.load()
        let (errData, errTrunc) = errCapture.load()
        let stdout = String(decoding: outData, as: UTF8.self)
        let stderr = String(decoding: errData, as: UTF8.self)
        return CLIExecutionResult(exitCode: exitCode, stdout: stdout, stderr: stderr, truncated: outTrunc || errTrunc)
    }

    private final class StreamCapture: @unchecked Sendable {
        private let lock = NSLock()
        private var data = Data()
        private var truncated = false
        private var stopRequested = false

        func append(_ chunk: ArraySlice<UInt8>, maxBytes: Int) {
            lock.lock()
            defer { lock.unlock() }
            if data.count < maxBytes {
                let allowed = min(chunk.count, maxBytes - data.count)
                data.append(contentsOf: chunk.prefix(allowed))
                if allowed < chunk.count {
                    truncated = true
                }
            } else {
                truncated = true
            }
        }

        func requestStop() {
            lock.lock()
            stopRequested = true
            lock.unlock()
        }

        var isStopRequested: Bool {
            lock.lock()
            defer { lock.unlock() }
            return stopRequested
        }

        func load() -> (Data, Bool) {
            lock.lock()
            defer { lock.unlock() }
            return (data, truncated)
        }
    }

    private static func readCappedAndClose(fd: Int32, maxBytes: Int, into capture: StreamCapture) {
        defer { Darwin.close(fd) }
        var buf = [UInt8](repeating: 0, count: 16_384)

        while !capture.isStopRequested {
            var pfd = pollfd(fd: fd, events: Int16(POLLIN), revents: 0)
            let prc = Darwin.poll(&pfd, 1, 100)
            if prc < 0 {
                if errno == EINTR { continue }
                break
            }
            if prc == 0 {
                continue
            }
            if (pfd.revents & Int16(POLLNVAL)) != 0 {
                break
            }
            let n = buf.withUnsafeMutableBytes { raw -> Int in
                Darwin.read(fd, raw.baseAddress, raw.count)
            }
            if n < 0 {
                if errno == EINTR { continue }
                break
            }
            if n == 0 {
                break
            }
            capture.append(buf[0..<n], maxBytes: maxBytes)
        }
    }

    private static func waitpidBlocking(_ pid: pid_t, status: inout Int32) -> pid_t {
        while true {
            let rc = Darwin.waitpid(pid, &status, 0)
            if rc < 0 && errno == EINTR { continue }
            return rc
        }
    }

    private static func extractRedirectCode(from text: String) -> Int? {
        for token in text.split(whereSeparator: { !$0.isNumber }) {
            if token.count == 3, let code = Int(token), (300...399).contains(code) {
                return code
            }
        }
        return nil
    }

    private static func decodeExitCode(_ status: Int32) -> Int32 {
        let low7 = status & 0x7f
        if low7 == 0 {
            return (status >> 8) & 0xff
        }
        return 128 + low7
    }
}
