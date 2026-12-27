import CryptoKit
import Darwin
import Foundation

@_silgen_name("flock")
private func bsdFlock(_ fd: Int32, _ operation: Int32) -> Int32

public enum ConfigStoreError: Error, LocalizedError, Sendable, Equatable {
    case invalidSchemaVersion(UInt32)
    case redactOutboundMustBeTrue
    case invalidNotifyWindow(String)
    case invalidFloodThreshold(String)
    case invalidMaxConcurrentTasks(UInt32)
    case emptyDefaultModel
    case invalidLlmTimeout(UInt64)
    case invalidLlmWindowConfig(String)
    case invalidLlmBaseUrl(String)
    case invalidTaskConfig(String)
    case invalidWechatMcpUrl(String)
    case invalidInvoiceLedgerFilename(String)
    case invalidInvoiceRootDir(String)
    case invalidInvoiceOptions(String)
    case invalidDevConfig(String)
    case invalidPersonaConfig(String)
    case invalidVoiceConfig(String)
    case invalidFeishuConfig(String)
    case ssrfBlocked(String)
    case redirectBlocked(Int)
    case invalidSnapshotName(String)
    case fileNotFound(String)
    case ioFailed(String)

    public var errorDescription: String? {
        switch self {
        case .invalidSchemaVersion(let v):
            return "Unsupported schema_version: \(v) (expected 1)"
        case .redactOutboundMustBeTrue:
            return "global.redact_outbound MUST remain true"
        case .invalidNotifyWindow(let w):
            return "Invalid notify_window '\(w)' (expected HH:MM-HH:MM with distinct start/end)"
        case .invalidFloodThreshold(let msg):
            return "Invalid flood threshold: \(msg)"
        case .invalidMaxConcurrentTasks(let n):
            return "max_concurrent_tasks must be 1..4 (got \(n))"
        case .emptyDefaultModel:
            return "llm.default_model must not be empty"
        case .invalidLlmTimeout(let sec):
            return "llm.timeout_sec must be > 0 (got \(sec))"
        case .invalidLlmWindowConfig(let msg):
            return "Invalid LLM context/window config: \(msg)"
        case .invalidLlmBaseUrl(let u):
            return "Invalid llm.base_url '\(u)': must be public https:// (or loopback when allow_insecure_local_test is true)"
        case .invalidTaskConfig(let msg):
            return "Invalid task config: \(msg)"
        case .invalidWechatMcpUrl(let u):
            return "Invalid channels.wechat.mcp_url '\(u)': must be loopback http(s)://127.0.0.1|localhost|[::1]"
        case .invalidInvoiceLedgerFilename(let name):
            return "Invalid channels.invoice.ledger_filename '\(name)': must be a single safe .xlsx filename"
        case .invalidInvoiceRootDir(let dir):
            return "Invalid channels.invoice.root_dir '\(dir)': resolves to forbidden system or home root directory"
        case .invalidInvoiceOptions(let msg):
            return "Invalid invoice card options: \(msg)"
        case .invalidDevConfig(let msg):
            return msg
        case .invalidPersonaConfig(let msg):
            return "Invalid persona config: \(msg)"
        case .invalidVoiceConfig(let msg):
            return "Invalid voice config: \(msg)"
        case .invalidFeishuConfig(let msg):
            return "Invalid Feishu config: \(msg)"
        case .ssrfBlocked(let msg):
            return "SSRF policy blocked request: \(msg)"
        case .redirectBlocked(let code):
            return "HTTP redirect blocked by SSRF policy (HTTP \(code))"
        case .invalidSnapshotName(let name):
            return "Invalid config snapshot filename: \(name)"
        case .fileNotFound(let p):
            return "File not found: \(p)"
        case .ioFailed(let msg):
            return "Config I/O error: \(msg)"
        }
    }
}

public struct ConfigSnapshotInfo: Identifiable, Sendable, Equatable {
    public var id: String { filename }
    public let filename: String
    public let path: URL
    public let modifiedAt: Date?
    public let sizeBytes: Int?

    public init(filename: String, path: URL, modifiedAt: Date?, sizeBytes: Int? = nil) {
        self.filename = filename
        self.path = path
        self.modifiedAt = modifiedAt
        self.sizeBytes = sizeBytes
    }
}

public struct LlmConnectivityResult: Sendable, Equatable {
    public let statusCode: Int
    public let resolvedAddresses: [String]
    public let message: String
    public let models: [String]
    public let modelsListError: String?

    public init(
        statusCode: Int,
        resolvedAddresses: [String],
        message: String,
        models: [String] = [],
        modelsListError: String? = nil
    ) {
        self.statusCode = statusCode
        self.resolvedAddresses = resolvedAddresses
        self.message = message
        self.models = models
        self.modelsListError = modelsListError
    }
}

private final class NoRedirectSessionDelegate: NSObject, URLSessionTaskDelegate, Sendable {
    func urlSession(
        _ session: URLSession,
        task: URLSessionTask,
        willPerformHTTPRedirection response: HTTPURLResponse,
        newRequest request: URLRequest,
        completionHandler: @escaping (URLRequest?) -> Void
    ) {
        completionHandler(nil)
    }
}

public struct ConfigStore: Sendable {
    public static let maxConfigSnapshots: Int = 10

    public let assistantHome: URL

    public init(assistantHome: URL? = nil) {
        if let assistantHome {
            self.assistantHome = assistantHome
        } else {
            self.assistantHome = Self.resolveAssistantHome()
        }
    }

    public static func resolveAssistantHome(
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> URL {
        if let raw = environment["ASSISTANT_HOME"], !raw.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            let expanded = (raw as NSString).expandingTildeInPath
            return URL(fileURLWithPath: expanded, isDirectory: true)
        }
        return FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent(".local-ai-workbench", isDirectory: true)
    }

    public var monitorConfigURL: URL {
        assistantHome.appendingPathComponent("monitor_config.json", isDirectory: false)
    }

    public var entitiesConfigURL: URL {
        assistantHome.appendingPathComponent("entities.json", isDirectory: false)
    }

    public var configSnapshotsDirURL: URL {
        assistantHome.appendingPathComponent("config_snapshots", isDirectory: true)
    }

    public var locksDirURL: URL {
        assistantHome.appendingPathComponent("locks", isDirectory: true)
    }

    public var configLockURL: URL {
        locksDirURL.appendingPathComponent("monitor_config.lock", isDirectory: false)
    }

    public var configSnapshotsLockURL: URL {
        locksDirURL.appendingPathComponent("config_snapshots.lock", isDirectory: false)
    }

    public var entitiesLockURL: URL {
        locksDirURL.appendingPathComponent("entities.lock", isDirectory: false)
    }

    public var voiceInboxDirURL: URL {
        assistantHome.appendingPathComponent("voice_inbox", isDirectory: true)
    }

    public var personaDirURL: URL {
        assistantHome.appendingPathComponent("persona", isDirectory: true)
    }

    public func loadMonitorConfig() throws -> MonitorConfig {
        guard FileManager.default.fileExists(atPath: monitorConfigURL.path) else {
            throw ConfigStoreError.fileNotFound(monitorConfigURL.path)
        }
        let data = try Data(contentsOf: monitorConfigURL)
        let config = try JSONDecoder().decode(MonitorConfig.self, from: data)
        try Self.validate(config)
        return config
    }

    public func saveMonitorConfig(_ config: MonitorConfig) throws {
        var sanitized = config
        sanitized.global.redactOutbound = true
        try Self.validate(sanitized)

        // Global lock order: ALWAYS acquire locks/monitor_config.lock BEFORE locks/config_snapshots.lock.
        try withAdvisoryLock(at: configLockURL) {
            let existingRaw = try? Data(contentsOf: monitorConfigURL)
            try writeMonitorConfigAlreadyLocked(sanitized, existingRaw: existingRaw)
        }
    }

    /// Performs an atomic read-modify-write on `monitor_config.json` under `locks/monitor_config.lock`,
    /// preserving unknown JSON keys and unrelated fields without clobbering concurrent changes.
    @discardableResult
    public func updateMonitorConfigLocked(
        fallback: MonitorConfig = MonitorConfig(),
        _ mutate: (inout MonitorConfig) throws -> Void
    ) throws -> MonitorConfig {
        try withAdvisoryLock(at: configLockURL) {
            let existingRaw: Data?
            var current: MonitorConfig
            if FileManager.default.fileExists(atPath: monitorConfigURL.path) {
                let raw = try Data(contentsOf: monitorConfigURL)
                current = try JSONDecoder().decode(MonitorConfig.self, from: raw)
                existingRaw = raw
            } else {
                current = fallback
                existingRaw = nil
            }
            try mutate(&current)
            current.global.redactOutbound = true
            try Self.validate(current)
            try writeMonitorConfigAlreadyLocked(current, existingRaw: existingRaw)
            return current
        }
    }

    private func writeMonitorConfigAlreadyLocked(_ sanitized: MonitorConfig, existingRaw: Data?) throws {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
        let encodedData = try encoder.encode(sanitized)

        let finalData: Data
        if let existingRaw,
           let baseObj = (try? JSONSerialization.jsonObject(with: existingRaw)) as? [String: Any],
           let overlayObj = (try? JSONSerialization.jsonObject(with: encodedData)) as? [String: Any] {
            var merged = Self.mergeMonitorConfigJSON(base: baseObj, overlay: overlayObj)
            if sanitized.global.ipcSocketPath == nil, var globalDict = merged["global"] as? [String: Any] {
                globalDict.removeValue(forKey: "ipc_socket_path")
                merged["global"] = globalDict
            }
            var serialized = try JSONSerialization.data(
                withJSONObject: merged,
                options: [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
            )
            serialized.append(0x0A)
            finalData = serialized
        } else {
            var out = encodedData
            if out.last != 0x0A { out.append(0x0A) }
            finalData = out
        }

        if let existingRaw, !existingRaw.isEmpty,
           (try? JSONDecoder().decode(MonitorConfig.self, from: existingRaw)) != nil {
            try recordSnapshotLocked(rawData: existingRaw, timestampOffsetMs: -1)
        }

        try Self.atomicWrite(data: finalData, to: monitorConfigURL)
        // F1: Pre-overwrite snapshot already succeeded before `atomicWrite`; post-write snapshot is
        // best-effort so a snapshot-dir error after atomic commit never masquerades as "disk unchanged".
        try? recordSnapshotLocked(rawData: finalData, timestampOffsetMs: 0)
    }

    @discardableResult
    public func rollbackSnapshot(_ snapshotFilename: String) throws -> MonitorConfig {
        guard Self.isValidSnapshotFilename(snapshotFilename) else {
            throw ConfigStoreError.invalidSnapshotName(snapshotFilename)
        }

        return try withAdvisoryLock(at: configLockURL) {
            try withAdvisoryLock(at: configSnapshotsLockURL) {
                let snapURL = configSnapshotsDirURL.appendingPathComponent(snapshotFilename, isDirectory: false)
                guard FileManager.default.fileExists(atPath: snapURL.path) else {
                    throw ConfigStoreError.fileNotFound(snapURL.path)
                }
                let raw = try Data(contentsOf: snapURL)
                let decoded = try JSONDecoder().decode(MonitorConfig.self, from: raw)
                try Self.validate(decoded)
                // Snapshot current live config before overwriting so rollback itself is reversible.
                if FileManager.default.fileExists(atPath: monitorConfigURL.path),
                   let currentRaw = try? Data(contentsOf: monitorConfigURL),
                   !currentRaw.isEmpty,
                   (try? JSONDecoder().decode(MonitorConfig.self, from: currentRaw)) != nil {
                    try recordSnapshotAlreadyLocked(rawData: currentRaw, timestampOffsetMs: -1)
                }
                try Self.atomicWrite(data: raw, to: monitorConfigURL)
                return decoded
            }
        }
    }

    public func loadEntitiesConfig() throws -> EntitiesConfig {
        guard FileManager.default.fileExists(atPath: entitiesConfigURL.path) else {
            return EntitiesConfig()
        }
        let data = try Data(contentsOf: entitiesConfigURL)
        return try JSONDecoder().decode(EntitiesConfig.self, from: data)
    }

    public func saveEntitiesConfig(_ entities: EntitiesConfig) throws {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
        var data = try encoder.encode(entities)
        if data.last != 0x0A { data.append(0x0A) }
        try withAdvisoryLock(at: entitiesLockURL) {
            // Re-verify existing file is valid JSON inside entities.lock to eliminate TOCTOU.
            if FileManager.default.fileExists(atPath: entitiesConfigURL.path) {
                do {
                    let existingRaw = try Data(contentsOf: entitiesConfigURL)
                    _ = try JSONDecoder().decode(EntitiesConfig.self, from: existingRaw)
                } catch {
                    throw ConfigStoreError.ioFailed(
                        "entities.json 解析失败，已阻止覆盖：\(error.localizedDescription)"
                    )
                }
            }
            try Self.atomicWrite(data: data, to: entitiesConfigURL)
        }
    }

    /// Sanitizes an external chat display name: strips control, bidi, and zero-width format chars,
    /// collapses internal whitespace to single ASCII spaces, and caps length at `maxChars`.
    public static func sanitizeChatName(_ raw: String, maxChars: Int = 120) -> String {
        let strippedScalars = raw.unicodeScalars.filter { scalar in
            let cat = scalar.properties.generalCategory
            if cat == .control || cat == .format {
                // Convert control whitespace (tab/newline/CR) to space so collapse handles it cleanly.
                return scalar == "\t" || scalar == "\n" || scalar == "\r"
            }
            return true
        }
        let cleaned = String(String.UnicodeScalarView(strippedScalars))
        let collapsed = cleaned
            .components(separatedBy: .whitespacesAndNewlines)
            .filter { !$0.isEmpty }
            .joined(separator: " ")
        guard collapsed.count > maxChars else { return collapsed }
        return String(collapsed.prefix(maxChars)).trimmingCharacters(in: .whitespaces)
    }

    /// Atomically merges sanitized entries into `entities.json`'s `chat_names` map under `locks/entities.lock`.
    /// Preserves every other key/contact/unknown field on disk, refuses symlinks/corrupt JSON/non-object
    /// `chat_names`, creates a minimal file only when missing, and skips writing when nothing changed.
    @discardableResult
    public func mergeChatNames(_ updates: [String: String]) throws -> [String: String] {
        try mergeChatMetadata(chatNames: updates, chatCatalog: [:]).chatNames
    }

    @discardableResult
    public func mergeChatMetadata(
        chatNames updates: [String: String],
        chatCatalog catalogUpdates: [String: [String: Any]] = [:]
    ) throws -> (chatNames: [String: String], chatCatalog: [String: Any]) {
        var sanitized: [String: String] = [:]
        for (rawId, rawName) in updates {
            let cid = rawId.trimmingCharacters(in: .whitespacesAndNewlines)
            let name = Self.sanitizeChatName(rawName)
            guard !cid.isEmpty, !name.isEmpty else { continue }
            sanitized[cid] = name
        }
        guard !sanitized.isEmpty || !catalogUpdates.isEmpty else {
            return ([:], [:])
        }

        return try withAdvisoryLock(at: entitiesLockURL) {
            var rootObj: [String: Any]
            var st = stat()
            if Darwin.lstat(entitiesConfigURL.path, &st) == 0 {
                guard (st.st_mode & S_IFMT) == S_IFREG else {
                    throw ConfigStoreError.ioFailed("entities.json 不是普通文件（可能为符号链接），已阻止覆盖")
                }
                let existingRaw = try Data(contentsOf: entitiesConfigURL)
                guard let parsed = try? JSONSerialization.jsonObject(with: existingRaw),
                      let dict = parsed as? [String: Any] else {
                    throw ConfigStoreError.ioFailed("entities.json 解析失败，已阻止覆盖")
                }
                rootObj = dict
            } else if errno == ENOENT {
                rootObj = [:]
            } else {
                throw ConfigStoreError.ioFailed("stat(entities.json) failed: errno \(errno)")
            }

            var chatNamesObj: [String: Any]
            if let existing = rootObj["chat_names"], !(existing is NSNull) {
                guard let map = existing as? [String: Any] else {
                    throw ConfigStoreError.ioFailed("entities.json 的 chat_names 不是对象，已阻止覆盖")
                }
                chatNamesObj = map
            } else {
                chatNamesObj = [:]
            }

            var chatCatalogObj: [String: Any]
            if let existing = rootObj["chat_catalog"], !(existing is NSNull) {
                guard let map = existing as? [String: Any] else {
                    throw ConfigStoreError.ioFailed("entities.json 的 chat_catalog 不是对象，已阻止覆盖")
                }
                chatCatalogObj = map
            } else {
                chatCatalogObj = [:]
            }

            var dirty = false
            for (cid, name) in sanitized {
                if (chatNamesObj[cid] as? String) != name {
                    chatNamesObj[cid] = name
                    dirty = true
                }
            }
            for (rawId, incomingEntry) in catalogUpdates {
                let cid = rawId.trimmingCharacters(in: .whitespacesAndNewlines)
                guard !cid.isEmpty else { continue }
                var entry = (chatCatalogObj[cid] as? [String: Any]) ?? [:]
                var entryChanged = (chatCatalogObj[cid] == nil)
                for (k, v) in incomingEntry {
                    if let strVal = v as? String {
                        if (entry[k] as? String) != strVal {
                            entry[k] = strVal
                            entryChanged = true
                        }
                    } else if let boolVal = v as? Bool {
                        if (entry[k] as? Bool) != boolVal {
                            entry[k] = boolVal
                            entryChanged = true
                        }
                    } else {
                        entry[k] = v
                        entryChanged = true
                    }
                }
                if entryChanged {
                    chatCatalogObj[cid] = entry
                    dirty = true
                }
            }

            if dirty {
                if !sanitized.isEmpty || rootObj["chat_names"] != nil {
                    rootObj["chat_names"] = chatNamesObj
                }
                if !catalogUpdates.isEmpty || rootObj["chat_catalog"] != nil {
                    rootObj["chat_catalog"] = chatCatalogObj
                }
                var serialized = try JSONSerialization.data(
                    withJSONObject: rootObj,
                    options: [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
                )
                if serialized.last != 0x0A {
                    serialized.append(0x0A)
                }
                try Self.atomicWrite(data: serialized, to: entitiesConfigURL)
            }

            var result: [String: String] = [:]
            for (k, v) in chatNamesObj {
                if let s = v as? String {
                    result[k] = s
                }
            }
            return (result, chatCatalogObj)
        }
    }

    public func listConfigSnapshots() -> [ConfigSnapshotInfo] {
        let fm = FileManager.default
        guard let urls = try? fm.contentsOfDirectory(
            at: configSnapshotsDirURL,
            includingPropertiesForKeys: [.contentModificationDateKey, .fileSizeKey],
            options: [.skipsHiddenFiles]
        ) else {
            return []
        }
        return urls
            .filter { url in
                let name = url.lastPathComponent
                return url.pathExtension.lowercased() == "json"
                    && !name.contains(".tmp.")
                    && !name.hasSuffix(".lock")
            }
            .map { url in
                let attrs = try? url.resourceValues(forKeys: [.contentModificationDateKey, .fileSizeKey])
                return ConfigSnapshotInfo(
                    filename: url.lastPathComponent,
                    path: url,
                    modifiedAt: attrs?.contentModificationDate,
                    sizeBytes: attrs?.fileSize
                )
            }
            .sorted { $0.filename > $1.filename }
    }

    // MARK: - Validation & SSRF Policy (aligned with core/src/config.rs & core/src/llm_client.rs)

    public static func validate(_ config: MonitorConfig) throws {
        guard config.schemaVersion == 1 else {
            throw ConfigStoreError.invalidSchemaVersion(config.schemaVersion)
        }
        guard config.global.redactOutbound else {
            throw ConfigStoreError.redactOutboundMustBeTrue
        }
        guard isValidNotifyWindow(config.global.notifyWindow) else {
            throw ConfigStoreError.invalidNotifyWindow(config.global.notifyWindow)
        }
        guard config.global.floodThresholdMsgs > 0 else {
            throw ConfigStoreError.invalidFloodThreshold("global.flood_threshold_msgs must be > 0")
        }
        guard config.global.floodThresholdHours > 0 else {
            throw ConfigStoreError.invalidFloodThreshold("global.flood_threshold_hours must be > 0")
        }
        guard (1...4).contains(config.global.maxConcurrentTasks) else {
            throw ConfigStoreError.invalidMaxConcurrentTasks(config.global.maxConcurrentTasks)
        }
        guard !config.llm.defaultModel.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw ConfigStoreError.emptyDefaultModel
        }
        guard config.llm.timeoutSec > 0 else {
            throw ConfigStoreError.invalidLlmTimeout(config.llm.timeoutSec)
        }
        if config.llm.monthlyCallCap > 0 && config.llm.dailyCallCap > config.llm.monthlyCallCap {
            throw ConfigStoreError.invalidLlmWindowConfig("llm.daily_call_cap (\(config.llm.dailyCallCap)) must be <= llm.monthly_call_cap (\(config.llm.monthlyCallCap))")
        }
        guard config.llm.maxResponseBytes == 0 || (1_024...67_108_864).contains(config.llm.maxResponseBytes) else {
            throw ConfigStoreError.invalidLlmWindowConfig("llm.max_response_bytes must be 0 or in 1024...67108864 (got \(config.llm.maxResponseBytes))")
        }
        guard config.llm.maxOutputTokens == 0 || (256...131_072).contains(config.llm.maxOutputTokens) else {
            throw ConfigStoreError.invalidLlmWindowConfig("llm.max_output_tokens must be 0 or in 256...131072 (got \(config.llm.maxOutputTokens))")
        }
        guard (2_048...4_000_000).contains(config.llm.triagePromptMaxBytes) else {
            throw ConfigStoreError.invalidLlmWindowConfig("llm.triage_prompt_max_bytes must be in 2048...4000000 (got \(config.llm.triagePromptMaxBytes))")
        }
        guard (1...500).contains(config.llm.triageHistLimitPerChat) else {
            throw ConfigStoreError.invalidLlmWindowConfig("llm.triage_hist_limit_per_chat must be in 1...500 (got \(config.llm.triageHistLimitPerChat))")
        }
        guard (1...500).contains(config.llm.triageNewEventsPerGroup) else {
            throw ConfigStoreError.invalidLlmWindowConfig("llm.triage_new_events_per_group must be in 1...500 (got \(config.llm.triageNewEventsPerGroup))")
        }
        guard isValidLlmBaseUrl(config.llm.baseUrl, allowInsecureLocalTest: config.llm.allowInsecureLocalTest) else {
            throw ConfigStoreError.invalidLlmBaseUrl(config.llm.baseUrl)
        }
        for (taskId, taskCfg) in config.tasks {
            guard taskCfg.intervalSec > 0 else {
                throw ConfigStoreError.invalidTaskConfig("tasks.\(taskId).interval_sec must be > 0")
            }
            guard taskCfg.timeoutSec > 0 else {
                throw ConfigStoreError.invalidTaskConfig("tasks.\(taskId).timeout_sec must be > 0")
            }
        }
        let mcpRaw = config.channels.wechat.mcpUrl.trimmingCharacters(in: .whitespacesAndNewlines)
        if !mcpRaw.isEmpty {
            guard isValidWechatMcpUrl(mcpRaw) else {
                throw ConfigStoreError.invalidWechatMcpUrl(mcpRaw)
            }
        }
        let ledgerRaw = config.channels.invoice.ledgerFilename.trimmingCharacters(in: .whitespacesAndNewlines)
        if !ledgerRaw.isEmpty {
            guard isValidLedgerFilename(ledgerRaw) else {
                throw ConfigStoreError.invalidInvoiceLedgerFilename(ledgerRaw)
            }
        }
        let invRootRaw = config.channels.invoice.rootDir.trimmingCharacters(in: .whitespacesAndNewlines)
        if !invRootRaw.isEmpty {
            guard isValidInvoiceRootDir(invRootRaw) else {
                throw ConfigStoreError.invalidInvoiceRootDir(invRootRaw)
            }
        }
        let invOptionSets: [(String, [String])] = [
            ("channels.invoice.expense_type_options", config.channels.invoice.expenseTypeOptions),
            ("channels.invoice.expense_content_options", config.channels.invoice.expenseContentOptions),
            ("channels.invoice.payment_method_options", config.channels.invoice.paymentMethodOptions),
            ("channels.invoice.offset_folder_options", config.channels.invoice.offsetFolderOptions),
        ]
        for (field, opts) in invOptionSets {
            guard opts.count <= 50 else {
                throw ConfigStoreError.invalidInvoiceOptions("\(field) 最多 50 项（当前 \(opts.count)）")
            }
            var seen = Set<String>()
            for raw in opts {
                let t = raw.trimmingCharacters(in: .whitespacesAndNewlines)
                guard !t.isEmpty, t.count <= 64, !t.unicodeScalars.contains(where: { CharacterSet.controlCharacters.contains($0) }) else {
                    throw ConfigStoreError.invalidInvoiceOptions("\(field) 包含无效选项 '\(raw)'（需 1–64 字符且不含控制字符）")
                }
                guard seen.insert(t).inserted else {
                    throw ConfigStoreError.invalidInvoiceOptions("\(field) 包含重复选项 '\(t)'")
                }
            }
        }
        if config.channels.feishu.transportMode == .directApi {
            let appId = config.channels.feishu.botAppId.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !appId.isEmpty else {
                throw ConfigStoreError.invalidFeishuConfig("飞书原生直连模式（direct_api）需要配置 channels.feishu.bot_app_id")
            }
        }
        guard (1...8).contains(config.channels.dev.localGitMaxDepth) else {
            throw ConfigStoreError.invalidDevConfig("本地 Git 最大扫描深度需在 1 到 8 层之间（当前 \(config.channels.dev.localGitMaxDepth)）")
        }
        guard config.channels.dev.githubRepos.count <= 50 else {
            throw ConfigStoreError.invalidDevConfig("channels.dev.github_repos 最多 50 个仓库（当前 \(config.channels.dev.githubRepos.count)）")
        }
        for rawRepo in config.channels.dev.githubRepos {
            let trimmed = rawRepo.trimmingCharacters(in: .whitespacesAndNewlines)
            let parts = trimmed.split(separator: "/", omittingEmptySubsequences: false)
            let ownerOK = parts.count == 2 && !parts[0].isEmpty && parts[0].unicodeScalars.allSatisfy {
                $0.isASCII && (CharacterSet.alphanumerics.contains($0) || $0 == "_" || $0 == "-")
            }
            let repoStr = parts.count == 2 ? String(parts[1]) : ""
            let repoOK = !repoStr.isEmpty && repoStr != "." && repoStr != ".." && !repoStr.contains("..") && repoStr.unicodeScalars.allSatisfy {
                $0.isASCII && (CharacterSet.alphanumerics.contains($0) || $0 == "." || $0 == "_" || $0 == "-")
            }
            guard trimmed == rawRepo && ownerOK && repoOK else {
                throw ConfigStoreError.invalidDevConfig("channels.dev.github_repos 包含无效仓库名 '\(rawRepo)'（需为 owner/repo 格式）")
            }
        }
        let voice = config.channels.voice
        let validEngines: Set<String> = ["sense_voice", "whisper_cpp"]
        guard validEngines.contains(voice.engine) else {
            throw ConfigStoreError.invalidVoiceConfig("channels.voice.engine must be 'sense_voice' or 'whisper_cpp' (got '\(voice.engine)')")
        }
        let validLanguages: Set<String> = ["auto", "zh", "en", "yue", "ja", "ko"]
        guard validLanguages.contains(voice.language) else {
            throw ConfigStoreError.invalidVoiceConfig("channels.voice.language must be one of auto|zh|en|yue|ja|ko (got '\(voice.language)')")
        }
        guard voice.voiceprintMatchThreshold.isFinite && (0.3...0.95).contains(voice.voiceprintMatchThreshold) else {
            throw ConfigStoreError.invalidVoiceConfig("channels.voice.voiceprint_match_threshold must be in 0.3...0.95 (got \(voice.voiceprintMatchThreshold))")
        }
        guard voice.hotwordReplaceThreshold.isFinite && (0.6...0.99).contains(voice.hotwordReplaceThreshold) else {
            throw ConfigStoreError.invalidVoiceConfig("channels.voice.hotword_replace_threshold must be in 0.6...0.99 (got \(voice.hotwordReplaceThreshold))")
        }
        guard voice.hotwordHintThreshold.isFinite && (0.4...0.95).contains(voice.hotwordHintThreshold) else {
            throw ConfigStoreError.invalidVoiceConfig("channels.voice.hotword_hint_threshold must be in 0.4...0.95 (got \(voice.hotwordHintThreshold))")
        }
        guard voice.hotwordHintThreshold <= voice.hotwordReplaceThreshold else {
            throw ConfigStoreError.invalidVoiceConfig("channels.voice.hotword_hint_threshold (\(voice.hotwordHintThreshold)) must be <= hotword_replace_threshold (\(voice.hotwordReplaceThreshold))")
        }
        guard (60...14_400).contains(voice.segmentThresholdSec) else {
            throw ConfigStoreError.invalidVoiceConfig("channels.voice.segment_threshold_sec must be in 60...14400 (got \(voice.segmentThresholdSec))")
        }
        guard (5...3_600).contains(voice.shortThresholdSec) else {
            throw ConfigStoreError.invalidVoiceConfig("channels.voice.short_threshold_sec must be in 5...3600 (got \(voice.shortThresholdSec))")
        }
        guard voice.shortThresholdChars >= 1 else {
            throw ConfigStoreError.invalidVoiceConfig("channels.voice.short_threshold_chars must be >= 1 (got \(voice.shortThresholdChars))")
        }
        guard (1...20).contains(config.persona.evidenceThreshold) else {
            throw ConfigStoreError.invalidPersonaConfig("persona.evidence_threshold must be in 1...20 (got \(config.persona.evidenceThreshold))")
        }
        for (chatKey, bucket) in config.persona.audienceOverrides {
            guard !chatKey.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
                throw ConfigStoreError.invalidPersonaConfig("persona.audience_overrides keys must not be empty")
            }
            guard AudienceBucket.validOverrideBuckets.contains(bucket) else {
                throw ConfigStoreError.invalidPersonaConfig("persona.audience_overrides['\(chatKey)'] has invalid bucket '\(bucket)'")
            }
        }
    }

    public static func isValidWechatMcpUrl(_ raw: String) -> Bool {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
              let components = URLComponents(string: trimmed),
              let scheme = components.scheme?.lowercased(),
              scheme == "http" || scheme == "https",
              let rawHost = components.host,
              !rawHost.isEmpty else {
            return false
        }
        let encodedHost = components.percentEncodedHost ?? rawHost
        let host = normalizeHost(rawHost)
        guard !host.isEmpty, !host.contains("%"), !encodedHost.contains("%") else {
            return false
        }
        return isLoopbackHost(host)
    }

    public static func isValidLedgerFilename(_ raw: String) -> Bool {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
              !trimmed.contains("/"),
              !trimmed.contains("\\"),
              !trimmed.contains(".."),
              !trimmed.contains("\0"),
              !trimmed.hasPrefix("."),
              !trimmed.hasPrefix("~$"),
              !trimmed.unicodeScalars.contains(where: { CharacterSet.controlCharacters.contains($0) }) else {
            return false
        }
        guard trimmed.count > 5, trimmed.lowercased().hasSuffix(".xlsx") else {
            return false
        }
        return (trimmed as NSString).lastPathComponent == trimmed
    }

    public static func isValidInvoiceRootDir(_ raw: String) -> Bool {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, !trimmed.contains("\0") else {
            return false
        }
        if (trimmed.contains("$ASSISTANT_HOME") || trimmed.contains("${ASSISTANT_HOME}")),
           trimmed.split(separator: "/").contains("..") {
            return false
        }
        let expanded = resolvePathTemplate(trimmed, assistantHome: resolveAssistantHome())
        guard let resolved = normalizeAndCanonicalizePath(expanded) else {
            return false
        }
        let forbiddenExact: Set<String> = [
            "/",
            "/tmp",
            "/private/tmp",
            "/var",
            "/private/var",
            "/var/tmp",
            "/private/var/tmp",
            "/etc",
            "/private/etc",
            "/usr",
            "/System",
            "/Library",
            "/Volumes"
        ]
        if forbiddenExact.contains(resolved) {
            return false
        }
        let homePath = ProcessInfo.processInfo.environment["HOME"]
            ?? FileManager.default.homeDirectoryForCurrentUser.path
        if let canonHome = normalizeAndCanonicalizePath(homePath) {
            if resolved == canonHome {
                return false
            }
            let homeLib = canonHome + "/Library"
            if resolved == homeLib || resolved.hasPrefix(homeLib + "/") {
                return false
            }
        }
        let forbiddenPrefixes = [
            "/etc",
            "/private/etc",
            "/usr",
            "/System",
            "/Library",
            "/bin",
            "/sbin",
            "/dev",
            "/private/var/db",
            "/private/var/root"
        ]
        for prefix in forbiddenPrefixes {
            if resolved == prefix || resolved.hasPrefix(prefix + "/") {
                return false
            }
        }
        return true
    }

    private static func replaceEnvVarToken(_ input: String, varName: String, value: String) -> String {
        let step1 = input.replacingOccurrences(of: "${\(varName)}", with: value)
        let bare = "$\(varName)"
        guard step1.contains(bare) else { return step1 }

        var out = ""
        let chars = Array(step1)
        let needle = Array(bare)
        var i = 0
        while i < chars.count {
            if i + needle.count <= chars.count && Array(chars[i..<(i + needle.count)]) == needle {
                let after = i + needle.count
                let boundaryOk: Bool
                if after >= chars.count {
                    boundaryOk = true
                } else {
                    let next = chars[after]
                    boundaryOk = !(next.isASCII && (next.isLetter || next.isNumber || next == "_"))
                }
                if boundaryOk {
                    out.append(value)
                    i = after
                    continue
                }
            }
            out.append(chars[i])
            i += 1
        }
        return out
    }

    private static func resolvePathTemplate(_ raw: String, assistantHome: URL) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        let homeRaw = ProcessInfo.processInfo.environment["HOME"]
            ?? FileManager.default.homeDirectoryForCurrentUser.path
        var homeClean = homeRaw
        while homeClean.count > 1 && homeClean.hasSuffix("/") {
            homeClean.removeLast()
        }
        var assistantClean = assistantHome.path
        while assistantClean.count > 1 && assistantClean.hasSuffix("/") {
            assistantClean.removeLast()
        }

        let tildeExpanded: String
        if trimmed == "~" {
            tildeExpanded = homeClean
        } else if trimmed.hasPrefix("~/") {
            tildeExpanded = homeClean + "/" + String(trimmed.dropFirst(2))
        } else {
            tildeExpanded = trimmed
        }
        let withAssistant = replaceEnvVarToken(tildeExpanded, varName: "ASSISTANT_HOME", value: assistantClean)
        return replaceEnvVarToken(withAssistant, varName: "HOME", value: homeClean)
    }

    private static func normalizeAndCanonicalizePath(_ rawPath: String) -> String? {
        guard !rawPath.isEmpty else { return nil }
        let absPath: String
        if rawPath.hasPrefix("/") {
            absPath = rawPath
        } else {
            absPath = FileManager.default.currentDirectoryPath + "/" + rawPath
        }

        // Lexical resolution of `.` and `..` without trusting symlinks yet.
        var stack: [String] = []
        for seg in absPath.split(separator: "/", omittingEmptySubsequences: true) {
            let s = String(seg)
            if s == "." {
                continue
            } else if s == ".." {
                if !stack.isEmpty {
                    stack.removeLast()
                }
            } else {
                stack.append(s)
            }
        }
        let lexical = "/" + stack.joined(separator: "/")

        // Walk up until we find an existing ancestor to canonicalize via POSIX realpath,
        // resolving macOS /tmp -> /private/tmp, /var -> /private/var, /etc -> /private/etc.
        var probe = lexical
        var tail: [String] = []
        while true {
            if let canon = posixRealpath(probe) {
                if tail.isEmpty {
                    return canon
                }
                let base = canon == "/" ? "" : canon
                return base + "/" + tail.reversed().joined(separator: "/")
            }
            if probe == "/" {
                return lexical
            }
            let nsProbe = probe as NSString
            let leaf = nsProbe.lastPathComponent
            let parent = nsProbe.deletingLastPathComponent
            guard !leaf.isEmpty, parent != probe else {
                return lexical
            }
            tail.append(leaf)
            probe = parent.isEmpty ? "/" : parent
        }
    }

    private static func posixRealpath(_ path: String) -> String? {
        guard let cPtr = path.withCString({ Darwin.realpath($0, nil) }) else {
            return nil
        }
        defer { Darwin.free(cPtr) }
        return String(cString: cPtr)
    }

    public static func isValidNotifyWindow(_ value: String) -> Bool {
        let parts = value.trimmingCharacters(in: .whitespacesAndNewlines)
            .split(separator: "-", omittingEmptySubsequences: false)
        guard parts.count == 2 else { return false }
        let start = String(parts[0]).trimmingCharacters(in: .whitespaces)
        let end = String(parts[1]).trimmingCharacters(in: .whitespaces)
        guard isValidHHMM(start) && isValidHHMM(end) else { return false }
        return start != end
    }

    private static func isValidHHMM(_ s: String) -> Bool {
        let parts = s.split(separator: ":", omittingEmptySubsequences: false)
        guard parts.count == 2, parts[0].count == 2, parts[1].count == 2,
              let h = Int(parts[0]), let m = Int(parts[1]) else {
            return false
        }
        return (0...23).contains(h) && (0...59).contains(m)
    }

    public static func isLoopbackHost(_ host: String) -> Bool {
        let normalized = normalizeHost(host)
        return normalized == "localhost" || normalized == "127.0.0.1" || normalized == "::1"
    }

    public static func isValidLlmBaseUrl(_ raw: String, allowInsecureLocalTest: Bool) -> Bool {
        guard !raw.isEmpty,
              raw == raw.trimmingCharacters(in: .whitespacesAndNewlines),
              let components = URLComponents(string: raw),
              let scheme = components.scheme?.lowercased(),
              let rawHost = components.host,
              !rawHost.isEmpty else {
            return false
        }

        let host = normalizeHost(rawHost)
        let encodedHost = components.percentEncodedHost ?? rawHost
        guard !host.isEmpty, !host.contains("%"), !encodedHost.contains("%") else {
            return false
        }

        let hostIsLoopback = isLoopbackHost(host)
        switch scheme {
        case "https":
            break
        case "http":
            guard allowInsecureLocalTest && hostIsLoopback else { return false }
        default:
            return false
        }

        if hostIsLoopback && !allowInsecureLocalTest {
            return false
        }
        if host.hasSuffix(".local") || host.hasSuffix(".localhost") {
            return false
        }

        // Validate literal IPv6, dotted-quad IPv4, and block non-canonical IPv4 literals (e.g. 127.1, 2130706433).
        if let v6 = parseIPv6(host) {
            return isIPv6Allowed(v6, allowStrictLoopback: allowInsecureLocalTest && hostIsLoopback)
        }
        if let v4 = parseIPv4Strict(host) {
            return isIPv4Allowed(v4, allowStrictLoopback: allowInsecureLocalTest && hostIsLoopback)
        }
        if isLegacyNumericIPv4(host) {
            return false
        }
        return true
    }

    public static func isIPAddressAllowed(_ rawIP: String, allowStrictLoopback: Bool) -> Bool {
        let host = normalizeHost(rawIP)
        if host.contains("%") {
            return false
        }
        if let v6 = parseIPv6(host) {
            return isIPv6Allowed(v6, allowStrictLoopback: allowStrictLoopback)
        }
        if let v4 = parseIPv4Strict(host) {
            return isIPv4Allowed(v4, allowStrictLoopback: allowStrictLoopback)
        }
        return false
    }

    public static func resolveAndValidateHost(
        _ rawHost: String,
        port: Int? = nil,
        allowInsecureLocalTest: Bool
    ) throws -> [String] {
        let host = normalizeHost(rawHost)
        guard !host.isEmpty, !host.contains("%") else {
            throw ConfigStoreError.ssrfBlocked("empty or invalid host '\(rawHost)'")
        }

        let hostIsLoopback = isLoopbackHost(host)
        if hostIsLoopback && !allowInsecureLocalTest {
            throw ConfigStoreError.ssrfBlocked("loopback host '\(host)' is blocked")
        }
        if host.hasSuffix(".local") || host.hasSuffix(".localhost") {
            throw ConfigStoreError.ssrfBlocked("local mDNS/localhost domain '\(host)' is blocked")
        }
        let allowStrictLoopback = allowInsecureLocalTest && hostIsLoopback

        var hints = addrinfo()
        hints.ai_family = AF_UNSPEC
        hints.ai_socktype = SOCK_STREAM

        var res: UnsafeMutablePointer<addrinfo>?
        let portStr = port.map(String.init)
        let rc = host.withCString { hostC in
            if let portStr {
                return portStr.withCString { portC in
                    Darwin.getaddrinfo(hostC, portC, &hints, &res)
                }
            } else {
                return Darwin.getaddrinfo(hostC, nil, &hints, &res)
            }
        }
        guard rc == 0, let head = res else {
            let msg = String(cString: gai_strerror(rc))
            throw ConfigStoreError.ssrfBlocked("DNS resolution failed for '\(host)': \(msg)")
        }
        defer { Darwin.freeaddrinfo(head) }

        var validated: [String] = []
        var cursor: UnsafeMutablePointer<addrinfo>? = head
        while let current = cursor {
            defer { cursor = current.pointee.ai_next }
            guard let sa = current.pointee.ai_addr else { continue }
            switch Int32(sa.pointee.sa_family) {
            case AF_INET:
                let sin = sa.withMemoryRebound(to: sockaddr_in.self, capacity: 1) { $0.pointee }
                var addr = sin.sin_addr
                let ipStr = formatIPv4(&addr)
                let octets = ipv4Octets(addr)
                guard isIPv4Allowed(octets, allowStrictLoopback: allowStrictLoopback) else {
                    throw ConfigStoreError.ssrfBlocked("resolved IPv4 \(ipStr) for '\(host)' is blocked")
                }
                if !validated.contains(ipStr) { validated.append(ipStr) }
            case AF_INET6:
                let sin6 = sa.withMemoryRebound(to: sockaddr_in6.self, capacity: 1) { $0.pointee }
                var addr6 = sin6.sin6_addr
                let ipStr = formatIPv6(&addr6)
                let segs = ipv6Segments(addr6)
                guard isIPv6Allowed(segs, allowStrictLoopback: allowStrictLoopback) else {
                    throw ConfigStoreError.ssrfBlocked("resolved IPv6 \(ipStr) for '\(host)' is blocked")
                }
                if !validated.contains(ipStr) { validated.append(ipStr) }
            default:
                continue
            }
        }

        guard !validated.isEmpty else {
            throw ConfigStoreError.ssrfBlocked("DNS returned zero usable addresses for '\(host)'")
        }
        return validated
    }

    public static func testLlmConnectivity(
        baseUrl: String,
        apiKey: String? = nil,
        allowInsecureLocalTest: Bool = false,
        timeoutSec: TimeInterval = 8,
        model: String? = nil,
        cliRunner: CLIRunner? = nil,
        useExplicitApiKeyStdin: Bool = false
    ) async throws -> LlmConnectivityResult {
        guard isValidLlmBaseUrl(baseUrl, allowInsecureLocalTest: allowInsecureLocalTest) else {
            throw ConfigStoreError.invalidLlmBaseUrl(baseUrl)
        }
        // F10: Validate explicit non-empty API Key uniformly BEFORE choosing CLI vs loopback transport.
        let validatedApiKey: String?
        if let rawKey = apiKey, !rawKey.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            validatedApiKey = try KeychainStore.validateAPIKey(rawKey)
        } else {
            validatedApiKey = nil
        }
        let targetStr = baseUrl.trimmingCharacters(in: CharacterSet(charactersIn: "/")) + "/models"
        guard let components = URLComponents(string: targetStr),
              let url = components.url,
              let host = components.host else {
            throw ConfigStoreError.invalidLlmBaseUrl(baseUrl)
        }

        // Delegate to `assistant-core llm-test` (PinningResolver + .no_proxy()) to eliminate
        // DNS-rebinding TOCTOU. Remote/non-loopback probes fail closed when unavailable; direct Swift
        // URLSession is restricted strictly to unit-test loopback URLs with allowInsecureLocalTest.
        let isLocalLoopback = allowInsecureLocalTest && isLoopbackHost(normalizeHost(host))
        if !isLocalLoopback || cliRunner != nil {
            let runner = cliRunner ?? CLIRunner()
            if runner.resolveBinaryPath() == nil {
                if !isLocalLoopback {
                    throw ConfigStoreError.ioFailed("需要本地 assistant-core（llm-test）执行安全连通性探测，已拒绝使用不安全的直连回退")
                }
            } else {
                do {
                    return try await runner.testLlmConnectivity(
                        baseUrl: baseUrl,
                        model: model ?? "",
                        allowInsecureLocalTest: allowInsecureLocalTest,
                        timeoutSec: max(timeoutSec, 10),
                        explicitProbeKey: useExplicitApiKeyStdin ? .some(validatedApiKey) : nil
                    )
                } catch let cliErr as CLIRunnerError {
                    switch cliErr {
                    case .binaryNotFound:
                        guard isLocalLoopback else {
                            throw ConfigStoreError.ioFailed("未找到 assistant-core，已拒绝使用不安全的直连探测")
                        }
                    case .nonZeroExit(_, let stderr)
                        where stderr.localizedCaseInsensitiveContains("unrecognized subcommand")
                            || stderr.localizedCaseInsensitiveContains("unknown subcommand")
                            || stderr.localizedCaseInsensitiveContains("unexpected argument 'llm-test'"):
                        guard isLocalLoopback else {
                            throw ConfigStoreError.ioFailed("当前 assistant-core 版本不支持 llm-test 安全探测，请先更新后台核心组件")
                        }
                    default:
                        throw cliErr
                    }
                }
            }
        }
        guard isLocalLoopback else {
            throw ConfigStoreError.ioFailed("远程接口连通性探测必须通过 assistant-core llm-test 执行")
        }

        // Resolve and validate all target IPs via getaddrinfo BEFORE opening any socket.
        let resolved = try resolveAndValidateHost(
            host,
            port: components.port ?? (components.scheme?.lowercased() == "https" ? 443 : 80),
            allowInsecureLocalTest: allowInsecureLocalTest
        )

        var request = URLRequest(url: url, timeoutInterval: timeoutSec)
        request.httpMethod = "GET"
        if let validatedApiKey, !validatedApiKey.isEmpty {
            request.setValue("Bearer \(validatedApiKey)", forHTTPHeaderField: "Authorization")
        }

        let sessionConfig = URLSessionConfiguration.ephemeral
        sessionConfig.connectionProxyDictionary = [:]
        sessionConfig.waitsForConnectivity = false
        sessionConfig.httpShouldSetCookies = false
        sessionConfig.urlCache = nil
        sessionConfig.timeoutIntervalForRequest = timeoutSec
        sessionConfig.timeoutIntervalForResource = timeoutSec

        let delegate = NoRedirectSessionDelegate()
        let session = URLSession(configuration: sessionConfig, delegate: delegate, delegateQueue: nil)
        defer { session.invalidateAndCancel() }

        let maxResponseBytes = 256 * 1024
        let (asyncBytes, response) = try await session.bytes(for: request)
        guard let http = response as? HTTPURLResponse else {
            asyncBytes.task.cancel()
            return LlmConnectivityResult(statusCode: 0, resolvedAddresses: resolved, message: "已收到非 HTTP 响应")
        }
        if (300...399).contains(http.statusCode) {
            asyncBytes.task.cancel()
            throw ConfigStoreError.redirectBlocked(http.statusCode)
        }
        var bodyData = Data()
        bodyData.reserveCapacity(4096)
        var bodyTruncated = false
        for try await byte in asyncBytes {
            if bodyData.count >= maxResponseBytes {
                bodyTruncated = true
                asyncBytes.task.cancel()
                break
            }
            bodyData.append(byte)
        }
        if bodyTruncated {
            return LlmConnectivityResult(
                statusCode: http.statusCode,
                resolvedAddresses: resolved,
                message: "连通性响应 HTTP \(http.statusCode)（模型列表超出 256 KB 上限，已跳过解析）",
                models: [],
                modelsListError: "模型列表超出 256 KB 上限，已跳过解析（可直接手输模型名）"
            )
        }
        let parsedList = (200...299).contains(http.statusCode)
            ? parseOpenAIModelIdsChecked(from: bodyData, excludingSecret: validatedApiKey)
            : (models: [], error: nil)
        return LlmConnectivityResult(
            statusCode: http.statusCode,
            resolvedAddresses: resolved,
            message: "连通性响应 HTTP \(http.statusCode)",
            models: parsedList.models,
            modelsListError: parsedList.error
        )
    }

    public static func parseOpenAIModelIdsChecked(
        from data: Data,
        excludingSecret: String? = nil
    ) -> (models: [String], error: String?) {
        guard !data.isEmpty else {
            return ([], nil)
        }
        guard let root = try? JSONDecoder().decode(JSONValue.self, from: data),
              let obj = root.objectValue else {
            return ([], "接口返回了非 JSON 格式的响应体（可直接手输模型名）")
        }
        guard let rawList = obj["data"]?.arrayValue ?? obj["models"]?.arrayValue else {
            return ([], "接口返回的 JSON 不含标准 data/models 列表（可直接手输模型名）")
        }
        let secret = excludingSecret?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        var seen = Set<String>()
        var result: [String] = []
        for item in rawList {
            if result.count >= 200 { break }
            let rawId = item.stringValue
                ?? item.objectValue?["id"]?.stringValue
                ?? item.objectValue?["name"]?.stringValue
            guard let candidate = rawId?.trimmingCharacters(in: .whitespacesAndNewlines),
                  !candidate.isEmpty,
                  candidate.count <= 256,
                  !candidate.unicodeScalars.contains(where: { $0.value < 0x20 || $0.value == 0x7f }),
                  (secret.isEmpty || !candidate.contains(secret)),
                  seen.insert(candidate).inserted else {
                continue
            }
            result.append(candidate)
        }
        return (result, nil)
    }

    public static func parseOpenAIModelIds(from data: Data, excludingSecret: String? = nil) -> [String] {
        parseOpenAIModelIdsChecked(from: data, excludingSecret: excludingSecret).models
    }

    // MARK: - Private SSRF Helpers

    private static func normalizeHost(_ raw: String) -> String {
        var s = raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if s.hasPrefix("[") && s.hasSuffix("]") {
            s = String(s.dropFirst().dropLast())
        }
        while s.hasSuffix(".") {
            s.removeLast()
        }
        return s
    }

    private static func parseIPv4Strict(_ host: String) -> (UInt8, UInt8, UInt8, UInt8)? {
        var addr = in_addr()
        let rc = host.withCString { Darwin.inet_pton(AF_INET, $0, &addr) }
        guard rc == 1 else { return nil }
        return ipv4Octets(addr)
    }

    private static func isLegacyNumericIPv4(_ host: String) -> Bool {
        var addr = in_addr()
        return host.withCString { Darwin.inet_aton($0, &addr) } != 0
    }

    private static func parseIPv6(_ host: String) -> [UInt16]? {
        var addr = in6_addr()
        let rc = host.withCString { Darwin.inet_pton(AF_INET6, $0, &addr) }
        guard rc == 1 else { return nil }
        return ipv6Segments(addr)
    }

    private static func ipv4Octets(_ addr: in_addr) -> (UInt8, UInt8, UInt8, UInt8) {
        let hostOrder = UInt32(bigEndian: addr.s_addr)
        return (
            UInt8((hostOrder >> 24) & 0xff),
            UInt8((hostOrder >> 16) & 0xff),
            UInt8((hostOrder >> 8) & 0xff),
            UInt8(hostOrder & 0xff)
        )
    }

    private static func ipv6Segments(_ addr: in6_addr) -> [UInt16] {
        var copy = addr
        return withUnsafeBytes(of: &copy) { raw in
            var segs: [UInt16] = []
            segs.reserveCapacity(8)
            for i in 0..<8 {
                let hi = UInt16(raw[i * 2])
                let lo = UInt16(raw[i * 2 + 1])
                segs.append((hi << 8) | lo)
            }
            return segs
        }
    }

    private static func formatIPv4(_ addr: inout in_addr) -> String {
        var buf = [CChar](repeating: 0, count: Int(INET_ADDRSTRLEN))
        _ = Darwin.inet_ntop(AF_INET, &addr, &buf, socklen_t(INET_ADDRSTRLEN))
        return String(cString: buf)
    }

    private static func formatIPv6(_ addr: inout in6_addr) -> String {
        var buf = [CChar](repeating: 0, count: Int(INET6_ADDRSTRLEN))
        _ = Darwin.inet_ntop(AF_INET6, &addr, &buf, socklen_t(INET6_ADDRSTRLEN))
        return String(cString: buf)
    }

    private static func isPublicIPv4(_ o: (UInt8, UInt8, UInt8, UInt8)) -> Bool {
        // 0.0.0.0/8 (unspecified / "this" network)
        if o.0 == 0 { return false }
        // 10.0.0.0/8 (private)
        if o.0 == 10 { return false }
        // 100.64.0.0/10 (CGNAT)
        if o.0 == 100 && (o.1 & 0xC0) == 64 { return false }
        // 127.0.0.0/8 (loopback)
        if o.0 == 127 { return false }
        // 169.254.0.0/16 (link-local)
        if o.0 == 169 && o.1 == 254 { return false }
        // 172.16.0.0/12 (private)
        if o.0 == 172 && (o.1 & 0xF0) == 16 { return false }
        // 192.0.0.0/24 (IETF protocol assignments)
        if o.0 == 192 && o.1 == 0 && o.2 == 0 { return false }
        // 192.0.2.0/24, 198.51.100.0/24, 203.0.113.0/24 (TEST-NET)
        if (o.0 == 192 && o.1 == 0 && o.2 == 2)
            || (o.0 == 198 && o.1 == 51 && o.2 == 100)
            || (o.0 == 203 && o.1 == 0 && o.2 == 113) {
            return false
        }
        // 192.168.0.0/16 (private)
        if o.0 == 192 && o.1 == 168 { return false }
        // 198.18.0.0/15 (benchmarking)
        if o.0 == 198 && (o.1 == 18 || o.1 == 19) { return false }
        // 224.0.0.0/4 (multicast) & 240.0.0.0/4 (reserved + broadcast)
        if o.0 >= 224 { return false }
        return true
    }

    private static func isPublicIPv6(_ segs: [UInt16]) -> Bool {
        guard segs.count == 8 else { return false }
        // ::ffff:0:0/96 (IPv4-mapped)
        if segs[0] == 0 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0 && segs[4] == 0 && segs[5] == 0xffff {
            let v4 = (
                UInt8((segs[6] >> 8) & 0xff),
                UInt8(segs[6] & 0xff),
                UInt8((segs[7] >> 8) & 0xff),
                UInt8(segs[7] & 0xff)
            )
            return isPublicIPv4(v4)
        }
        // ::ffff:0:0:0/96 (IPv4-translated, RFC 2765)
        if segs[0] == 0 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0 && segs[4] == 0xffff && segs[5] == 0 {
            return false
        }
        // ::/96 (unspecified ::, loopback ::1, deprecated IPv4-compatible)
        if segs[0] == 0 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0 && segs[4] == 0 && segs[5] == 0 {
            return false
        }
        // ff00::/8 (multicast)
        if (segs[0] & 0xff00) == 0xff00 { return false }
        // fc00::/7 (unique local)
        if (segs[0] & 0xfe00) == 0xfc00 { return false }
        // fe80::/10 (link-local)
        if (segs[0] & 0xffc0) == 0xfe80 { return false }
        // fec0::/10 (deprecated site-local)
        if (segs[0] & 0xffc0) == 0xfec0 { return false }
        // 64:ff9b::/96 (NAT64 well-known)
        if segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2] == 0 && segs[3] == 0 && segs[4] == 0 && segs[5] == 0 {
            return false
        }
        // 64:ff9b:1::/48 (NAT64 local-use)
        if segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2] == 0x0001 { return false }
        // 100::/64 (discard-only)
        if segs[0] == 0x0100 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0 { return false }
        // 2002::/16 (6to4)
        if segs[0] == 0x2002 { return false }
        // 2001:0::/32 (Teredo)
        if segs[0] == 0x2001 && segs[1] == 0x0000 { return false }
        // 2001:2::/48 (benchmarking)
        if segs[0] == 0x2001 && segs[1] == 0x0002 && segs[2] == 0x0000 { return false }
        // 2001:10::/28 and 2001:20::/28 (ORCHID / ORCHIDv2)
        if segs[0] == 0x2001 && ((segs[1] & 0xfff0) == 0x0010 || (segs[1] & 0xfff0) == 0x0020) { return false }
        // 2001:db8::/32 (documentation)
        if segs[0] == 0x2001 && segs[1] == 0x0db8 { return false }
        return true
    }

    private static func isIPv4Allowed(_ o: (UInt8, UInt8, UInt8, UInt8), allowStrictLoopback: Bool) -> Bool {
        if allowStrictLoopback && o == (127, 0, 0, 1) {
            return true
        }
        return isPublicIPv4(o)
    }

    private static func isIPv6Allowed(_ segs: [UInt16], allowStrictLoopback: Bool) -> Bool {
        guard segs.count == 8 else { return false }
        // IPv4-mapped ::ffff:0:0/96 mapping to non-public IPv4 is NEVER allowed even in local test mode.
        if segs[0] == 0 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0 && segs[4] == 0 && segs[5] == 0xffff {
            return isPublicIPv6(segs)
        }
        if allowStrictLoopback && segs == [0, 0, 0, 0, 0, 0, 0, 1] {
            return true
        }
        return isPublicIPv6(segs)
    }

    // MARK: - Unknown-Key-Preserving Merge, Locking & Rolling Snapshots

    private static func mergeMonitorConfigJSON(
        base: [String: Any],
        overlay: [String: Any],
        path: [String] = []
    ) -> [String: Any] {
        var result = base
        for (key, overlayValue) in overlay {
            let childPath = path + [key]
            // User-editable maps must replace wholesale so removed entries do not resurrect.
            if childPath == ["llm", "task_models"]
                || childPath == ["groups", "g1_products"]
                || childPath == ["channels", "voice", "hotword_aliases"]
                || childPath == ["persona", "audience_overrides"] {
                result[key] = overlayValue
                continue
            }
            if childPath == ["tasks"],
               let baseTasks = base[key] as? [String: Any],
               let overlayTasks = overlayValue as? [String: Any] {
                var mergedTasks: [String: Any] = [:]
                for (taskId, taskOverlay) in overlayTasks {
                    if let baseTask = baseTasks[taskId] as? [String: Any],
                       let overlayTask = taskOverlay as? [String: Any] {
                        mergedTasks[taskId] = mergeMonitorConfigJSON(
                            base: baseTask,
                            overlay: overlayTask,
                            path: childPath + [taskId]
                        )
                    } else {
                        mergedTasks[taskId] = taskOverlay
                    }
                }
                result[key] = mergedTasks
                continue
            }
            if let baseDict = base[key] as? [String: Any],
               let overlayDict = overlayValue as? [String: Any] {
                result[key] = mergeMonitorConfigJSON(base: baseDict, overlay: overlayDict, path: childPath)
            } else {
                result[key] = overlayValue
            }
        }
        return result
    }

    private static func isValidSnapshotFilename(_ name: String) -> Bool {
        guard !name.isEmpty,
              !name.contains("/"),
              !name.contains("\\"),
              !name.contains(".."),
              !name.contains("\0"),
              !name.hasPrefix("."),
              name.hasSuffix(".json") else {
            return false
        }
        return true
    }

    private static func sha256Hex(_ data: Data) -> String {
        let digest = SHA256.hash(data: data)
        return digest.map { String(format: "%02x", $0) }.joined()
    }

    private func recordSnapshotLocked(rawData: Data, timestampOffsetMs: Int64) throws {
        try withAdvisoryLock(at: configSnapshotsLockURL) {
            try recordSnapshotAlreadyLocked(rawData: rawData, timestampOffsetMs: timestampOffsetMs)
        }
    }

    private func recordSnapshotAlreadyLocked(rawData: Data, timestampOffsetMs: Int64) throws {
        let fm = FileManager.default
        try fm.createDirectory(at: configSnapshotsDirURL, withIntermediateDirectories: true)

        let currentSha = Self.sha256Hex(rawData)
        var existing = (try? fm.contentsOfDirectory(
            at: configSnapshotsDirURL,
            includingPropertiesForKeys: nil,
            options: [.skipsHiddenFiles]
        ))?
            .filter { url in
                let name = url.lastPathComponent
                return url.pathExtension.lowercased() == "json"
                    && !name.contains(".tmp.")
                    && !name.hasSuffix(".lock")
            }
            .sorted { $0.lastPathComponent < $1.lastPathComponent } ?? []

        if let latest = existing.last,
           let latestData = try? Data(contentsOf: latest),
           Self.sha256Hex(latestData) == currentSha {
            return
        }

        let rawMillis = Int64(Date().timeIntervalSince1970 * 1000.0) + timestampOffsetMs
        var millis = UInt64(max(0, rawMillis))
        if let lastFile = existing.last?.lastPathComponent,
           let underscoreIdx = lastFile.firstIndex(of: "_"),
           let lastMillis = UInt64(lastFile[..<underscoreIdx]),
           millis <= lastMillis {
            millis = lastMillis + 1
        }
        let sha8 = String(currentSha.prefix(8))
        let snapName = String(format: "%013llu_%@.json", millis, sha8)
        let snapURL = configSnapshotsDirURL.appendingPathComponent(snapName, isDirectory: false)

        try Self.atomicWrite(data: rawData, to: snapURL)
        existing.append(snapURL)
        existing.sort { $0.lastPathComponent < $1.lastPathComponent }

        while existing.count > Self.maxConfigSnapshots {
            let oldest = existing.removeFirst()
            try? fm.removeItem(at: oldest)
        }
    }

    private func withAdvisoryLock<T>(at lockURL: URL, _ body: () throws -> T) throws -> T {
        let fm = FileManager.default
        let dirURL = lockURL.deletingLastPathComponent()
        try fm.createDirectory(at: dirURL, withIntermediateDirectories: true)
        _ = Darwin.chmod(dirURL.path, 0o700)

        let fd = Darwin.open(lockURL.path, O_RDWR | O_CREAT, 0o600)
        guard fd >= 0 else {
            throw ConfigStoreError.ioFailed("open(\(lockURL.path)) failed: errno \(errno)")
        }
        defer {
            _ = bsdFlock(fd, LOCK_UN)
            Darwin.close(fd)
        }

        while true {
            if bsdFlock(fd, LOCK_EX) == 0 {
                break
            }
            if errno == EINTR {
                continue
            }
            throw ConfigStoreError.ioFailed("flock(\(lockURL.path)) failed: errno \(errno)")
        }

        return try body()
    }

    public static func atomicWrite(data: Data, to destinationURL: URL) throws {
        let fm = FileManager.default
        let dirURL = destinationURL.deletingLastPathComponent()
        try fm.createDirectory(at: dirURL, withIntermediateDirectories: true)

        let tmpName = "\(destinationURL.lastPathComponent).tmp.\(ProcessInfo.processInfo.processIdentifier).\(UUID().uuidString)"
        let tmpURL = dirURL.appendingPathComponent(tmpName, isDirectory: false)

        let fd = open(tmpURL.path, O_WRONLY | O_CREAT | O_TRUNC, 0o600)
        guard fd >= 0 else {
            throw ConfigStoreError.ioFailed("open(\(tmpURL.path)) failed: errno \(errno)")
        }

        var closed = false
        defer {
            if !closed {
                close(fd)
            }
        }

        let writeOk = data.withUnsafeBytes { rawBuffer -> Bool in
            guard let basePtr = rawBuffer.baseAddress else { return true }
            var totalWritten = 0
            while totalWritten < rawBuffer.count {
                let remaining = rawBuffer.count - totalWritten
                let n = Darwin.write(fd, basePtr.advanced(by: totalWritten), remaining)
                if n < 0 {
                    if errno == EINTR { continue }
                    return false
                }
                totalWritten += n
            }
            return true
        }

        guard writeOk else {
            let err = errno
            try? fm.removeItem(at: tmpURL)
            throw ConfigStoreError.ioFailed("write(\(tmpURL.path)) failed: errno \(err)")
        }

        if fsync(fd) != 0 {
            let err = errno
            try? fm.removeItem(at: tmpURL)
            throw ConfigStoreError.ioFailed("fsync(\(tmpURL.path)) failed: errno \(err)")
        }

        close(fd)
        closed = true

        if rename(tmpURL.path, destinationURL.path) != 0 {
            let err = errno
            try? fm.removeItem(at: tmpURL)
            throw ConfigStoreError.ioFailed("rename(\(tmpURL.path), \(destinationURL.path)) failed: errno \(err)")
        }

        // Best-effort directory fsync for metadata durability
        let dirFd = open(dirURL.path, O_RDONLY)
        if dirFd >= 0 {
            _ = fsync(dirFd)
            close(dirFd)
        }
    }
}
