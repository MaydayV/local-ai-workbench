import AppKit
import Darwin
import Foundation
import SQLite3

public struct WhatsAppReadOptions: Sendable, Equatable {
    public var dbPath: String
    public var afterPk: Int64
    public var jids: Set<String>?
    public var expectedDbMtimeNs: UInt64?
    public var expectedDbSize: UInt64?
    public var expectedWalMtimeNs: UInt64?
    public var expectedWalSize: UInt64?
    public var sessionsOnly: Bool
    public var batchLimit: Int

    public init(
        dbPath: String,
        afterPk: Int64 = 0,
        jids: Set<String>? = nil,
        expectedDbMtimeNs: UInt64? = nil,
        expectedDbSize: UInt64? = nil,
        expectedWalMtimeNs: UInt64? = nil,
        expectedWalSize: UInt64? = nil,
        sessionsOnly: Bool = false,
        batchLimit: Int = 500
    ) {
        self.dbPath = dbPath
        self.afterPk = afterPk
        self.jids = jids
        self.expectedDbMtimeNs = expectedDbMtimeNs
        self.expectedDbSize = expectedDbSize
        self.expectedWalMtimeNs = expectedWalMtimeNs
        self.expectedWalSize = expectedWalSize
        self.sessionsOnly = sessionsOnly
        self.batchLimit = max(1, min(batchLimit, 2000))
    }
}

public enum WhatsAppReader {
    /// Apple CoreData / CFAbsoluteTime reference date offset from Unix epoch (2001-01-01T00:00:00Z).
    public static let appleEpochOffsetSeconds: Double = 978_307_200.0

    /// Returns true strictly for WhatsApp group JIDs (`@g.us`), excluding DMs (`@s.whatsapp.net`, `@lid`)
    /// and system/channel broadcasts (`status@broadcast`, `@newsletter`).
    public static func isGroupJid(_ jid: String) -> Bool {
        jid.trimmingCharacters(in: .whitespacesAndNewlines).lowercased().hasSuffix("@g.us")
    }

    public static func isWhatsAppRunning() -> Bool {
        if !NSRunningApplication.runningApplications(withBundleIdentifier: "net.whatsapp.WhatsApp").isEmpty {
            return true
        }
        return NSWorkspace.shared.runningApplications.contains { app in
            let bundleId = app.bundleIdentifier?.lowercased() ?? ""
            return bundleId == "net.whatsapp.whatsapp" || bundleId == "desktop.whatsapp"
        }
    }

    internal static func expandPath(_ raw: String, assistantHome: URL = ConfigStore.resolveAssistantHome()) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        let rawHome: String
        if let envHome = ProcessInfo.processInfo.environment["HOME"]?
            .trimmingCharacters(in: .whitespacesAndNewlines),
           !envHome.isEmpty {
            rawHome = envHome
        } else {
            rawHome = NSHomeDirectory()
        }
        let home = (rawHome.count > 1 && rawHome.hasSuffix("/"))
            ? String(rawHome.dropLast())
            : rawHome
        let ahRaw = assistantHome.path
        let ah = (ahRaw.count > 1 && ahRaw.hasSuffix("/"))
            ? String(ahRaw.dropLast())
            : ahRaw

        var path: String
        if trimmed == "~" {
            path = home
        } else if trimmed.hasPrefix("~/") {
            path = home + "/" + trimmed.dropFirst(2)
        } else {
            path = trimmed
        }

        path = path.replacingOccurrences(of: "${ASSISTANT_HOME}", with: ah)
        path = replaceEnvToken(in: path, varName: "ASSISTANT_HOME", value: ah)
        path = path.replacingOccurrences(of: "${HOME}", with: home)
        path = replaceEnvToken(in: path, varName: "HOME", value: home)

        if path.hasPrefix("~") {
            path = (path as NSString).expandingTildeInPath
        }
        return path
    }

    private static func replaceEnvToken(in input: String, varName: String, value: String) -> String {
        let bare = "$" + varName
        guard input.contains(bare) else { return input }
        let chars = Array(input)
        let needle = Array(bare)
        var out = ""
        out.reserveCapacity(input.count)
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

    public static func read(options: WhatsAppReadOptions) -> WhatsAppReadResponse {
        let running = isWhatsAppRunning()
        let dbPath = expandPath(options.dbPath)
        let walPath = dbPath + "-wal"

        // Gate 1: stat main .sqlite
        let dbStat: FileStatInfo
        switch statFile(path: dbPath, allowMissing: false) {
        case .success(let info):
            dbStat = info
        case .failure(let code):
            return WhatsAppReadResponse(
                ok: false,
                errorCode: code,
                unchanged: false,
                whatsappRunning: running,
                dbStat: FileStatInfo(),
                walStat: FileStatInfo(),
                maxPk: options.afterPk,
                sessions: [],
                messages: options.sessionsOnly ? nil : [],
                hasMore: false,
                scannedCount: 0
            )
        }

        // Gate 2: stat -wal (absent -wal ENOENT maps cleanly to { mtime_ns: 0, size: 0 })
        let walStat: FileStatInfo
        switch statFile(path: walPath, allowMissing: true) {
        case .success(let info):
            walStat = info
        case .failure(let code):
            return WhatsAppReadResponse(
                ok: false,
                errorCode: code,
                unchanged: false,
                whatsappRunning: running,
                dbStat: dbStat,
                walStat: FileStatInfo(),
                maxPk: options.afterPk,
                sessions: [],
                messages: options.sessionsOnly ? nil : [],
                hasMore: false,
                scannedCount: 0
            )
        }

        // Gate 3: unchanged check skips opening SQLite completely
        if let expDbMtime = options.expectedDbMtimeNs,
           let expDbSize = options.expectedDbSize,
           let expWalMtime = options.expectedWalMtimeNs,
           let expWalSize = options.expectedWalSize,
           expDbMtime == dbStat.mtimeNs,
           expDbSize == dbStat.size,
           expWalMtime == walStat.mtimeNs,
           expWalSize == walStat.size {
            return WhatsAppReadResponse(
                ok: true,
                errorCode: nil,
                unchanged: true,
                whatsappRunning: running,
                dbStat: dbStat,
                walStat: walStat,
                maxPk: options.afterPk,
                sessions: [],
                messages: options.sessionsOnly ? nil : [],
                hasMore: false,
                scannedCount: 0
            )
        }

        // Open using system libsqlite3 with SQLITE_OPEN_READONLY ONLY (never immutable=1, never deserialize, never copy).
        var db: OpaquePointer?
        let openRc = sqlite3_open_v2(dbPath, &db, SQLITE_OPEN_READONLY, nil)
        defer {
            if let db {
                sqlite3_close(db)
            }
        }

        if openRc != SQLITE_OK {
            let primary = openRc & 0xFF
            let errorCode: String
            if primary == SQLITE_BUSY || primary == SQLITE_LOCKED {
                errorCode = "sqlite_busy"
            } else if primary == SQLITE_PERM
                || primary == SQLITE_AUTH
                || primary == SQLITE_CANTOPEN
                || isPermissionDenied(db: db, dbPath: dbPath) {
                errorCode = "tcc_denied"
            } else {
                errorCode = "sqlite_open_failed"
            }
            return WhatsAppReadResponse(
                ok: false,
                errorCode: errorCode,
                unchanged: false,
                whatsappRunning: running,
                dbStat: dbStat,
                walStat: walStat,
                maxPk: options.afterPk,
                sessions: [],
                messages: options.sessionsOnly ? nil : [],
                hasMore: false,
                scannedCount: 0
            )
        }

        guard let db else {
            return WhatsAppReadResponse(
                ok: false,
                errorCode: "sqlite_open_failed",
                unchanged: false,
                whatsappRunning: running,
                dbStat: dbStat,
                walStat: walStat,
                maxPk: options.afterPk,
                sessions: [],
                messages: options.sessionsOnly ? nil : [],
                hasMore: false,
                scannedCount: 0
            )
        }

        sqlite3_busy_timeout(db, 1000)

        if options.sessionsOnly {
            switch querySessions(db: db, dbPath: dbPath) {
            case .success(let list):
                return WhatsAppReadResponse(
                    ok: true,
                    errorCode: nil,
                    unchanged: false,
                    whatsappRunning: running,
                    dbStat: dbStat,
                    walStat: walStat,
                    maxPk: options.afterPk,
                    sessions: list,
                    messages: nil,
                    hasMore: false,
                    scannedCount: 0
                )
            case .failure(let code):
                return WhatsAppReadResponse(
                    ok: false,
                    errorCode: code,
                    unchanged: false,
                    whatsappRunning: running,
                    dbStat: dbStat,
                    walStat: walStat,
                    maxPk: options.afterPk,
                    sessions: [],
                    messages: nil,
                    hasMore: false,
                    scannedCount: 0
                )
            }
        }

        // Skip full ZWACHATSESSION scan when sessionsOnly == false; JOIN ZWACHATSESSION in message query instead.
        let containerDir = (dbPath as NSString).deletingLastPathComponent
        switch queryMessages(
            db: db,
            dbPath: dbPath,
            afterPk: options.afterPk,
            limit: options.batchLimit,
            filterJids: options.jids,
            containerDir: containerDir
        ) {
        case .success(let result):
            return WhatsAppReadResponse(
                ok: true,
                errorCode: nil,
                unchanged: false,
                whatsappRunning: running,
                dbStat: dbStat,
                walStat: walStat,
                maxPk: result.maxPk,
                sessions: [],
                messages: result.messages,
                hasMore: result.hasMore,
                scannedCount: result.scannedCount
            )
        case .failure(let code):
            return WhatsAppReadResponse(
                ok: false,
                errorCode: code,
                unchanged: false,
                whatsappRunning: running,
                dbStat: dbStat,
                walStat: walStat,
                maxPk: options.afterPk,
                sessions: [],
                messages: [],
                hasMore: false,
                scannedCount: 0
            )
        }
    }

    private enum StatOutcome {
        case success(FileStatInfo)
        case failure(String)
    }

    private static func statFile(path: String, allowMissing: Bool) -> StatOutcome {
        var st = stat()
        if stat(path, &st) == 0 {
            let sec = st.st_mtimespec.tv_sec >= 0 ? UInt64(st.st_mtimespec.tv_sec) : 0
            let nsec = st.st_mtimespec.tv_nsec >= 0 ? UInt64(st.st_mtimespec.tv_nsec) : 0
            let mtimeNs = sec &* 1_000_000_000 &+ nsec
            let size = st.st_size >= 0 ? UInt64(st.st_size) : 0
            return .success(FileStatInfo(mtimeNs: mtimeNs, size: size))
        }

        let err = errno
        if allowMissing && err == ENOENT {
            return .success(FileStatInfo(mtimeNs: 0, size: 0))
        }
        if err == EACCES || err == EPERM {
            return .failure("tcc_denied")
        }
        if err == ENOENT {
            return .failure("db_not_found")
        }
        return .failure("stat_failed")
    }

    private enum QueryResult<T> {
        case success(T)
        case failure(String)
    }

    private static func existingTables(db: OpaquePointer, dbPath: String) -> QueryResult<Set<String>> {
        let sql = "SELECT name FROM sqlite_master WHERE type = 'table'"
        var stmt: OpaquePointer?
        let prepRc = sqlite3_prepare_v2(db, sql, -1, &stmt, nil)
        defer {
            if let stmt {
                sqlite3_finalize(stmt)
            }
        }
        guard prepRc == SQLITE_OK, let stmt else {
            return .failure(mapSQLiteError(prepRc, db: db, dbPath: dbPath))
        }

        var tables: Set<String> = []
        while true {
            let stepRc = sqlite3_step(stmt)
            if stepRc == SQLITE_ROW {
                let name = columnText(stmt, index: 0).uppercased()
                if !name.isEmpty {
                    tables.insert(name)
                }
            } else if stepRc == SQLITE_DONE {
                break
            } else {
                return .failure(mapSQLiteError(stepRc, db: db, dbPath: dbPath))
            }
        }
        return .success(tables)
    }

    private static func tableColumns(db: OpaquePointer, table: String, dbPath: String) -> QueryResult<Set<String>> {
        let sql = "PRAGMA table_info(\(table))"
        var stmt: OpaquePointer?
        let prepRc = sqlite3_prepare_v2(db, sql, -1, &stmt, nil)
        defer {
            if let stmt {
                sqlite3_finalize(stmt)
            }
        }
        guard prepRc == SQLITE_OK, let stmt else {
            return .failure(mapSQLiteError(prepRc, db: db, dbPath: dbPath))
        }

        var cols: Set<String> = []
        while true {
            let stepRc = sqlite3_step(stmt)
            if stepRc == SQLITE_ROW {
                let colName = columnText(stmt, index: 1).uppercased()
                if !colName.isEmpty {
                    cols.insert(colName)
                }
            } else if stepRc == SQLITE_DONE {
                break
            } else {
                return .failure(mapSQLiteError(stepRc, db: db, dbPath: dbPath))
            }
        }
        return .success(cols)
    }

    private static func querySessions(db: OpaquePointer, dbPath: String) -> QueryResult<[WhatsAppSession]> {
        let sql = """
        SELECT
            Z_PK,
            COALESCE(ZCONTACTJID, ''),
            COALESCE(ZPARTNERNAME, ''),
            COALESCE(ZSESSIONTYPE, 0),
            COALESCE(ZLASTMESSAGEDATE, 0.0)
        FROM ZWACHATSESSION
        WHERE LOWER(COALESCE(ZCONTACTJID, '')) LIKE '%@g.us'
        ORDER BY ZLASTMESSAGEDATE DESC, Z_PK ASC
        """
        var stmt: OpaquePointer?
        let prepRc = sqlite3_prepare_v2(db, sql, -1, &stmt, nil)
        defer {
            if let stmt {
                sqlite3_finalize(stmt)
            }
        }
        guard prepRc == SQLITE_OK, let stmt else {
            return .failure(mapSQLiteError(prepRc, db: db, dbPath: dbPath))
        }

        var sessions: [WhatsAppSession] = []
        while true {
            let stepRc = sqlite3_step(stmt)
            if stepRc == SQLITE_ROW {
                let pk = sqlite3_column_int64(stmt, 0)
                let jid = columnText(stmt, index: 1)
                guard Self.isGroupJid(jid) else { continue }
                let partnerName = columnText(stmt, index: 2)
                let sessionType = Int(sqlite3_column_int(stmt, 3))
                let lastMessageDate = sqlite3_column_double(stmt, 4)
                sessions.append(
                    WhatsAppSession(
                        pk: pk,
                        jid: jid,
                        partnerName: partnerName,
                        sessionType: sessionType,
                        lastMessageDate: lastMessageDate
                    )
                )
            } else if stepRc == SQLITE_DONE {
                break
            } else {
                return .failure(mapSQLiteError(stepRc, db: db, dbPath: dbPath))
            }
        }
        return .success(sessions)
    }

    private struct MessageBatchResult {
        let maxPk: Int64
        let messages: [WhatsAppMessage]
        let hasMore: Bool
        let scannedCount: Int
    }

    private static func queryMessages(
        db: OpaquePointer,
        dbPath: String,
        afterPk: Int64,
        limit: Int,
        filterJids: Set<String>?,
        containerDir: String
    ) -> QueryResult<MessageBatchResult> {
        let tables: Set<String>
        switch existingTables(db: db, dbPath: dbPath) {
        case .success(let t):
            tables = t
        case .failure(let code):
            return .failure(code)
        }

        guard tables.contains("ZWAMESSAGE") else {
            return .failure("sqlite_query_failed")
        }

        let msgCols: Set<String>
        switch tableColumns(db: db, table: "ZWAMESSAGE", dbPath: dbPath) {
        case .success(let c):
            msgCols = c
        case .failure(let code):
            return .failure(code)
        }

        let sessionCols: Set<String>
        if tables.contains("ZWACHATSESSION") {
            switch tableColumns(db: db, table: "ZWACHATSESSION", dbPath: dbPath) {
            case .success(let c):
                sessionCols = c
            case .failure(let code):
                return .failure(code)
            }
        } else {
            sessionCols = []
        }

        let hasChatSessionCol = msgCols.contains("ZCHATSESSION")
        let hasSessionJoin = hasChatSessionCol && sessionCols.contains("Z_PK")
        let hasMediaItemCol = msgCols.contains("ZMEDIAITEM")
        let hasGroupMemberCol = msgCols.contains("ZGROUPMEMBER")

        let mediaCols: Set<String>
        if hasMediaItemCol && tables.contains("ZWAMEDIAITEM") {
            switch tableColumns(db: db, table: "ZWAMEDIAITEM", dbPath: dbPath) {
            case .success(let c):
                mediaCols = c
            case .failure(let code):
                return .failure(code)
            }
        } else {
            mediaCols = []
        }
        let hasMediaJoin = hasMediaItemCol && mediaCols.contains("Z_PK")

        let gmCols: Set<String>
        if hasGroupMemberCol && tables.contains("ZWAGROUPMEMBER") {
            switch tableColumns(db: db, table: "ZWAGROUPMEMBER", dbPath: dbPath) {
            case .success(let c):
                gmCols = c
            case .failure(let code):
                return .failure(code)
            }
        } else {
            gmCols = []
        }
        let hasGroupMemberJoin = hasGroupMemberCol && gmCols.contains("Z_PK")

        let colChatSession = hasChatSessionCol ? "COALESCE(m.ZCHATSESSION, 0)" : "0"
        let colContactJid = (hasSessionJoin && sessionCols.contains("ZCONTACTJID")) ? "COALESCE(s.ZCONTACTJID, '')" : "''"
        let colIsFromMe = msgCols.contains("ZISFROMME") ? "COALESCE(m.ZISFROMME, 0)" : "0"
        let colMessageDate = msgCols.contains("ZMESSAGEDATE") ? "COALESCE(m.ZMESSAGEDATE, 0.0)" : "0.0"
        let colFromJid = msgCols.contains("ZFROMJID") ? "COALESCE(m.ZFROMJID, '')" : "''"
        let colPartnerName = (hasSessionJoin && sessionCols.contains("ZPARTNERNAME")) ? "COALESCE(s.ZPARTNERNAME, '')" : "''"
        let colText = msgCols.contains("ZTEXT") ? "COALESCE(m.ZTEXT, '')" : "''"
        let colMediaItem = hasMediaItemCol ? "m.ZMEDIAITEM" : "NULL"
        let colMediaLocalPath = (hasMediaJoin && mediaCols.contains("ZMEDIALOCALPATH")) ? "mi.ZMEDIALOCALPATH" : "NULL"
        let colMediaTitle = (hasMediaJoin && mediaCols.contains("ZTITLE")) ? "COALESCE(mi.ZTITLE, '')" : "''"
        let colGmMemberJid = (hasGroupMemberJoin && gmCols.contains("ZMEMBERJID")) ? "COALESCE(gm.ZMEMBERJID, '')" : "''"
        let colGmContactName = (hasGroupMemberJoin && gmCols.contains("ZCONTACTNAME")) ? "COALESCE(gm.ZCONTACTNAME, '')" : "''"

        var joins: [String] = []
        if hasSessionJoin {
            joins.append("LEFT JOIN ZWACHATSESSION s ON s.Z_PK = m.ZCHATSESSION")
        }
        if hasMediaJoin {
            joins.append("LEFT JOIN ZWAMEDIAITEM mi ON mi.Z_PK = m.ZMEDIAITEM")
        }
        if hasGroupMemberJoin {
            joins.append("LEFT JOIN ZWAGROUPMEMBER gm ON gm.Z_PK = m.ZGROUPMEMBER")
        }

        let sql = """
        SELECT
            m.Z_PK,
            \(colChatSession),
            \(colContactJid),
            \(colIsFromMe),
            \(colMessageDate),
            \(colFromJid),
            \(colPartnerName),
            \(colText),
            \(colMediaItem),
            \(colMediaLocalPath),
            \(colMediaTitle),
            \(colGmMemberJid),
            \(colGmContactName)
        FROM ZWAMESSAGE m
        \(joins.joined(separator: "\n"))
        WHERE m.Z_PK > ?1
        ORDER BY m.Z_PK ASC
        LIMIT ?2
        """

        var stmt: OpaquePointer?
        let prepRc = sqlite3_prepare_v2(db, sql, -1, &stmt, nil)
        defer {
            if let stmt {
                sqlite3_finalize(stmt)
            }
        }
        guard prepRc == SQLITE_OK, let stmt else {
            return .failure(mapSQLiteError(prepRc, db: db, dbPath: dbPath))
        }

        sqlite3_bind_int64(stmt, 1, afterPk)
        // Fetch limit + 1 rows so we know with certainty whether additional rows exist.
        sqlite3_bind_int(stmt, 2, Int32(limit + 1))

        var maxPk = afterPk
        var messages: [WhatsAppMessage] = []
        var scannedCount = 0
        var hasMore = false
        let fm = FileManager.default

        while true {
            let stepRc = sqlite3_step(stmt)
            if stepRc == SQLITE_ROW {
                if scannedCount >= limit {
                    hasMore = true
                    break
                }
                scannedCount += 1

                let pk = sqlite3_column_int64(stmt, 0)
                // Always advance max_pk across ALL scanned rows in the LIMIT batch,
                // even when --jids filters out non-whitelisted messages.
                if pk > maxPk {
                    maxPk = pk
                }

                let chatSession = sqlite3_column_int64(stmt, 1)
                let jid = columnText(stmt, index: 2)
                guard Self.isGroupJid(jid) else {
                    continue
                }
                if let filterJids, !filterJids.contains(jid) {
                    continue
                }

                let isFromMe = sqlite3_column_int(stmt, 3) != 0
                let appleTs = sqlite3_column_double(stmt, 4)
                let unixTs = appleTs > 0 ? Int64((appleTs + appleEpochOffsetSeconds).rounded(.down)) : 0

                let fromJid = columnText(stmt, index: 5)
                let partnerName = columnText(stmt, index: 6)
                let groupMemberJid = columnText(stmt, index: 11)
                let groupMemberName = columnText(stmt, index: 12)

                let sender: String
                if isFromMe {
                    sender = "me"
                } else if Self.isGroupJid(jid) {
                    if !groupMemberName.isEmpty && !groupMemberJid.isEmpty && groupMemberName != groupMemberJid {
                        sender = "\(groupMemberName) (\(groupMemberJid))"
                    } else if !groupMemberName.isEmpty {
                        sender = groupMemberName
                    } else if !groupMemberJid.isEmpty {
                        sender = groupMemberJid
                    } else if !fromJid.isEmpty && fromJid != jid {
                        sender = fromJid
                    } else if !partnerName.isEmpty {
                        sender = partnerName
                    } else {
                        sender = jid
                    }
                } else if !fromJid.isEmpty {
                    sender = fromJid
                } else if !partnerName.isEmpty {
                    sender = partnerName
                } else {
                    sender = jid
                }

                let rawText = columnText(stmt, index: 7)
                let mediaTitle = columnText(stmt, index: 10)
                let text: String
                if rawText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty && !mediaTitle.isEmpty {
                    text = mediaTitle
                } else {
                    text = rawText
                }

                let hasMediaItem = sqlite3_column_type(stmt, 8) != SQLITE_NULL
                let rawMediaPath: String?
                if sqlite3_column_type(stmt, 9) != SQLITE_NULL {
                    let s = columnText(stmt, index: 9)
                    rawMediaPath = s.isEmpty ? nil : s
                } else {
                    rawMediaPath = nil
                }

                let resolvedMediaPath: String?
                let mediaMissing: Bool
                if hasMediaItem {
                    if let raw = rawMediaPath,
                       let resolved = resolveMediaPath(mediaPath: raw, containerDir: containerDir, fm: fm) {
                        resolvedMediaPath = resolved
                        mediaMissing = false
                    } else {
                        resolvedMediaPath = nil
                        mediaMissing = true
                    }
                } else {
                    resolvedMediaPath = nil
                    mediaMissing = false
                }

                messages.append(
                    WhatsAppMessage(
                        pk: pk,
                        chatSession: chatSession,
                        jid: jid,
                        isFromMe: isFromMe,
                        messageDateUnix: unixTs,
                        sender: sender,
                        text: text,
                        mediaPath: resolvedMediaPath,
                        mediaMissing: mediaMissing,
                        chatName: partnerName.trimmingCharacters(in: .whitespacesAndNewlines)
                    )
                )
            } else if stepRc == SQLITE_DONE {
                break
            } else {
                return .failure(mapSQLiteError(stepRc, db: db, dbPath: dbPath))
            }
        }

        return .success(
            MessageBatchResult(
                maxPk: maxPk,
                messages: messages,
                hasMore: hasMore,
                scannedCount: scannedCount
            )
        )
    }

    private static func resolveMediaPath(mediaPath: String, containerDir: String, fm: FileManager) -> String? {
        let basePath = URL(fileURLWithPath: containerDir).resolvingSymlinksInPath().standardizedFileURL.path
        let basePrefix = basePath.hasSuffix("/") ? basePath : basePath + "/"
        let realBasePrefix = realpathString(containerDir).map { $0.hasSuffix("/") ? $0 : $0 + "/" }

        let candidates: [String]
        if (mediaPath as NSString).isAbsolutePath {
            candidates = [mediaPath]
        } else {
            var list: [String] = [
                (containerDir as NSString).appendingPathComponent(mediaPath)
            ]
            if !mediaPath.hasPrefix("Media/") {
                list.append(
                    ((containerDir as NSString).appendingPathComponent("Media") as NSString)
                        .appendingPathComponent(mediaPath)
                )
            }
            list.append(
                ((containerDir as NSString).appendingPathComponent("Message") as NSString)
                    .appendingPathComponent(mediaPath)
            )
            if !mediaPath.hasPrefix("Media/") {
                list.append(
                    (((containerDir as NSString).appendingPathComponent("Message") as NSString)
                        .appendingPathComponent("Media") as NSString)
                        .appendingPathComponent(mediaPath)
                )
            }
            candidates = list
        }

        for candidate in candidates {
            let stdCandidate = (candidate as NSString).standardizingPath
            let resolvedCandidate = URL(fileURLWithPath: stdCandidate).resolvingSymlinksInPath().standardizedFileURL.path
            guard resolvedCandidate.hasPrefix(basePrefix) else {
                continue
            }
            if let realBasePrefix {
                guard let realCandidate = realpathString(stdCandidate),
                      realCandidate.hasPrefix(realBasePrefix) else {
                    continue
                }
            }
            var isDir: ObjCBool = false
            if fm.fileExists(atPath: resolvedCandidate, isDirectory: &isDir), !isDir.boolValue {
                return resolvedCandidate
            }
        }
        return nil
    }

    private static func realpathString(_ path: String) -> String? {
        guard let cPath = Darwin.realpath(path, nil) else {
            return nil
        }
        defer { Darwin.free(cPath) }
        return String(cString: cPath)
    }

    private static func columnText(_ stmt: OpaquePointer, index: Int32) -> String {
        guard let cStr = sqlite3_column_text(stmt, index) else {
            return ""
        }
        return String(cString: cStr)
    }

    private static func isPermissionDenied(db: OpaquePointer?, dbPath: String) -> Bool {
        if let db {
            let sysErr = sqlite3_system_errno(db)
            if sysErr == EACCES || sysErr == EPERM {
                return true
            }
        }
        for path in [dbPath, dbPath + "-wal", dbPath + "-shm"] {
            if access(path, R_OK) != 0 && (errno == EACCES || errno == EPERM) {
                return true
            }
        }
        return false
    }

    private static func mapSQLiteError(_ rc: Int32, db: OpaquePointer?, dbPath: String) -> String {
        let primary = rc & 0xFF
        if primary == SQLITE_BUSY || primary == SQLITE_LOCKED {
            return "sqlite_busy"
        }
        if primary == SQLITE_PERM || primary == SQLITE_AUTH || primary == SQLITE_CANTOPEN {
            return "tcc_denied"
        }
        if isPermissionDenied(db: db, dbPath: dbPath) {
            return "tcc_denied"
        }
        return "sqlite_query_failed"
    }
}
