import Foundation
import SQLite3

public enum StoreReaderError: Error, LocalizedError, Sendable {
    case sqliteOpenFailed(String)
    case sqliteQueryFailed(String)

    public var errorDescription: String? {
        switch self {
        case .sqliteOpenFailed(let msg): return "Failed to open assistant.db: \(msg)"
        case .sqliteQueryFailed(let msg): return "Failed to query assistant.db: \(msg)"
        }
    }
}

public struct WhatsappSessionMeta: Sendable, Equatable {
    public let jid: String
    public let isGroup: Bool
    public let lastMessageAt: String
    public let messageCount: Int

    public init(jid: String, isGroup: Bool, lastMessageAt: String, messageCount: Int) {
        self.jid = jid
        self.isGroup = isGroup
        self.lastMessageAt = lastMessageAt
        self.messageCount = messageCount
    }
}

public struct DashboardSnapshot: Sendable, Equatable {
    public var runs: [RunRecord]
    public var invoiceJobs: [InvoiceJobRecord]
    public var pendingQueue: [PendingQueueRecord]
    public var queuedPendingCount: Int
    public var openItemsCount: Int
    public var openPromisesCount: Int
    public var todayLlmCalls: Int
    public var monthLlmCalls: Int
    public var todayLlmTokens: Int
    public var whatsappSessions: [String: WhatsappSessionMeta]
    public var cursors: [String: CursorRecord]
    public var notifications: [NotificationRecord]
    public var invoiceSummary: InvoiceSummaryCounts
    public var pendingSubmitJobs: [InvoiceJobRecord]
    public var items: [ItemRecord]
    public var promises: [PromiseRecord]
    public var recurringIssues: [RecurringIssueRecord]
    public var latestDigest: LatestDigestDocument?
    public var latestWeeklyReport: LatestDigestDocument?
    public var latestMonthlyReport: LatestDigestDocument?
    public var behaviorEpisodes: [BehaviorEpisodeRecord]
    public var personaRules: [PersonaRuleRecord]
    public var personaMetrics: PersonaMetricsSnapshot
    public var voiceprints: [VoiceprintRecord]
    public var voiceRecords: [VoiceTranscriptRecord]
    public var recentVoiceRuns: [RunRecord]

    public init(
        runs: [RunRecord] = [],
        invoiceJobs: [InvoiceJobRecord] = [],
        pendingQueue: [PendingQueueRecord] = [],
        queuedPendingCount: Int = 0,
        openItemsCount: Int = 0,
        openPromisesCount: Int = 0,
        todayLlmCalls: Int = 0,
        monthLlmCalls: Int = 0,
        todayLlmTokens: Int = 0,
        whatsappSessions: [String: WhatsappSessionMeta] = [:],
        cursors: [String: CursorRecord] = [:],
        notifications: [NotificationRecord] = [],
        invoiceSummary: InvoiceSummaryCounts = InvoiceSummaryCounts(),
        pendingSubmitJobs: [InvoiceJobRecord] = [],
        items: [ItemRecord] = [],
        promises: [PromiseRecord] = [],
        recurringIssues: [RecurringIssueRecord] = [],
        latestDigest: LatestDigestDocument? = nil,
        latestWeeklyReport: LatestDigestDocument? = nil,
        latestMonthlyReport: LatestDigestDocument? = nil,
        behaviorEpisodes: [BehaviorEpisodeRecord] = [],
        personaRules: [PersonaRuleRecord] = [],
        personaMetrics: PersonaMetricsSnapshot = PersonaMetricsSnapshot(),
        voiceprints: [VoiceprintRecord] = [],
        voiceRecords: [VoiceTranscriptRecord] = [],
        recentVoiceRuns: [RunRecord] = []
    ) {
        self.runs = runs
        self.invoiceJobs = invoiceJobs
        self.pendingQueue = pendingQueue
        self.queuedPendingCount = queuedPendingCount
        self.openItemsCount = openItemsCount
        self.openPromisesCount = openPromisesCount
        self.todayLlmCalls = todayLlmCalls
        self.monthLlmCalls = monthLlmCalls
        self.todayLlmTokens = todayLlmTokens
        self.whatsappSessions = whatsappSessions
        self.cursors = cursors
        self.notifications = notifications
        self.invoiceSummary = invoiceSummary
        self.pendingSubmitJobs = pendingSubmitJobs
        self.items = items
        self.promises = promises
        self.recurringIssues = recurringIssues
        self.latestDigest = latestDigest
        self.latestWeeklyReport = latestWeeklyReport
        self.latestMonthlyReport = latestMonthlyReport
        self.behaviorEpisodes = behaviorEpisodes
        self.personaRules = personaRules
        self.personaMetrics = personaMetrics
        self.voiceprints = voiceprints
        self.voiceRecords = voiceRecords
        self.recentVoiceRuns = recentVoiceRuns
    }
}

private final class SchemaMetadataCache: @unchecked Sendable {
    private let lock = NSLock()
    private var lastKey: String = ""
    private var tables: Set<String>?
    private var columns: [String: Set<String>] = [:]

    private func resetIfNeeded(key: String) {
        if lastKey != key {
            lastKey = key
            tables = nil
            columns.removeAll(keepingCapacity: true)
        }
    }

    func cachedTables(for key: String) -> Set<String>? {
        lock.lock(); defer { lock.unlock() }
        resetIfNeeded(key: key)
        return tables
    }

    func storeTables(_ value: Set<String>, for key: String) {
        lock.lock(); defer { lock.unlock() }
        resetIfNeeded(key: key)
        tables = value
    }

    func cachedColumns(table: String, for key: String) -> Set<String>? {
        lock.lock(); defer { lock.unlock() }
        resetIfNeeded(key: key)
        return columns[table]
    }

    func storeColumns(_ value: Set<String>, table: String, for key: String) {
        lock.lock(); defer { lock.unlock() }
        resetIfNeeded(key: key)
        columns[table] = value
    }
}

public struct StoreReader: Sendable {
    public let assistantHome: URL
    private let schemaCache = SchemaMetadataCache()

    public init(assistantHome: URL? = nil) {
        self.assistantHome = assistantHome ?? ConfigStore.resolveAssistantHome()
    }

    public var healthURL: URL {
        assistantHome.appendingPathComponent("health.json", isDirectory: false)
    }

    public var databaseURL: URL {
        assistantHome.appendingPathComponent("assistant.db", isDirectory: false)
    }

    public var dailyDirURL: URL {
        assistantHome.appendingPathComponent("daily", isDirectory: true)
    }

    public var weeklyDirURL: URL {
        assistantHome.appendingPathComponent("weekly", isDirectory: true)
    }

    public var monthlyDirURL: URL {
        assistantHome.appendingPathComponent("monthly", isDirectory: true)
    }

    public var personaDirURL: URL {
        assistantHome.appendingPathComponent("persona", isDirectory: true)
    }

    public func reportDirURL(subdir: String) -> URL {
        let trimmed = subdir.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
              !trimmed.contains("/"),
              !trimmed.contains("\\"),
              !trimmed.contains("..") else {
            return dailyDirURL
        }
        return assistantHome.appendingPathComponent(trimmed, isDirectory: true)
    }

    public func readHealth() throws -> HealthSnapshot? {
        guard FileManager.default.fileExists(atPath: healthURL.path) else {
            return nil
        }
        let data = try Data(contentsOf: healthURL)
        return try JSONDecoder().decode(HealthSnapshot.self, from: data)
    }

    /// Reads the most recent daily digest Markdown under `$ASSISTANT_HOME/daily/*.md`,
    /// bounded safely to `maxBytes` (default 256 KiB) without splitting multi-byte UTF-8 sequences.
    public func readLatestDigest(maxBytes: Int = 262_144) -> LatestDigestDocument? {
        readLatestReport(subdir: "daily", maxBytes: maxBytes)
    }

    /// Reads the most recent Markdown report under `$ASSISTANT_HOME/<subdir>/*.md`
    /// (`"daily"`, `"weekly"`, or `"monthly"`), rejecting symlinks and `flood_*.md` dumps.
    public func readLatestReport(subdir: String, maxBytes: Int = 262_144) -> LatestDigestDocument? {
        let trimmedSubdir = subdir.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedSubdir.isEmpty,
              !trimmedSubdir.contains("/"),
              !trimmedSubdir.contains("\\"),
              !trimmedSubdir.contains("..") else {
            return nil
        }
        let targetDir = assistantHome.appendingPathComponent(trimmedSubdir, isDirectory: true)
        let fm = FileManager.default
        guard fm.fileExists(atPath: targetDir.path) else { return nil }
        let resolvedDir = targetDir.resolvingSymlinksInPath().standardizedFileURL.path
        let dirPrefix = resolvedDir.hasSuffix("/") ? resolvedDir : resolvedDir + "/"
        guard let entries = try? fm.contentsOfDirectory(
            at: targetDir,
            includingPropertiesForKeys: [.isRegularFileKey, .isSymbolicLinkKey, .contentModificationDateKey],
            options: [.skipsHiddenFiles]
        ) else {
            return nil
        }

        var candidates: [(url: URL, filename: String, tier: Int, sortKey: String, mtime: TimeInterval)] = []
        for entry in entries {
            guard entry.pathExtension.lowercased() == "md" else { continue }
            let name = entry.lastPathComponent
            if name.lowercased().hasPrefix("flood_") { continue }
            guard let vals = try? entry.resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey, .contentModificationDateKey]),
                  vals.isRegularFile == true,
                  vals.isSymbolicLink != true else { continue }
            let resolvedEntry = entry.resolvingSymlinksInPath().standardizedFileURL.path
            guard resolvedEntry.hasPrefix(dirPrefix) else { continue }
            let (tier, sortKey) = Self.digestSortTierAndKey(filename: name)
            let mtime = (vals.contentModificationDate ?? .distantPast).timeIntervalSince1970
            candidates.append((entry, name, tier, sortKey, mtime))
        }

        // Strictly transitive lexicographic comparator on (tier ASC, sortKey DESC, filename DESC, mtime DESC).
        guard let latest = candidates.sorted(by: { lhs, rhs in
            if lhs.tier != rhs.tier { return lhs.tier < rhs.tier }
            if lhs.sortKey != rhs.sortKey { return lhs.sortKey > rhs.sortKey }
            if lhs.filename != rhs.filename { return lhs.filename > rhs.filename }
            return lhs.mtime > rhs.mtime
        }).first else {
            return nil
        }

        let safeLimit = max(1024, maxBytes)
        guard let handle = try? FileHandle(forReadingFrom: latest.url) else { return nil }
        defer { try? handle.close() }
        guard let raw = try? handle.read(upToCount: safeLimit + 1) else { return nil }

        let truncated = raw.count > safeLimit
        let slice = truncated ? Self.safeUtf8Prefix(raw, maxBytes: safeLimit) : raw
        let text = String(decoding: slice, as: UTF8.self)
        return LatestDigestDocument(
            filename: latest.filename,
            path: latest.url.path,
            markdown: text,
            modifiedAt: Date(timeIntervalSince1970: latest.mtime),
            truncated: truncated
        )
    }

    /// Reads all dashboard metrics and tables on a single read-only SQLite connection.
    public func readDashboardSnapshot(
        runLimit: Int = 50,
        invoiceLimit: Int = 100,
        runOffset: Int = 0,
        runTaskId: String? = nil,
        runStatus: String? = nil,
        notificationLimit: Int = 50,
        pendingLimit: Int = 50,
        itemLimit: Int = 300,
        promiseLimit: Int = 200,
        issueLimit: Int = 100,
        todayPrefix: String? = nil,
        monthPrefix: String? = nil
    ) throws -> DashboardSnapshot {
        let latestDigest = readLatestReport(subdir: "daily")
        let latestWeekly = readLatestReport(subdir: "weekly")
        let latestMonthly = readLatestReport(subdir: "monthly")
        guard FileManager.default.fileExists(atPath: databaseURL.path) else {
            return DashboardSnapshot(
                latestDigest: latestDigest,
                latestWeeklyReport: latestWeekly,
                latestMonthlyReport: latestMonthly
            )
        }

        let (defaultToday, defaultMonth) = Self.localTodayAndMonthPrefixes()
        let effectiveToday = todayPrefix ?? defaultToday
        let effectiveMonth = monthPrefix ?? defaultMonth

        return try withReadOnlyDB { db in
            let tables = try queryExistingTables(db)

            let runs = tables.contains("runs")
                ? try queryRuns(db: db, limit: runLimit, offset: runOffset, taskId: runTaskId, status: runStatus)
                : []
            let recentVoiceRuns = tables.contains("runs")
                ? try queryRuns(db: db, limit: 30, offset: 0, taskId: "pipeline_voice", status: nil)
                : []
            let invoiceJobs = tables.contains("invoice_jobs")
                ? try queryInvoiceJobs(db: db, status: nil, limit: invoiceLimit)
                : []
            let pendingSubmitJobs = tables.contains("invoice_jobs")
                ? try queryInvoiceJobs(db: db, status: "pending_submit", limit: min(max(1, invoiceLimit), 200))
                : []
            let invoiceSummary = tables.contains("invoice_jobs")
                ? try queryInvoiceSummary(db: db)
                : InvoiceSummaryCounts()
            let pendingQueue = tables.contains("pending_queue")
                ? try queryPendingQueue(db: db, limit: pendingLimit, offset: 0, status: nil)
                : []
            let queuedPendingCount = tables.contains("pending_queue")
                ? try querySingleInt(db: db, sql: "SELECT COUNT(*) FROM pending_queue WHERE status = 'queued'")
                : 0
            let notifications = tables.contains("notifications")
                ? try queryNotifications(db: db, limit: notificationLimit, offset: 0, status: nil)
                : []
            let cursors = tables.contains("cursors")
                ? try queryCursors(db: db)
                : [:]
            let items = tables.contains("items")
                ? try queryItems(db: db, limit: itemLimit)
                : []
            let openItemsCount = tables.contains("items")
                ? try querySingleInt(db: db, sql: "SELECT COUNT(*) FROM items WHERE status = 'open'")
                : 0
            let promises = tables.contains("promises")
                ? try queryPromises(db: db, limit: promiseLimit)
                : []
            let openPromisesCount = tables.contains("promises")
                ? try querySingleInt(db: db, sql: "SELECT COUNT(*) FROM promises WHERE status NOT IN ('done', 'cancelled')")
                : 0
            let recurringIssues = tables.contains("recurring_issues")
                ? try queryRecurringIssues(db: db, limit: issueLimit)
                : []
            let behaviorEpisodes = tables.contains("behavior_episodes")
                ? try queryBehaviorEpisodes(db: db, limit: 300)
                : []
            let personaRules = tables.contains("persona_rules")
                ? try queryPersonaRules(db: db, limit: 300)
                : []
            let personaMetrics = try readPersonaMetrics(db: db, tables: tables)
            let voiceprints = tables.contains("voiceprints")
                ? try queryVoiceprints(db: db, limit: 200)
                : []
            let voiceRecords = tables.contains("voice_records")
                ? try queryVoiceRecords(db: db, limit: 100)
                : []
            let llmTotals = try queryLlmCallTotals(
                db: db,
                tables: tables,
                todayPrefix: effectiveToday,
                monthPrefix: effectiveMonth
            )
            let whatsappSessions = tables.contains("events")
                ? try queryWhatsappSessions(db: db)
                : [:]

            return DashboardSnapshot(
                runs: runs,
                invoiceJobs: invoiceJobs,
                pendingQueue: pendingQueue,
                queuedPendingCount: queuedPendingCount,
                openItemsCount: openItemsCount,
                openPromisesCount: openPromisesCount,
                todayLlmCalls: llmTotals.daily,
                monthLlmCalls: llmTotals.monthly,
                todayLlmTokens: llmTotals.dailyTokens,
                whatsappSessions: whatsappSessions,
                cursors: cursors,
                notifications: notifications,
                invoiceSummary: invoiceSummary,
                pendingSubmitJobs: pendingSubmitJobs,
                items: items,
                promises: promises,
                recurringIssues: recurringIssues,
                latestDigest: latestDigest,
                latestWeeklyReport: latestWeekly,
                latestMonthlyReport: latestMonthly,
                behaviorEpisodes: behaviorEpisodes,
                personaRules: personaRules,
                personaMetrics: personaMetrics,
                voiceprints: voiceprints,
                voiceRecords: voiceRecords,
                recentVoiceRuns: recentVoiceRuns
            )
        }
    }

    public func readRuns(
        limit: Int = 50,
        offset: Int = 0,
        taskId: String? = nil,
        status: String? = nil
    ) throws -> [AssistantRun] {
        guard FileManager.default.fileExists(atPath: databaseURL.path) else {
            return []
        }
        return try withReadOnlyDB { db in
            try queryRuns(db: db, limit: limit, offset: offset, taskId: taskId, status: status)
        }
    }

    public func readVoiceRuns(limit: Int = 30) throws -> [AssistantRun] {
        try readRuns(limit: limit, offset: 0, taskId: "pipeline_voice", status: nil)
    }

    public func readNotifications(
        limit: Int = 50,
        offset: Int = 0,
        status: String? = nil
    ) throws -> [NotificationRecord] {
        guard FileManager.default.fileExists(atPath: databaseURL.path) else {
            return []
        }
        return try withReadOnlyDB { db in
            try queryNotifications(db: db, limit: limit, offset: offset, status: status)
        }
    }

    public func readPendingQueue(
        limit: Int = 50,
        offset: Int = 0,
        status: String? = "queued"
    ) throws -> [PendingQueueItem] {
        guard FileManager.default.fileExists(atPath: databaseURL.path) else {
            return []
        }
        return try withReadOnlyDB { db in
            try queryPendingQueue(db: db, limit: limit, offset: offset, status: status)
        }
    }

    public func readCursors() throws -> [String: CursorRecord] {
        guard FileManager.default.fileExists(atPath: databaseURL.path) else {
            return [:]
        }
        return try withReadOnlyDB { db in
            try queryCursors(db: db)
        }
    }

    public func readInvoiceSummary() throws -> InvoiceSummaryCounts {
        guard FileManager.default.fileExists(atPath: databaseURL.path) else {
            return InvoiceSummaryCounts()
        }
        return try withReadOnlyDB { db in
            try queryInvoiceSummary(db: db)
        }
    }

    public func readPendingSubmitInvoiceJobs(limit: Int = 50) throws -> [InvoiceJobRecord] {
        guard FileManager.default.fileExists(atPath: databaseURL.path) else {
            return []
        }
        return try withReadOnlyDB { db in
            try queryInvoiceJobs(db: db, status: "pending_submit", limit: limit)
        }
    }

    public func readLlmCallTotals(todayPrefix: String, monthPrefix: String) throws -> (daily: Int, monthly: Int) {
        guard FileManager.default.fileExists(atPath: databaseURL.path) else {
            return (0, 0)
        }
        return try withReadOnlyDB { db in
            let tables = try queryExistingTables(db)
            let totals = try queryLlmCallTotals(
                db: db,
                tables: tables,
                todayPrefix: todayPrefix,
                monthPrefix: monthPrefix
            )
            return (totals.daily, totals.monthly)
        }
    }

    public func readItems(limit: Int = 300) throws -> [ItemRecord] {
        guard FileManager.default.fileExists(atPath: databaseURL.path) else { return [] }
        return try withReadOnlyDB { db in
            let tables = try queryExistingTables(db)
            guard tables.contains("items") else { return [] }
            return try queryItems(db: db, limit: limit)
        }
    }

    public func readPromises(limit: Int = 200) throws -> [PromiseRecord] {
        guard FileManager.default.fileExists(atPath: databaseURL.path) else { return [] }
        return try withReadOnlyDB { db in
            let tables = try queryExistingTables(db)
            guard tables.contains("promises") else { return [] }
            return try queryPromises(db: db, limit: limit)
        }
    }

    public func readRecurringIssues(limit: Int = 100) throws -> [RecurringIssueRecord] {
        guard FileManager.default.fileExists(atPath: databaseURL.path) else { return [] }
        return try withReadOnlyDB { db in
            let tables = try queryExistingTables(db)
            guard tables.contains("recurring_issues") else { return [] }
            return try queryRecurringIssues(db: db, limit: limit)
        }
    }

    public func readBehaviorEpisodes(limit: Int = 300) throws -> [BehaviorEpisodeRecord] {
        guard FileManager.default.fileExists(atPath: databaseURL.path) else { return [] }
        return try withReadOnlyDB { db in
            let tables = try queryExistingTables(db)
            guard tables.contains("behavior_episodes") else { return [] }
            return try queryBehaviorEpisodes(db: db, limit: limit)
        }
    }

    public func readPersonaRules(limit: Int = 300) throws -> [PersonaRuleRecord] {
        guard FileManager.default.fileExists(atPath: databaseURL.path) else { return [] }
        return try withReadOnlyDB { db in
            let tables = try queryExistingTables(db)
            guard tables.contains("persona_rules") else { return [] }
            return try queryPersonaRules(db: db, limit: limit)
        }
    }

    public func readVoiceprints(limit: Int = 200) throws -> [VoiceprintRecord] {
        guard FileManager.default.fileExists(atPath: databaseURL.path) else { return [] }
        return try withReadOnlyDB { db in
            let tables = try queryExistingTables(db)
            guard tables.contains("voiceprints") else { return [] }
            return try queryVoiceprints(db: db, limit: limit)
        }
    }

    public func readVoiceRecords(limit: Int = 100) throws -> [VoiceTranscriptRecord] {
        guard FileManager.default.fileExists(atPath: databaseURL.path) else { return [] }
        return try withReadOnlyDB { db in
            let tables = try queryExistingTables(db)
            guard tables.contains("voice_records") else { return [] }
            return try queryVoiceRecords(db: db, limit: limit)
        }
    }

    public func readVoiceRecordDetail(recordId: Int64) throws -> VoiceTranscriptRecord? {
        guard FileManager.default.fileExists(atPath: databaseURL.path) else { return nil }
        return try withReadOnlyDB { db in
            let tables = try queryExistingTables(db)
            guard tables.contains("voice_records") else { return nil }
            return try queryVoiceRecordDetail(db: db, recordId: recordId)
        }
    }

    /// Searches voice record IDs server-side across metadata and heavy text/JSON columns
    /// using escaped parameterized `LIKE` so list queries stay lightweight.
    public func searchVoiceRecordIds(query: String, limit: Int = 200) throws -> Set<Int64> {
        let trimmed = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, FileManager.default.fileExists(atPath: databaseURL.path) else {
            return []
        }
        let safeLimit = max(1, min(limit, 500))
        let escaped = trimmed
            .replacingOccurrences(of: "\\", with: "\\\\")
            .replacingOccurrences(of: "%", with: "\\%")
            .replacingOccurrences(of: "_", with: "\\_")
        let pattern = "%\(escaped)%"

        return try withReadOnlyDB { db in
            let tables = try queryExistingTables(db)
            guard tables.contains("voice_records") else { return [] }
            let cols = try queryTableColumns(db, table: "voice_records")
            let candidateCols = [
                "filename",
                "display_filename",
                "summary_markdown",
                "transcript_text",
                "segments_json",
                "corrected_terms_json"
            ].filter { cols.contains($0) }
            guard !candidateCols.isEmpty else { return [] }
            let whereSql = candidateCols.map { "COALESCE(\($0), '') LIKE ? ESCAPE '\\'" }.joined(separator: " OR ")
            let createdExpr = colExpr(cols, "created_at")
            let sql = "SELECT id FROM voice_records WHERE \(whereSql) ORDER BY \(Self.rfc3339OrderDesc(createdExpr)), id DESC LIMIT ?"
            var stmt: OpaquePointer?
            guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
                throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
            }
            defer { sqlite3_finalize(stmt) }
            for idx in 1...candidateCols.count {
                bindText(stmt, index: Int32(idx), value: pattern)
            }
            sqlite3_bind_int(stmt, Int32(candidateCols.count + 1), Int32(safeLimit))

            var ids: Set<Int64> = []
            while true {
                let rc = sqlite3_step(stmt)
                if rc == SQLITE_ROW {
                    ids.insert(sqlite3_column_int64(stmt, 0))
                } else if rc == SQLITE_DONE {
                    break
                } else {
                    throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
                }
            }
            return ids
        }
    }

    // MARK: - Shared Single-Connection Query Helpers

    private func schemaCacheKey(_ db: OpaquePointer) -> String {
        let userVer = (try? querySingleInt(db: db, sql: "PRAGMA user_version")) ?? 0
        let schemaVer = (try? querySingleInt(db: db, sql: "PRAGMA schema_version")) ?? 0
        return "\(databaseURL.path)|\(userVer)|\(schemaVer)"
    }

    private func queryTableColumns(_ db: OpaquePointer, table: String) throws -> Set<String> {
        let key = schemaCacheKey(db)
        if let cached = schemaCache.cachedColumns(table: table, for: key) {
            return cached
        }
        let sql = "PRAGMA table_info(\(table))"
        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
        }
        defer { sqlite3_finalize(stmt) }

        var cols: Set<String> = []
        while true {
            let rc = sqlite3_step(stmt)
            if rc == SQLITE_ROW {
                cols.insert(colText(stmt, 1).lowercased())
            } else if rc == SQLITE_DONE {
                break
            } else {
                throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
            }
        }
        schemaCache.storeColumns(cols, table: table, for: key)
        return cols
    }

    private func colExpr(_ cols: Set<String>, _ name: String, fallback: String = "''") -> String {
        cols.contains(name) ? "COALESCE(\(name), \(fallback))" : fallback
    }

    /// Chronological RFC3339 descending order that handles mixed UTC (`Z`/`+00:00`) and local offsets (`+08:00`) accurately.
    private static func rfc3339OrderDesc(_ expr: String) -> String {
        "COALESCE(julianday(\(expr)), 0.0) DESC, \(expr) DESC"
    }

    private func queryItems(db: OpaquePointer, limit: Int) throws -> [ItemRecord] {
        let safeLimit = max(1, min(limit, 500))
        let cols = try queryTableColumns(db, table: "items")
        let priorityExpr = colExpr(cols, "priority", fallback: "'P2'")
        let statusExpr = colExpr(cols, "status", fallback: "'open'")
        let occurredExpr = colExpr(cols, "occurred_at")
        let sql = """
        SELECT
            id,
            \(colExpr(cols, "channel")),
            \(colExpr(cols, "chat_id")),
            \(priorityExpr),
            \(colExpr(cols, "kind", fallback: "'action'")),
            \(colExpr(cols, "relation")),
            \(colExpr(cols, "title")),
            \(colExpr(cols, "summary")),
            \(colExpr(cols, "source_ref")),
            \(statusExpr),
            \(occurredExpr),
            \(colExpr(cols, "created_at")),
            \(colExpr(cols, "updated_at")),
            \(colExpr(cols, "entity")),
            \(colExpr(cols, "action_needed")),
            \(colExpr(cols, "owner")),
            \(colExpr(cols, "due")),
            \(colExpr(cols, "resolution_note")),
            \(colExpr(cols, "snoozed_until"))
        FROM items
        ORDER BY
            CASE WHEN \(statusExpr) = 'open' THEN 0 WHEN \(statusExpr) = 'done' THEN 1 ELSE 2 END,
            CASE \(priorityExpr) WHEN 'P0' THEN 0 WHEN 'P1' THEN 1 WHEN 'P2' THEN 2 WHEN 'P3' THEN 3 ELSE 4 END,
            \(Self.rfc3339OrderDesc(occurredExpr)),
            id DESC
        LIMIT ?
        """
        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
        }
        defer { sqlite3_finalize(stmt) }
        sqlite3_bind_int(stmt, 1, Int32(safeLimit))

        var rows: [ItemRecord] = []
        while true {
            let rc = sqlite3_step(stmt)
            if rc == SQLITE_ROW {
                rows.append(
                    ItemRecord(
                        id: sqlite3_column_int64(stmt, 0),
                        channel: colText(stmt, 1),
                        chatId: colText(stmt, 2),
                        priority: colText(stmt, 3),
                        kind: colText(stmt, 4),
                        relation: colText(stmt, 5),
                        title: colText(stmt, 6),
                        summary: colText(stmt, 7),
                        sourceRef: colText(stmt, 8),
                        status: colText(stmt, 9),
                        occurredAt: colText(stmt, 10),
                        createdAt: colText(stmt, 11),
                        updatedAt: colText(stmt, 12),
                        entity: colText(stmt, 13),
                        actionNeeded: colText(stmt, 14),
                        owner: colText(stmt, 15),
                        due: colText(stmt, 16),
                        resolutionNote: colText(stmt, 17),
                        snoozedUntil: colText(stmt, 18)
                    )
                )
            } else if rc == SQLITE_DONE {
                break
            } else {
                throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
            }
        }
        return rows
    }

    private func queryPromises(db: OpaquePointer, limit: Int) throws -> [PromiseRecord] {
        let safeLimit = max(1, min(limit, 500))
        let cols = try queryTableColumns(db, table: "promises")
        let statusExpr = colExpr(cols, "status", fallback: "'todo'")
        let dueExpr = colExpr(cols, "due")
        let updatedExpr = colExpr(cols, "updated_at")
        let sql = """
        SELECT
            id,
            \(colExpr(cols, "direction", fallback: "'i_owe'")),
            \(statusExpr),
            \(colExpr(cols, "text")),
            \(colExpr(cols, "counterpart")),
            \(colExpr(cols, "owner")),
            \(dueExpr),
            \(colExpr(cols, "source_ref")),
            \(colExpr(cols, "created_at")),
            \(updatedExpr),
            \(colExpr(cols, "resolution_note"))
        FROM promises
        ORDER BY
            CASE WHEN \(statusExpr) NOT IN ('done', 'cancelled') THEN 0 ELSE 1 END,
            CASE WHEN \(statusExpr) = 'overdue' THEN 0 ELSE 1 END,
            CASE WHEN \(dueExpr) != '' THEN 0 ELSE 1 END,
            \(dueExpr) ASC,
            \(Self.rfc3339OrderDesc(updatedExpr)),
            id DESC
        LIMIT ?
        """
        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
        }
        defer { sqlite3_finalize(stmt) }
        sqlite3_bind_int(stmt, 1, Int32(safeLimit))

        var rows: [PromiseRecord] = []
        while true {
            let rc = sqlite3_step(stmt)
            if rc == SQLITE_ROW {
                rows.append(
                    PromiseRecord(
                        id: sqlite3_column_int64(stmt, 0),
                        direction: colText(stmt, 1),
                        status: colText(stmt, 2),
                        text: colText(stmt, 3),
                        counterpart: colText(stmt, 4),
                        owner: colText(stmt, 5),
                        due: colText(stmt, 6),
                        sourceRef: colText(stmt, 7),
                        createdAt: colText(stmt, 8),
                        updatedAt: colText(stmt, 9),
                        resolutionNote: colText(stmt, 10)
                    )
                )
            } else if rc == SQLITE_DONE {
                break
            } else {
                throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
            }
        }
        return rows
    }

    private func queryRecurringIssues(db: OpaquePointer, limit: Int) throws -> [RecurringIssueRecord] {
        let safeLimit = max(1, min(limit, 300))
        let cols = try queryTableColumns(db, table: "recurring_issues")
        let countExpr = colExpr(cols, "occurrence_count", fallback: "1")
        let lastSeenExpr = colExpr(cols, "last_seen_at")
        let sql = """
        SELECT
            id,
            \(colExpr(cols, "bucket")),
            \(colExpr(cols, "model_or_vendor")),
            \(colExpr(cols, "symptom")),
            \(colExpr(cols, "root_cause_or_fix")),
            \(countExpr),
            \(lastSeenExpr),
            \(colExpr(cols, "source_ref"))
        FROM recurring_issues
        ORDER BY \(countExpr) DESC, \(Self.rfc3339OrderDesc(lastSeenExpr)), id DESC
        LIMIT ?
        """
        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
        }
        defer { sqlite3_finalize(stmt) }
        sqlite3_bind_int(stmt, 1, Int32(safeLimit))

        var rows: [RecurringIssueRecord] = []
        while true {
            let rc = sqlite3_step(stmt)
            if rc == SQLITE_ROW {
                rows.append(
                    RecurringIssueRecord(
                        id: sqlite3_column_int64(stmt, 0),
                        bucket: colText(stmt, 1),
                        modelOrVendor: colText(stmt, 2),
                        symptom: colText(stmt, 3),
                        rootCauseOrFix: colText(stmt, 4),
                        occurrenceCount: Int(sqlite3_column_int(stmt, 5)),
                        lastSeenAt: colText(stmt, 6),
                        sourceRef: colText(stmt, 7)
                    )
                )
            } else if rc == SQLITE_DONE {
                break
            } else {
                throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
            }
        }
        return rows
    }

    private func readPersonaMetrics(db: OpaquePointer, tables: Set<String>) throws -> PersonaMetricsSnapshot {
        var totalEpisodes = 0
        var draftReplyCount = 0
        var directAdoptCount = 0
        var editDistanceSampleCount = 0
        var avgEditDistanceRatio = 0.0
        var episodesByBucket: [String: Int] = [:]

        if tables.contains("behavior_episodes") {
            let cols = try queryTableColumns(db, table: "behavior_episodes")
            let aiDraftExpr = colExpr(cols, "ai_draft")
            let actionExpr = colExpr(cols, "user_action")
            let bucketExpr = colExpr(cols, "audience_bucket")
            let ratioExpr = cols.contains("edit_distance_ratio") ? "edit_distance_ratio" : "NULL"
            let isDraftReply = "TRIM(\(aiDraftExpr)) != '' AND LOWER(\(actionExpr)) = 'reply'"
            let hasRatio = "\(isDraftReply) AND \(ratioExpr) IS NOT NULL"

            let aggSQL = """
            SELECT
                COUNT(*),
                COALESCE(SUM(CASE WHEN \(isDraftReply) THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN \(hasRatio) AND \(ratioExpr) <= 0.15 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN \(hasRatio) THEN 1 ELSE 0 END), 0),
                COALESCE(AVG(CASE WHEN \(hasRatio) THEN MIN(MAX(\(ratioExpr), 0.0), 1.0) END), 0.0)
            FROM behavior_episodes
            """
            var aggStmt: OpaquePointer?
            guard sqlite3_prepare_v2(db, aggSQL, -1, &aggStmt, nil) == SQLITE_OK, let aggStmt else {
                throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
            }
            defer { sqlite3_finalize(aggStmt) }
            let rc = sqlite3_step(aggStmt)
            if rc == SQLITE_ROW {
                totalEpisodes = Int(sqlite3_column_int64(aggStmt, 0))
                draftReplyCount = Int(sqlite3_column_int64(aggStmt, 1))
                directAdoptCount = Int(sqlite3_column_int64(aggStmt, 2))
                editDistanceSampleCount = Int(sqlite3_column_int64(aggStmt, 3))
                avgEditDistanceRatio = sqlite3_column_type(aggStmt, 4) == SQLITE_NULL
                    ? 0.0
                    : sqlite3_column_double(aggStmt, 4)
            } else if rc != SQLITE_DONE {
                throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
            }

            let bucketSQL = """
            SELECT LOWER(TRIM(\(bucketExpr))), COUNT(*)
            FROM behavior_episodes
            WHERE TRIM(\(bucketExpr)) != ''
            GROUP BY LOWER(TRIM(\(bucketExpr)))
            """
            var bucketStmt: OpaquePointer?
            guard sqlite3_prepare_v2(db, bucketSQL, -1, &bucketStmt, nil) == SQLITE_OK, let bucketStmt else {
                throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
            }
            defer { sqlite3_finalize(bucketStmt) }
            while true {
                let brc = sqlite3_step(bucketStmt)
                if brc == SQLITE_ROW {
                    let bucket = colText(bucketStmt, 0)
                    let count = Int(sqlite3_column_int64(bucketStmt, 1))
                    if !bucket.isEmpty {
                        episodesByBucket[bucket] = count
                    }
                } else if brc == SQLITE_DONE {
                    break
                } else {
                    throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
                }
            }
        }

        var confirmedRulesCount = 0
        var candidateRulesCount = 0
        if tables.contains("persona_rules") {
            let cols = try queryTableColumns(db, table: "persona_rules")
            let statusExpr = colExpr(cols, "status", fallback: "'candidate'")
            let ruleSQL = """
            SELECT
                COALESCE(SUM(CASE WHEN \(statusExpr) = 'confirmed' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN \(statusExpr) = 'candidate' THEN 1 ELSE 0 END), 0)
            FROM persona_rules
            """
            var ruleStmt: OpaquePointer?
            guard sqlite3_prepare_v2(db, ruleSQL, -1, &ruleStmt, nil) == SQLITE_OK, let ruleStmt else {
                throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
            }
            defer { sqlite3_finalize(ruleStmt) }
            let rrc = sqlite3_step(ruleStmt)
            if rrc == SQLITE_ROW {
                confirmedRulesCount = Int(sqlite3_column_int64(ruleStmt, 0))
                candidateRulesCount = Int(sqlite3_column_int64(ruleStmt, 1))
            } else if rrc != SQLITE_DONE {
                throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
            }
        }

        let directAdoptRate = draftReplyCount > 0
            ? Double(directAdoptCount) / Double(draftReplyCount)
            : 0.0

        return PersonaMetricsSnapshot(
            totalEpisodes: totalEpisodes,
            draftReplyCount: draftReplyCount,
            directAdoptCount: directAdoptCount,
            directAdoptRate: directAdoptRate,
            avgEditDistanceRatio: avgEditDistanceRatio,
            editDistanceSampleCount: editDistanceSampleCount,
            confirmedRulesCount: confirmedRulesCount,
            candidateRulesCount: candidateRulesCount,
            episodesByBucket: episodesByBucket
        )
    }

    private func queryBehaviorEpisodes(db: OpaquePointer, limit: Int) throws -> [BehaviorEpisodeRecord] {
        let safeLimit = max(1, min(limit, 500))
        let cols = try queryTableColumns(db, table: "behavior_episodes")
        let itemIdExpr = cols.contains("item_id") ? "item_id" : "NULL"
        let editRatioExpr = cols.contains("edit_distance_ratio") ? "edit_distance_ratio" : "NULL"
        let createdExpr = colExpr(cols, "created_at")
        let sql = """
        SELECT
            id,
            \(itemIdExpr),
            \(colExpr(cols, "channel")),
            \(colExpr(cols, "chat_id")),
            \(colExpr(cols, "audience_bucket")),
            \(colExpr(cols, "topic_bucket")),
            \(colExpr(cols, "context_summary")),
            \(colExpr(cols, "ai_draft")),
            \(colExpr(cols, "user_action")),
            \(colExpr(cols, "user_reply")),
            \(colExpr(cols, "delegate_to")),
            \(colExpr(cols, "outcome")),
            \(editRatioExpr),
            \(colExpr(cols, "provenance")),
            \(colExpr(cols, "source_ref")),
            \(colExpr(cols, "dedup_key")),
            \(createdExpr),
            \(colExpr(cols, "updated_at"))
        FROM behavior_episodes
        ORDER BY \(Self.rfc3339OrderDesc(createdExpr)), id DESC
        LIMIT ?
        """
        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
        }
        defer { sqlite3_finalize(stmt) }
        sqlite3_bind_int(stmt, 1, Int32(safeLimit))

        var rows: [BehaviorEpisodeRecord] = []
        while true {
            let rc = sqlite3_step(stmt)
            if rc == SQLITE_ROW {
                let itemId: Int64? = sqlite3_column_type(stmt, 1) == SQLITE_NULL ? nil : sqlite3_column_int64(stmt, 1)
                let editRatio: Double? = sqlite3_column_type(stmt, 12) == SQLITE_NULL ? nil : sqlite3_column_double(stmt, 12)
                rows.append(
                    BehaviorEpisodeRecord(
                        id: sqlite3_column_int64(stmt, 0),
                        itemId: itemId,
                        channel: colText(stmt, 2),
                        chatId: colText(stmt, 3),
                        audienceBucket: colText(stmt, 4),
                        topicBucket: colText(stmt, 5),
                        contextSummary: colText(stmt, 6),
                        aiDraft: colText(stmt, 7),
                        userAction: colText(stmt, 8),
                        userReply: colText(stmt, 9),
                        delegateTo: colText(stmt, 10),
                        outcome: colText(stmt, 11),
                        editDistanceRatio: editRatio,
                        provenance: colText(stmt, 13),
                        sourceRef: colText(stmt, 14),
                        dedupKey: colText(stmt, 15),
                        createdAt: colText(stmt, 16),
                        updatedAt: colText(stmt, 17)
                    )
                )
            } else if rc == SQLITE_DONE {
                break
            } else {
                throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
            }
        }
        return rows
    }

    private func queryPersonaRules(db: OpaquePointer, limit: Int) throws -> [PersonaRuleRecord] {
        let safeLimit = max(1, min(limit, 500))
        let cols = try queryTableColumns(db, table: "persona_rules")
        let statusExpr = colExpr(cols, "status", fallback: "'candidate'")
        let evidenceExpr = colExpr(cols, "evidence_count", fallback: "0")
        let updatedExpr = colExpr(cols, "updated_at")
        let sql = """
        SELECT
            id,
            \(colExpr(cols, "audience_bucket", fallback: "'all'")),
            \(colExpr(cols, "category", fallback: "'decision'")),
            \(colExpr(cols, "rule_text")),
            \(evidenceExpr),
            \(statusExpr),
            \(colExpr(cols, "source_note")),
            \(colExpr(cols, "created_at")),
            \(updatedExpr)
        FROM persona_rules
        ORDER BY
            CASE \(statusExpr)
                WHEN 'candidate' THEN 0
                WHEN 'confirmed' THEN 1
                WHEN 'disabled' THEN 2
                WHEN 'rejected' THEN 3
                ELSE 4
            END,
            \(evidenceExpr) DESC,
            \(Self.rfc3339OrderDesc(updatedExpr)),
            id DESC
        LIMIT ?
        """
        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
        }
        defer { sqlite3_finalize(stmt) }
        sqlite3_bind_int(stmt, 1, Int32(safeLimit))

        var rows: [PersonaRuleRecord] = []
        while true {
            let rc = sqlite3_step(stmt)
            if rc == SQLITE_ROW {
                rows.append(
                    PersonaRuleRecord(
                        id: sqlite3_column_int64(stmt, 0),
                        audienceBucket: colText(stmt, 1),
                        category: colText(stmt, 2),
                        ruleText: colText(stmt, 3),
                        evidenceCount: Int(sqlite3_column_int(stmt, 4)),
                        status: colText(stmt, 5),
                        sourceNote: colText(stmt, 6),
                        createdAt: colText(stmt, 7),
                        updatedAt: colText(stmt, 8)
                    )
                )
            } else if rc == SQLITE_DONE {
                break
            } else {
                throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
            }
        }
        return rows
    }

    private static func digestSortTierAndKey(filename: String) -> (tier: Int, sortKey: String) {
        let lower = filename.lowercased()
        // Tier 0: canonical report filenames (YYYY-MM-DD.md, YYYY-WXX.md, YYYY-MM.md)
        if lower.hasSuffix(".md") {
            let stem = String(filename.dropLast(3))
            if isCanonicalReportStem(stem) {
                return (0, stem)
            }
        }
        // Tier 1: dry-run report filenames (dry_run_YYYY-MM-DD.md, dry_run_YYYY-WXX.md, dry_run_YYYY-MM.md)
        if lower.hasPrefix("dry_run_") && lower.hasSuffix(".md") {
            let tail = String(filename.dropFirst(8).dropLast(3))
            if isCanonicalReportStem(tail) {
                return (1, tail)
            }
        }
        // Tier 2: any other non-flood markdown file
        return (2, filename)
    }

    private static func isCanonicalReportStem(_ stem: String) -> Bool {
        let chars = Array(stem)
        // YYYY-MM-DD
        if chars.count == 10 {
            return hasDatePrefix(stem)
        }
        // YYYY-WXX
        if chars.count == 8 {
            return chars[0].isNumber && chars[1].isNumber && chars[2].isNumber && chars[3].isNumber
                && chars[4] == "-" && (chars[5] == "W" || chars[5] == "w")
                && chars[6].isNumber && chars[7].isNumber
        }
        // YYYY-MM
        if chars.count == 7 {
            return chars[0].isNumber && chars[1].isNumber && chars[2].isNumber && chars[3].isNumber
                && chars[4] == "-" && chars[5].isNumber && chars[6].isNumber
        }
        return false
    }

    private static func hasDatePrefix(_ filename: String) -> Bool {
        let chars = Array(filename)
        guard chars.count >= 10 else { return false }
        return chars[0].isNumber && chars[1].isNumber && chars[2].isNumber && chars[3].isNumber
            && chars[4] == "-" && chars[5].isNumber && chars[6].isNumber
            && chars[7] == "-" && chars[8].isNumber && chars[9].isNumber
    }

    private static func safeUtf8Prefix(_ data: Data, maxBytes: Int) -> Data {
        guard data.count > maxBytes else { return data }
        let start = data.startIndex
        var end = maxBytes
        // Step back past trailing UTF-8 continuation bytes (10xxxxxx) to locate the leading byte.
        while end > 0 && (data[start + end - 1] & 0xC0) == 0x80 {
            end -= 1
        }
        guard end > 0 else { return Data() }
        let leadIdx = end - 1
        let lead = data[start + leadIdx]
        let seqLen: Int
        if (lead & 0x80) == 0 { seqLen = 1 }
        else if (lead & 0xE0) == 0xC0 { seqLen = 2 }
        else if (lead & 0xF0) == 0xE0 { seqLen = 3 }
        else if (lead & 0xF8) == 0xF0 { seqLen = 4 }
        else { seqLen = 1 }

        let safeLen = (leadIdx + seqLen <= maxBytes) ? (leadIdx + seqLen) : leadIdx
        return data.prefix(max(0, safeLen))
    }

    private func queryExistingTables(_ db: OpaquePointer) throws -> Set<String> {
        let key = schemaCacheKey(db)
        if let cached = schemaCache.cachedTables(for: key) {
            return cached
        }
        let sql = "SELECT name FROM sqlite_master WHERE type = 'table'"
        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
        }
        defer { sqlite3_finalize(stmt) }

        var names: Set<String> = []
        while true {
            let rc = sqlite3_step(stmt)
            if rc == SQLITE_ROW {
                names.insert(colText(stmt, 0))
            } else if rc == SQLITE_DONE {
                break
            } else {
                throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
            }
        }
        schemaCache.storeTables(names, for: key)
        return names
    }

    private func querySingleInt(db: OpaquePointer, sql: String) throws -> Int {
        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
        }
        defer { sqlite3_finalize(stmt) }

        let rc = sqlite3_step(stmt)
        if rc == SQLITE_ROW {
            return Int(sqlite3_column_int64(stmt, 0))
        } else if rc == SQLITE_DONE {
            return 0
        } else {
            throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
        }
    }

    private func queryRuns(
        db: OpaquePointer,
        limit: Int,
        offset: Int,
        taskId: String?,
        status: String?
    ) throws -> [AssistantRun] {
        let safeLimit = max(1, min(limit, 200))
        let safeOffset = max(0, offset)

        var clauses: [String] = []
        var binds: [String] = []
        if let taskId, !taskId.isEmpty {
            clauses.append("task_id = ?")
            binds.append(taskId)
        }
        if let status, !status.isEmpty {
            clauses.append("status = ?")
            binds.append(status)
        }
        let cols = try queryTableColumns(db, table: "runs")
        let whereSql = clauses.isEmpty ? "" : "WHERE " + clauses.joined(separator: " AND ")
        let sql = """
        SELECT id,
               \(colExpr(cols, "task_id")),
               \(colExpr(cols, "started_at")),
               \(colExpr(cols, "finished_at")),
               \(colExpr(cols, "duration_ms", fallback: "0")),
               \(colExpr(cols, "exit_code", fallback: "0")),
               \(colExpr(cols, "status", fallback: "'ok'")),
               \(colExpr(cols, "coverage_range")),
               \(colExpr(cols, "fetched_count", fallback: "0")),
               \(colExpr(cols, "inserted_count", fallback: "0")),
               \(colExpr(cols, "skipped_count", fallback: "0")),
               \(colExpr(cols, "redacted_count", fallback: "0")),
               \(colExpr(cols, "llm_calls", fallback: "0")),
               \(colExpr(cols, "est_tokens", fallback: "0")),
               \(colExpr(cols, "error_summary"))
        FROM runs
        \(whereSql)
        ORDER BY id DESC
        LIMIT ? OFFSET ?
        """
        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
        }
        defer { sqlite3_finalize(stmt) }

        var idx: Int32 = 1
        for value in binds {
            bindText(stmt, index: idx, value: value)
            idx += 1
        }
        sqlite3_bind_int(stmt, idx, Int32(safeLimit))
        sqlite3_bind_int(stmt, idx + 1, Int32(safeOffset))

        var rows: [AssistantRun] = []
        while true {
            let rc = sqlite3_step(stmt)
            if rc == SQLITE_ROW {
                rows.append(
                    AssistantRun(
                        id: sqlite3_column_int64(stmt, 0),
                        taskId: colText(stmt, 1),
                        startedAt: colText(stmt, 2),
                        finishedAt: colText(stmt, 3),
                        durationMs: sqlite3_column_int64(stmt, 4),
                        exitCode: Int(sqlite3_column_int(stmt, 5)),
                        status: colText(stmt, 6),
                        coverageRange: colText(stmt, 7),
                        fetchedCount: Int(sqlite3_column_int(stmt, 8)),
                        insertedCount: Int(sqlite3_column_int(stmt, 9)),
                        skippedCount: Int(sqlite3_column_int(stmt, 10)),
                        redactedCount: Int(sqlite3_column_int(stmt, 11)),
                        llmCalls: Int(sqlite3_column_int(stmt, 12)),
                        estTokens: Int(sqlite3_column_int(stmt, 13)),
                        errorSummary: colText(stmt, 14)
                    )
                )
            } else if rc == SQLITE_DONE {
                break
            } else {
                throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
            }
        }
        return rows
    }

    private func queryNotifications(
        db: OpaquePointer,
        limit: Int,
        offset: Int,
        status: String?
    ) throws -> [NotificationRecord] {
        let safeLimit = max(1, min(limit, 200))
        let safeOffset = max(0, offset)
        let cols = try queryTableColumns(db, table: "notifications")
        let whereSql = (status?.isEmpty == false) ? "WHERE status = ?" : ""
        let sql = """
        SELECT id,
               \(colExpr(cols, "dedup_key")),
               \(colExpr(cols, "channel")),
               \(colExpr(cols, "priority")),
               \(colExpr(cols, "title")),
               \(colExpr(cols, "body_summary")),
               \(colExpr(cols, "open_message_id")),
               \(colExpr(cols, "status")),
               \(colExpr(cols, "created_at")),
               \(colExpr(cols, "updated_at"))
        FROM notifications
        \(whereSql)
        ORDER BY id DESC
        LIMIT ? OFFSET ?
        """
        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
        }
        defer { sqlite3_finalize(stmt) }

        var idx: Int32 = 1
        if let status, !status.isEmpty {
            bindText(stmt, index: idx, value: status)
            idx += 1
        }
        sqlite3_bind_int(stmt, idx, Int32(safeLimit))
        sqlite3_bind_int(stmt, idx + 1, Int32(safeOffset))

        var rows: [NotificationRecord] = []
        while true {
            let rc = sqlite3_step(stmt)
            if rc == SQLITE_ROW {
                rows.append(
                    NotificationRecord(
                        id: sqlite3_column_int64(stmt, 0),
                        dedupKey: colText(stmt, 1),
                        channel: colText(stmt, 2),
                        priority: colText(stmt, 3),
                        title: colText(stmt, 4),
                        bodySummary: colText(stmt, 5),
                        openMessageId: colText(stmt, 6),
                        status: colText(stmt, 7),
                        createdAt: colText(stmt, 8),
                        updatedAt: colText(stmt, 9)
                    )
                )
            } else if rc == SQLITE_DONE {
                break
            } else {
                throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
            }
        }
        return rows
    }

    private func queryPendingQueue(
        db: OpaquePointer,
        limit: Int,
        offset: Int,
        status: String?
    ) throws -> [PendingQueueItem] {
        let safeLimit = max(1, min(limit, 200))
        let safeOffset = max(0, offset)
        let cols = try queryTableColumns(db, table: "pending_queue")
        let whereSql = (status?.isEmpty == false) ? "WHERE status = ?" : ""
        let sql = """
        SELECT id,
               \(colExpr(cols, "dedup_key")),
               \(colExpr(cols, "priority")),
               \(colExpr(cols, "title")),
               \(colExpr(cols, "payload_json", fallback: "'{}'")),
               \(colExpr(cols, "available_after")),
               \(colExpr(cols, "status", fallback: "'queued'")),
               \(colExpr(cols, "created_at")),
               \(colExpr(cols, "updated_at"))
        FROM pending_queue
        \(whereSql)
        ORDER BY CASE WHEN status = 'queued' THEN 0 ELSE 1 END, id DESC
        LIMIT ? OFFSET ?
        """
        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
        }
        defer { sqlite3_finalize(stmt) }

        var idx: Int32 = 1
        if let status, !status.isEmpty {
            bindText(stmt, index: idx, value: status)
            idx += 1
        }
        sqlite3_bind_int(stmt, idx, Int32(safeLimit))
        sqlite3_bind_int(stmt, idx + 1, Int32(safeOffset))

        var rows: [PendingQueueItem] = []
        while true {
            let rc = sqlite3_step(stmt)
            if rc == SQLITE_ROW {
                rows.append(
                    PendingQueueItem(
                        id: sqlite3_column_int64(stmt, 0),
                        dedupKey: colText(stmt, 1),
                        priority: colText(stmt, 2),
                        title: colText(stmt, 3),
                        payloadJson: colText(stmt, 4),
                        availableAfter: colText(stmt, 5),
                        status: colText(stmt, 6),
                        createdAt: colText(stmt, 7),
                        updatedAt: colText(stmt, 8)
                    )
                )
            } else if rc == SQLITE_DONE {
                break
            } else {
                throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
            }
        }
        return rows
    }

    private func queryCursors(db: OpaquePointer) throws -> [String: CursorRecord] {
        let cols = try queryTableColumns(db, table: "cursors")
        let sql = """
        SELECT \(colExpr(cols, "source_key")),
               \(colExpr(cols, "latest_event_at")),
               \(colExpr(cols, "source_updated_at")),
               \(colExpr(cols, "last_ok_fetched_at")),
               \(colExpr(cols, "last_ok_cursor")),
               \(colExpr(cols, "processed_cursor")),
               \(colExpr(cols, "writeback_status")),
               \(colExpr(cols, "last_err")),
               \(colExpr(cols, "consecutive_fails", fallback: "0"))
        FROM cursors
        """
        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
        }
        defer { sqlite3_finalize(stmt) }

        var map: [String: CursorRecord] = [:]
        while true {
            let rc = sqlite3_step(stmt)
            if rc == SQLITE_ROW {
                let key = colText(stmt, 0)
                map[key] = CursorRecord(
                    sourceKey: key,
                    latestEventAt: colText(stmt, 1),
                    sourceUpdatedAt: colText(stmt, 2),
                    lastOkFetchedAt: colText(stmt, 3),
                    lastOkCursor: colText(stmt, 4),
                    processedCursor: colText(stmt, 5),
                    writebackStatus: colText(stmt, 6),
                    lastErr: colText(stmt, 7),
                    consecutiveFails: Int(sqlite3_column_int(stmt, 8))
                )
            } else if rc == SQLITE_DONE {
                break
            } else {
                throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
            }
        }
        return map
    }

    private func queryInvoiceSummary(db: OpaquePointer) throws -> InvoiceSummaryCounts {
        let sql = """
        SELECT
            COALESCE(SUM(CASE WHEN status IN ('classified_pending', 'card_sent', 'archived_excel', 'pending_submit') THEN 1 ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN status = 'pending_submit' THEN 1 ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN status = 'classified_pending' THEN 1 ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN status = 'card_sent' THEN 1 ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN excel_writeback_status = 'deferred_locked' THEN 1 ELSE 0 END), 0)
        FROM invoice_jobs
        """
        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
        }
        defer { sqlite3_finalize(stmt) }

        guard sqlite3_step(stmt) == SQLITE_ROW else {
            return InvoiceSummaryCounts()
        }
        return InvoiceSummaryCounts(
            totalActive: Int(sqlite3_column_int(stmt, 0)),
            pendingSubmit: Int(sqlite3_column_int(stmt, 1)),
            classifiedPending: Int(sqlite3_column_int(stmt, 2)),
            cardSent: Int(sqlite3_column_int(stmt, 3)),
            deferredLocked: Int(sqlite3_column_int(stmt, 4))
        )
    }

    private func queryInvoiceJobs(
        db: OpaquePointer,
        status: String?,
        limit: Int
    ) throws -> [InvoiceJobRecord] {
        let safeLimit = max(1, min(limit, 500))
        let cols = try queryTableColumns(db, table: "invoice_jobs")
        let whereSql = (status?.isEmpty == false) ? "WHERE status = ?" : ""
        let reimburseExpr = cols.contains("reimburse_mode") ? "reimburse_mode" : "NULL"
        let amountExpr = cols.contains("amount_cents") ? "amount_cents" : "NULL"
        let sql = """
        SELECT id,
               \(colExpr(cols, "source_sha256")),
               \(colExpr(cols, "item_index", fallback: "0")),
               \(colExpr(cols, "invoice_code")),
               \(colExpr(cols, "invoice_number")),
               \(colExpr(cols, "invoice_date")),
               \(colExpr(cols, "doc_kind")),
               \(reimburseExpr),
               \(colExpr(cols, "expense_type")),
               \(colExpr(cols, "expense_content")),
               \(colExpr(cols, "buyer_name")),
               \(colExpr(cols, "seller_name")),
               \(amountExpr),
               \(colExpr(cols, "currency", fallback: "'CNY'")),
               \(colExpr(cols, "status")),
               \(colExpr(cols, "approval_instance_code")),
               \(colExpr(cols, "error_msg")),
               \(colExpr(cols, "created_at")),
               \(colExpr(cols, "updated_at"))
        FROM invoice_jobs
        \(whereSql)
        ORDER BY id DESC
        LIMIT ?
        """
        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
        }
        defer { sqlite3_finalize(stmt) }

        var idx: Int32 = 1
        if let status, !status.isEmpty {
            bindText(stmt, index: idx, value: status)
            idx += 1
        }
        sqlite3_bind_int(stmt, idx, Int32(safeLimit))

        var rows: [InvoiceJobRecord] = []
        while true {
            let rc = sqlite3_step(stmt)
            if rc == SQLITE_ROW {
                let reimburseMode: String? = sqlite3_column_type(stmt, 7) == SQLITE_NULL ? nil : colText(stmt, 7)
                let amountCents: Int64? = sqlite3_column_type(stmt, 12) == SQLITE_NULL ? nil : sqlite3_column_int64(stmt, 12)
                rows.append(
                    InvoiceJobRecord(
                        id: sqlite3_column_int64(stmt, 0),
                        sourceSha256: colText(stmt, 1),
                        itemIndex: Int(sqlite3_column_int(stmt, 2)),
                        invoiceCode: colText(stmt, 3),
                        invoiceNumber: colText(stmt, 4),
                        invoiceDate: colText(stmt, 5),
                        docKind: colText(stmt, 6),
                        reimburseMode: reimburseMode,
                        expenseType: colText(stmt, 8),
                        expenseContent: colText(stmt, 9),
                        buyerName: colText(stmt, 10),
                        sellerName: colText(stmt, 11),
                        amountCents: amountCents,
                        currency: colText(stmt, 13),
                        status: colText(stmt, 14),
                        approvalInstanceCode: colText(stmt, 15),
                        errorMsg: colText(stmt, 16),
                        createdAt: colText(stmt, 17),
                        updatedAt: colText(stmt, 18)
                    )
                )
            } else if rc == SQLITE_DONE {
                break
            } else {
                throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
            }
        }
        return rows
    }

    private func queryLlmCallTotals(
        db: OpaquePointer,
        tables: Set<String>,
        todayPrefix: String,
        monthPrefix: String
    ) throws -> (daily: Int, monthly: Int, dailyTokens: Int) {
        var runsDaily = 0
        var runsMonthly = 0
        var runsDailyTokens = 0
        let (dayStart, dayEnd, monthStart, monthEnd) = Self.isoHalfOpenRanges(todayPrefix: todayPrefix, monthPrefix: monthPrefix)
        if tables.contains("runs") {
            let sql = """
            SELECT
                COALESCE(SUM(CASE WHEN started_at >= ?1 AND started_at < ?2 THEN llm_calls ELSE 0 END), 0),
                COALESCE(SUM(llm_calls), 0),
                COALESCE(SUM(CASE WHEN started_at >= ?1 AND started_at < ?2 AND est_tokens > 0 THEN est_tokens ELSE 0 END), 0)
            FROM runs
            WHERE started_at >= ?3 AND started_at < ?4
            """
            var stmt: OpaquePointer?
            guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
                throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
            }
            defer { sqlite3_finalize(stmt) }
            bindText(stmt, index: 1, value: dayStart)
            bindText(stmt, index: 2, value: dayEnd)
            bindText(stmt, index: 3, value: monthStart)
            bindText(stmt, index: 4, value: monthEnd)
            if sqlite3_step(stmt) == SQLITE_ROW {
                runsDaily = Int(sqlite3_column_int64(stmt, 0))
                runsMonthly = Int(sqlite3_column_int64(stmt, 1))
                runsDailyTokens = Int(sqlite3_column_int64(stmt, 2))
            }
        }

        var ledgerDaily = 0
        var ledgerMonthly = 0
        if tables.contains("llm_call_ledger") {
            let sql = """
            SELECT
                COALESCE(SUM(CASE WHEN called_at >= ?1 AND called_at < ?2 THEN 1 ELSE 0 END), 0),
                COUNT(*)
            FROM llm_call_ledger
            WHERE called_at >= ?3 AND called_at < ?4
            """
            var stmt: OpaquePointer?
            guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
                throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
            }
            defer { sqlite3_finalize(stmt) }
            bindText(stmt, index: 1, value: dayStart)
            bindText(stmt, index: 2, value: dayEnd)
            bindText(stmt, index: 3, value: monthStart)
            bindText(stmt, index: 4, value: monthEnd)
            if sqlite3_step(stmt) == SQLITE_ROW {
                ledgerDaily = Int(sqlite3_column_int64(stmt, 0))
                ledgerMonthly = Int(sqlite3_column_int64(stmt, 1))
            }
        }

        return (max(runsDaily, ledgerDaily), max(runsMonthly, ledgerMonthly), runsDailyTokens)
    }

    private func queryWhatsappSessions(db: OpaquePointer) throws -> [String: WhatsappSessionMeta] {
        let sql = """
        SELECT chat_id, COALESCE(MAX(occurred_at), ''), COUNT(*)
        FROM events
        WHERE channel = 'whatsapp' AND chat_id != ''
        GROUP BY chat_id
        """
        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
        }
        defer { sqlite3_finalize(stmt) }

        var sessions: [String: WhatsappSessionMeta] = [:]
        while true {
            let rc = sqlite3_step(stmt)
            if rc == SQLITE_ROW {
                let jid = colText(stmt, 0)
                sessions[jid] = WhatsappSessionMeta(
                    jid: jid,
                    isGroup: jid.hasSuffix("@g.us"),
                    lastMessageAt: colText(stmt, 1),
                    messageCount: Int(sqlite3_column_int64(stmt, 2))
                )
            } else if rc == SQLITE_DONE {
                break
            } else {
                throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
            }
        }
        return sessions
    }

    private static let dayFormatterLock = NSLock()
    private static let dayFormatter: DateFormatter = {
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.timeZone = TimeZone.current
        formatter.dateFormat = "yyyy-MM-dd"
        return formatter
    }()

    private static func localTodayAndMonthPrefixes() -> (String, String) {
        dayFormatterLock.lock()
        defer { dayFormatterLock.unlock() }
        let today = dayFormatter.string(from: Date())
        return (today, String(today.prefix(7)))
    }

    private static func isoHalfOpenRanges(todayPrefix: String, monthPrefix: String) -> (String, String, String, String) {
        var cal = Calendar(identifier: .gregorian)
        cal.timeZone = TimeZone.current
        let dayStart = todayPrefix
        let monthStart = monthPrefix.count == 7 ? "\(monthPrefix)-01" : "\(todayPrefix.prefix(7))-01"

        dayFormatterLock.lock()
        let parsedDay = dayFormatter.date(from: dayStart)
        let parsedMonth = dayFormatter.date(from: monthStart)
        let dayEnd = parsedDay
            .flatMap { cal.date(byAdding: .day, value: 1, to: $0) }
            .map { dayFormatter.string(from: $0) } ?? (dayStart + "~")
        let monthEnd = parsedMonth
            .flatMap { cal.date(byAdding: .month, value: 1, to: $0) }
            .map { dayFormatter.string(from: $0) } ?? (monthStart + "~")
        dayFormatterLock.unlock()

        return (dayStart, dayEnd, monthStart, monthEnd)
    }

    private static func sqliteURIPath(_ rawPath: String) -> String {
        rawPath
            .replacingOccurrences(of: "%", with: "%25")
            .replacingOccurrences(of: "?", with: "%3F")
            .replacingOccurrences(of: "#", with: "%23")
    }

    private func withReadOnlyDB<T>(_ body: (OpaquePointer) throws -> T) throws -> T {
        var db: OpaquePointer?
        // Open existing WAL databases with READWRITE (never CREATE) + PRAGMA query_only = ON
        // so macOS system libsqlite3 can attach/create -shm after a writer closes without
        // permitting any SQL write. If the file/directory is read-only, fall back to immutable URI.
        let dirWritable = FileManager.default.isWritableFile(
            atPath: databaseURL.deletingLastPathComponent().path
        )
        if dirWritable {
            let rwFlags = SQLITE_OPEN_READWRITE | SQLITE_OPEN_NOMUTEX
            let rwRc = sqlite3_open_v2(databaseURL.path, &db, rwFlags, nil)
            if rwRc == SQLITE_OK, let opened = db, sqlite3_db_readonly(opened, "main") == 0 {
                let qoRc = sqlite3_exec(opened, "PRAGMA query_only = ON;", nil, nil, nil)
                if qoRc != SQLITE_OK {
                    let msg = sqliteErrorMessage(opened)
                    sqlite3_close(opened)
                    throw StoreReaderError.sqliteOpenFailed("failed to enable query_only: \(msg)")
                }
                defer { sqlite3_close(opened) }
                sqlite3_busy_timeout(opened, 3000)
                return try body(opened)
            }
            if let failedDb = db {
                sqlite3_close(failedDb)
                db = nil
            }
        }

        let uri = "file:\(Self.sqliteURIPath(databaseURL.path))?mode=ro&immutable=1"
        let roFlags = SQLITE_OPEN_READONLY | SQLITE_OPEN_URI | SQLITE_OPEN_NOMUTEX
        let roRc = sqlite3_open_v2(uri, &db, roFlags, nil)
        defer {
            if let db {
                sqlite3_close(db)
            }
        }
        guard roRc == SQLITE_OK, let openedRo = db else {
            let msg = db.flatMap { sqlite3_errmsg($0) }.map { String(cString: $0) } ?? "code \(roRc)"
            throw StoreReaderError.sqliteOpenFailed(msg)
        }
        sqlite3_busy_timeout(openedRo, 3000)
        return try body(openedRo)
    }

    private func sqliteErrorMessage(_ db: OpaquePointer) -> String {
        if let cStr = sqlite3_errmsg(db) {
            return String(cString: cStr)
        }
        return "unknown sqlite error"
    }

    private func colText(_ stmt: OpaquePointer, _ idx: Int32) -> String {
        guard let cStr = sqlite3_column_text(stmt, idx) else { return "" }
        return String(cString: cStr)
    }

    private func queryVoiceprints(db: OpaquePointer, limit: Int) throws -> [VoiceprintRecord] {
        let safeLimit = max(1, min(limit, 500))
        let cols = try queryTableColumns(db, table: "voiceprints")
        let sql = """
        SELECT
            id,
            \(colExpr(cols, "display_name")),
            \(colExpr(cols, "sample_count", fallback: "1")),
            \(colExpr(cols, "created_at")),
            \(colExpr(cols, "updated_at"))
        FROM voiceprints
        ORDER BY \(Self.rfc3339OrderDesc(colExpr(cols, "updated_at"))), id DESC
        LIMIT ?
        """
        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
        }
        defer { sqlite3_finalize(stmt) }
        sqlite3_bind_int(stmt, 1, Int32(safeLimit))

        var rows: [VoiceprintRecord] = []
        while true {
            let rc = sqlite3_step(stmt)
            if rc == SQLITE_ROW {
                rows.append(
                    VoiceprintRecord(
                        id: sqlite3_column_int64(stmt, 0),
                        displayName: colText(stmt, 1),
                        sampleCount: Int(sqlite3_column_int(stmt, 2)),
                        createdAt: colText(stmt, 3),
                        updatedAt: colText(stmt, 4)
                    )
                )
            } else if rc == SQLITE_DONE {
                break
            } else {
                throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
            }
        }
        return rows
    }

    /// Lightweight list query omitting heavy JSON/transcript/summary blobs.
    /// Call `readVoiceRecordDetail(recordId:)` lazily when opening a record detail sheet.
    private func queryVoiceRecords(db: OpaquePointer, limit: Int) throws -> [VoiceTranscriptRecord] {
        let safeLimit = max(1, min(limit, 300))
        let cols = try queryTableColumns(db, table: "voice_records")
        let createdExpr = colExpr(cols, "created_at")
        let speakerCountExpr: String = cols.contains("segments_json")
            ? "CASE WHEN json_valid(segments_json) AND json_type(segments_json) = 'array' THEN (SELECT COUNT(DISTINCT NULLIF(TRIM(COALESCE(json_extract(value, '$.speaker_label'), json_extract(value, '$.display_name'), '')), '')) FROM json_each(segments_json) WHERE json_type(value) = 'object') ELSE 0 END"
            : "0"
        let sql = """
        SELECT
            id,
            \(colExpr(cols, "audio_sha256")),
            \(colExpr(cols, "filename")),
            \(colExpr(cols, "recorded_date")),
            \(colExpr(cols, "duration_sec", fallback: "0.0")),
            \(colExpr(cols, "channels", fallback: "1")),
            \(colExpr(cols, "engine", fallback: "'sense_voice'")),
            \(colExpr(cols, "language", fallback: "'auto'")),
            \(colExpr(cols, "status", fallback: "'ok'")),
            \(speakerCountExpr),
            \(createdExpr),
            \(colExpr(cols, "updated_at"))
        FROM voice_records
        ORDER BY \(Self.rfc3339OrderDesc(createdExpr)), id DESC
        LIMIT ?
        """
        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
        }
        defer { sqlite3_finalize(stmt) }
        sqlite3_bind_int(stmt, 1, Int32(safeLimit))

        var rows: [VoiceTranscriptRecord] = []
        while true {
            let rc = sqlite3_step(stmt)
            if rc == SQLITE_ROW {
                rows.append(
                    VoiceTranscriptRecord(
                        id: sqlite3_column_int64(stmt, 0),
                        audioPath: "",
                        filename: colText(stmt, 2),
                        source: "inbox",
                        engine: colText(stmt, 6),
                        language: colText(stmt, 7),
                        channels: max(1, Int(sqlite3_column_int(stmt, 5))),
                        durationSec: sqlite3_column_double(stmt, 4),
                        speakerCount: max(0, Int(sqlite3_column_int(stmt, 9))),
                        status: colText(stmt, 8),
                        segments: [],
                        rawTranscript: "",
                        correctedTranscript: "",
                        correctedTerms: [],
                        hintTerms: [],
                        summaryMd: "",
                        createdAt: colText(stmt, 10),
                        updatedAt: colText(stmt, 11)
                    )
                )
            } else if rc == SQLITE_DONE {
                break
            } else {
                throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
            }
        }
        return rows
    }

    private func queryVoiceRecordDetail(db: OpaquePointer, recordId: Int64) throws -> VoiceTranscriptRecord? {
        let cols = try queryTableColumns(db, table: "voice_records")
        // Matches core/src/store.rs SCHEMA_V7_SQL exactly.
        let sql = """
        SELECT
            id,
            \(colExpr(cols, "audio_sha256")),
            \(colExpr(cols, "filename")),
            \(colExpr(cols, "recorded_date")),
            \(colExpr(cols, "duration_sec", fallback: "0.0")),
            \(colExpr(cols, "channels", fallback: "1")),
            \(colExpr(cols, "engine", fallback: "'sense_voice'")),
            \(colExpr(cols, "language", fallback: "'auto'")),
            \(colExpr(cols, "status", fallback: "'ok'")),
            \(colExpr(cols, "segments_json", fallback: "'[]'")),
            \(colExpr(cols, "transcript_text")),
            \(colExpr(cols, "corrected_terms_json", fallback: "'[]'")),
            \(colExpr(cols, "summary_markdown")),
            \(colExpr(cols, "created_at")),
            \(colExpr(cols, "updated_at"))
        FROM voice_records
        WHERE id = ?
        LIMIT 1
        """
        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
        }
        defer { sqlite3_finalize(stmt) }
        sqlite3_bind_int64(stmt, 1, recordId)

        let rc = sqlite3_step(stmt)
        if rc == SQLITE_DONE { return nil }
        guard rc == SQLITE_ROW else {
            throw StoreReaderError.sqliteQueryFailed(sqliteErrorMessage(db))
        }

        let decoder = JSONDecoder()
        let segJson = colText(stmt, 9)
        let transcriptText = colText(stmt, 10)
        let termsJson = colText(stmt, 11)
        let summaryMarkdown = colText(stmt, 12)
        let decodedSegments = (try? decoder.decode([VoiceSegment].self, from: Data(segJson.utf8))) ?? []
        let segments = decodedSegments.enumerated().map { idx, seg in
            var copy = seg
            copy.segmentIndex = idx
            return copy
        }
        let allTerms = (try? decoder.decode([VoiceCorrectedTerm].self, from: Data(termsJson.utf8))) ?? []
        let correctedTerms = allTerms.filter { $0.mode.lowercased() != "hint" }
        var seenHints = Set<String>()
        var hintTerms: [String] = []
        for term in allTerms where term.mode.lowercased() == "hint" {
            let candidate = (term.corrected.isEmpty ? term.raw : term.corrected)
                .trimmingCharacters(in: .whitespacesAndNewlines)
            if !candidate.isEmpty && seenHints.insert(candidate).inserted {
                hintTerms.append(candidate)
            }
        }
        let speakerLabels = Set(segments.compactMap { seg -> String? in
            let label = seg.speakerLabel.trimmingCharacters(in: .whitespacesAndNewlines)
            if !label.isEmpty { return label }
            let name = seg.displayName.trimmingCharacters(in: .whitespacesAndNewlines)
            return name.isEmpty ? nil : name
        })
        return VoiceTranscriptRecord(
            id: sqlite3_column_int64(stmt, 0),
            audioPath: "",
            filename: colText(stmt, 2),
            source: "inbox",
            engine: colText(stmt, 6),
            language: colText(stmt, 7),
            channels: max(1, Int(sqlite3_column_int(stmt, 5))),
            durationSec: sqlite3_column_double(stmt, 4),
            speakerCount: speakerLabels.count,
            status: colText(stmt, 8),
            segments: segments,
            rawTranscript: transcriptText,
            correctedTranscript: transcriptText,
            correctedTerms: correctedTerms,
            hintTerms: hintTerms,
            summaryMd: summaryMarkdown,
            createdAt: colText(stmt, 13),
            updatedAt: colText(stmt, 14)
        )
    }

    private func bindText(_ stmt: OpaquePointer, index: Int32, value: String) {
        let transient = unsafeBitCast(-1, to: sqlite3_destructor_type.self)
        sqlite3_bind_text(stmt, index, value, -1, transient)
    }
}
