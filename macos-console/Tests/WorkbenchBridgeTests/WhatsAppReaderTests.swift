import Darwin
import Foundation
import SQLite3
import XCTest
@testable import WorkbenchBridge

final class WhatsAppReaderTests: XCTestCase {
    private var tempDir: URL!

    override func setUpWithError() throws {
        tempDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("wb-wa-test-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
    }

    override func tearDownWithError() throws {
        if let tempDir {
            try? FileManager.default.removeItem(at: tempDir)
        }
    }

    private func execSQL(_ db: OpaquePointer, _ sql: String) throws {
        var errMsg: UnsafeMutablePointer<CChar>?
        let rc = sqlite3_exec(db, sql, nil, nil, &errMsg)
        if rc != SQLITE_OK {
            let msg = errMsg.map { String(cString: $0) } ?? "rc=\(rc)"
            sqlite3_free(errMsg)
            XCTFail("SQLite error: \(msg) for SQL: \(sql)")
        }
    }

    private func createBaseSchema(_ db: OpaquePointer) throws {
        try execSQL(db, """
        PRAGMA journal_mode=WAL;
        PRAGMA wal_autocheckpoint=0;
        CREATE TABLE ZWACHATSESSION (
            Z_PK INTEGER PRIMARY KEY,
            ZCONTACTJID TEXT,
            ZPARTNERNAME TEXT,
            ZSESSIONTYPE INTEGER,
            ZLASTMESSAGEDATE REAL
        );
        CREATE TABLE ZWAMEDIAITEM (
            Z_PK INTEGER PRIMARY KEY,
            ZMEDIALOCALPATH TEXT
        );
        CREATE TABLE ZWAMESSAGE (
            Z_PK INTEGER PRIMARY KEY,
            ZCHATSESSION INTEGER,
            ZISFROMME INTEGER,
            ZMESSAGEDATE REAL,
            ZFROMJID TEXT,
            ZTEXT TEXT,
            ZMEDIAITEM INTEGER
        );
        """)
    }

    func testUncheckpointedWALReadVsImmutableAndCheckpointUnblocked() throws {
        let dbURL = tempDir.appendingPathComponent("ChatStorage.sqlite")
        var writer: OpaquePointer?
        XCTAssertEqual(sqlite3_open_v2(dbURL.path, &writer, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, nil), SQLITE_OK)
        defer {
            if let writer { sqlite3_close(writer) }
        }
        let db = try XCTUnwrap(writer)
        try createBaseSchema(db)

        // Initial group session + message checkpointed into main .sqlite
        try execSQL(db, """
        INSERT INTO ZWACHATSESSION (Z_PK, ZCONTACTJID, ZPARTNERNAME, ZSESSIONTYPE, ZLASTMESSAGEDATE)
        VALUES (1, '12036300010001@g.us', 'Demo Group', 1, 787755120.0);
        INSERT INTO ZWAMESSAGE (Z_PK, ZCHATSESSION, ZISFROMME, ZMESSAGEDATE, ZFROMJID, ZTEXT, ZMEDIAITEM)
        VALUES (10, 1, 0, 787755120.0, '10001@s.whatsapp.net', 'checkpointed row', NULL);
        """)
        XCTAssertEqual(sqlite3_wal_checkpoint_v2(db, nil, SQLITE_CHECKPOINT_TRUNCATE, nil, nil), SQLITE_OK)

        // Insert new row into -wal WITHOUT checkpointing while writer stays open
        try execSQL(db, """
        INSERT INTO ZWAMESSAGE (Z_PK, ZCHATSESSION, ZISFROMME, ZMESSAGEDATE, ZFROMJID, ZTEXT, ZMEDIAITEM)
        VALUES (11, 1, 1, 787755200.0, '', 'uncheckpointed wal row', NULL);
        """)

        // Verify immutable=1 misses PK 11
        var immutableDb: OpaquePointer?
        let immutableURI = "file:\(dbURL.path)?immutable=1"
        XCTAssertEqual(sqlite3_open_v2(immutableURI, &immutableDb, SQLITE_OPEN_READONLY | SQLITE_OPEN_URI, nil), SQLITE_OK)
        defer {
            if let immutableDb { sqlite3_close(immutableDb) }
        }
        var immStmt: OpaquePointer?
        XCTAssertEqual(sqlite3_prepare_v2(immutableDb, "SELECT COUNT(*) FROM ZWAMESSAGE", -1, &immStmt, nil), SQLITE_OK)
        XCTAssertEqual(sqlite3_step(immStmt), SQLITE_ROW)
        let immutableCount = sqlite3_column_int(immStmt, 0)
        sqlite3_finalize(immStmt)
        XCTAssertEqual(immutableCount, 1, "immutable=1 must miss uncheckpointed -wal row")

        // Verify WhatsAppReader (SQLITE_OPEN_READONLY) reads the uncheckpointed -wal row
        let res = WhatsAppReader.read(options: WhatsAppReadOptions(dbPath: dbURL.path, afterPk: 0))
        XCTAssertTrue(res.ok)
        XCTAssertNil(res.errorCode)
        XCTAssertFalse(res.unchanged)
        XCTAssertEqual(res.maxPk, 11)
        XCTAssertFalse(res.hasMore)
        XCTAssertEqual(res.scannedCount, 2)
        XCTAssertTrue(res.sessions.isEmpty, "sessionsOnly=false must skip building full sessions list")
        XCTAssertEqual(res.messages?.map(\.pk), [10, 11])
        XCTAssertEqual(res.messages?.last?.text, "uncheckpointed wal row")
        XCTAssertEqual(res.messages?.first?.messageDateUnix, 787755120 + 978_307_200)
        XCTAssertGreaterThan(res.walStat.size, 0)

        // Verify 3-gate unchanged stat skips SQLite completely
        let unchangedRes = WhatsAppReader.read(
            options: WhatsAppReadOptions(
                dbPath: dbURL.path,
                afterPk: 11,
                expectedDbMtimeNs: res.dbStat.mtimeNs,
                expectedDbSize: res.dbStat.size,
                expectedWalMtimeNs: res.walStat.mtimeNs,
                expectedWalSize: res.walStat.size
            )
        )
        XCTAssertTrue(unchangedRes.ok)
        XCTAssertTrue(unchangedRes.unchanged)
        XCTAssertFalse(unchangedRes.hasMore)
        XCTAssertEqual(unchangedRes.scannedCount, 0)
        XCTAssertEqual(unchangedRes.sessions.count, 0)
        XCTAssertEqual(unchangedRes.messages?.count, 0)

        // Verify FDs were closed immediately so WAL checkpoint truncate succeeds cleanly
        var logFrames: Int32 = -1
        var ckptFrames: Int32 = -1
        let ckptRc = sqlite3_wal_checkpoint_v2(db, nil, SQLITE_CHECKPOINT_TRUNCATE, &logFrames, &ckptFrames)
        XCTAssertEqual(ckptRc, SQLITE_OK)
        XCTAssertEqual(logFrames, 0, "Reader must close FDs immediately so WAL can be truncated")
    }

    func testAbsentWALMapsToZeroStat() throws {
        let dbURL = tempDir.appendingPathComponent("NoWal.sqlite")
        var writer: OpaquePointer?
        XCTAssertEqual(sqlite3_open_v2(dbURL.path, &writer, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, nil), SQLITE_OK)
        let db = try XCTUnwrap(writer)
        try execSQL(db, """
        PRAGMA journal_mode=DELETE;
        CREATE TABLE ZWACHATSESSION (Z_PK INTEGER PRIMARY KEY, ZCONTACTJID TEXT, ZPARTNERNAME TEXT, ZSESSIONTYPE INTEGER, ZLASTMESSAGEDATE REAL);
        CREATE TABLE ZWAMEDIAITEM (Z_PK INTEGER PRIMARY KEY, ZMEDIALOCALPATH TEXT);
        CREATE TABLE ZWAMESSAGE (Z_PK INTEGER PRIMARY KEY, ZCHATSESSION INTEGER, ZISFROMME INTEGER, ZMESSAGEDATE REAL, ZFROMJID TEXT, ZTEXT TEXT, ZMEDIAITEM INTEGER);
        """)
        sqlite3_close(db)
        try? FileManager.default.removeItem(atPath: dbURL.path + "-wal")

        let res = WhatsAppReader.read(options: WhatsAppReadOptions(dbPath: dbURL.path, afterPk: 0))
        XCTAssertTrue(res.ok)
        XCTAssertEqual(res.walStat, FileStatInfo(mtimeNs: 0, size: 0))
    }

    func testPermissionDeniedReturnsTccDenied() throws {
        if geteuid() == 0 {
            throw XCTSkip("Running as root bypasses chmod 000")
        }
        let dbURL = tempDir.appendingPathComponent("Locked.sqlite")
        FileManager.default.createFile(atPath: dbURL.path, contents: Data("placeholder".utf8))
        XCTAssertEqual(chmod(dbURL.path, 0), 0)
        defer { _ = chmod(dbURL.path, 0o600) }

        let res = WhatsAppReader.read(options: WhatsAppReadOptions(dbPath: dbURL.path, afterPk: 0))
        XCTAssertFalse(res.ok)
        XCTAssertEqual(res.errorCode, "tcc_denied")
    }

    func testLazyWalPermissionDeniedReturnsTccDenied() throws {
        if geteuid() == 0 {
            throw XCTSkip("Running as root bypasses chmod 000")
        }
        let dbURL = tempDir.appendingPathComponent("WalLocked.sqlite")
        var writer: OpaquePointer?
        XCTAssertEqual(sqlite3_open_v2(dbURL.path, &writer, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, nil), SQLITE_OK)
        defer { if let writer { sqlite3_close(writer) } }
        let db = try XCTUnwrap(writer)
        try createBaseSchema(db)
        try execSQL(db, """
        INSERT INTO ZWACHATSESSION VALUES (1, '12036300010001@g.us', 'Demo Group', 1, 787755120.0);
        INSERT INTO ZWAMESSAGE VALUES (1, 1, 0, 787755120.0, '', 'wal row', NULL);
        """)

        let walPath = dbURL.path + "-wal"
        XCTAssertTrue(FileManager.default.fileExists(atPath: walPath))
        XCTAssertEqual(chmod(walPath, 0), 0)
        defer { _ = chmod(walPath, 0o600) }

        let res = WhatsAppReader.read(options: WhatsAppReadOptions(dbPath: dbURL.path, afterPk: 0))
        XCTAssertFalse(res.ok)
        XCTAssertEqual(res.errorCode, "tcc_denied")
    }

    func testMaxPkAdvancesOverAllScannedRowsAndMediaMissingContract() throws {
        let dbURL = tempDir.appendingPathComponent("Batch.sqlite")
        let mediaRel = "Media/demo.jpg"
        let mediaDir = tempDir.appendingPathComponent("Media", isDirectory: true)
        try FileManager.default.createDirectory(at: mediaDir, withIntermediateDirectories: true)
        let presentMediaFile = mediaDir.appendingPathComponent("demo.jpg")
        FileManager.default.createFile(atPath: presentMediaFile.path, contents: Data([0xFF, 0xD8]))

        var writer: OpaquePointer?
        XCTAssertEqual(sqlite3_open_v2(dbURL.path, &writer, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, nil), SQLITE_OK)
        defer { if let writer { sqlite3_close(writer) } }
        let db = try XCTUnwrap(writer)
        try createBaseSchema(db)

        try execSQL(db, """
        INSERT INTO ZWACHATSESSION VALUES (1, 'keep@g.us', 'Keep Group', 1, 787755120.0);
        INSERT INTO ZWACHATSESSION VALUES (2, 'skip@g.us', 'Skip Group', 1, 787755120.0);
        INSERT INTO ZWAMEDIAITEM VALUES (100, '\(mediaRel)');
        INSERT INTO ZWAMEDIAITEM VALUES (101, 'Media/not_downloaded.jpg');
        INSERT INTO ZWAMEDIAITEM VALUES (102, NULL);
        INSERT INTO ZWAMEDIAITEM VALUES (103, '');
        INSERT INTO ZWAMESSAGE VALUES (1, 1, 0, 787755120.0, '', 'present media', 100);
        INSERT INTO ZWAMESSAGE VALUES (2, 1, 0, 787755125.0, '', 'missing file media', 101);
        INSERT INTO ZWAMESSAGE VALUES (3, 1, 0, 787755126.0, '', 'null path undownloaded media', 102);
        INSERT INTO ZWAMESSAGE VALUES (4, 1, 0, 787755127.0, '', 'empty path undownloaded media', 103);
        INSERT INTO ZWAMESSAGE VALUES (5, 1, 0, 787755128.0, '', 'plain text', NULL);
        INSERT INTO ZWAMESSAGE VALUES (6, 2, 0, 787755130.0, '', 'filtered out', NULL);
        INSERT INTO ZWAMESSAGE VALUES (7, 2, 0, 787755135.0, '', 'filtered out 2', NULL);
        """)

        let res = WhatsAppReader.read(
            options: WhatsAppReadOptions(
                dbPath: dbURL.path,
                afterPk: 0,
                jids: ["keep@g.us"]
            )
        )
        XCTAssertTrue(res.ok)
        XCTAssertEqual(res.maxPk, 7, "max_pk must advance across ALL scanned rows even when --jids filters output")
        XCTAssertEqual(res.scannedCount, 7)
        XCTAssertFalse(res.hasMore)
        XCTAssertTrue(res.sessions.isEmpty)
        XCTAssertEqual(res.messages?.count, 5)

        let expectedResolved = (presentMediaFile.path as NSString).standardizingPath
        XCTAssertEqual(res.messages?[0].mediaPath, expectedResolved)
        XCTAssertEqual(res.messages?[0].mediaMissing, false)

        // Missing file on disk -> mediaPath MUST be nil and mediaMissing MUST be true
        XCTAssertNil(res.messages?[1].mediaPath)
        XCTAssertEqual(res.messages?[1].mediaMissing, true)

        // NULL ZMEDIALOCALPATH with non-NULL ZMEDIAITEM -> undownloaded media MUST be mediaMissing=true
        XCTAssertNil(res.messages?[2].mediaPath)
        XCTAssertEqual(res.messages?[2].mediaMissing, true)

        // Empty ZMEDIALOCALPATH with non-NULL ZMEDIAITEM -> mediaMissing=true
        XCTAssertNil(res.messages?[3].mediaPath)
        XCTAssertEqual(res.messages?[3].mediaMissing, true)

        // Non-media message (ZMEDIAITEM IS NULL) -> mediaPath=nil, mediaMissing=false
        XCTAssertNil(res.messages?[4].mediaPath)
        XCTAssertEqual(res.messages?[4].mediaMissing, false)
    }

    func testPaginationLimitHasMoreAndScannedCount() throws {
        XCTAssertEqual(WhatsAppReadOptions(dbPath: "/tmp/x", batchLimit: 0).batchLimit, 1)
        XCTAssertEqual(WhatsAppReadOptions(dbPath: "/tmp/x", batchLimit: 5000).batchLimit, 2000)

        let dbURL = tempDir.appendingPathComponent("Paginate.sqlite")
        var writer: OpaquePointer?
        XCTAssertEqual(sqlite3_open_v2(dbURL.path, &writer, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, nil), SQLITE_OK)
        defer { if let writer { sqlite3_close(writer) } }
        let db = try XCTUnwrap(writer)
        try createBaseSchema(db)

        try execSQL(db, """
        INSERT INTO ZWACHATSESSION VALUES (1, 'keep@g.us', 'Keep Group', 1, 787755120.0);
        INSERT INTO ZWACHATSESSION VALUES (2, 'skip@g.us', 'Skip Group', 1, 787755120.0);
        INSERT INTO ZWAMESSAGE VALUES (1, 1, 0, 787755121.0, '', 'msg 1', NULL);
        INSERT INTO ZWAMESSAGE VALUES (2, 2, 0, 787755122.0, '', 'skip 2', NULL);
        INSERT INTO ZWAMESSAGE VALUES (3, 2, 0, 787755123.0, '', 'skip 3', NULL);
        INSERT INTO ZWAMESSAGE VALUES (4, 1, 0, 787755124.0, '', 'msg 4', NULL);
        INSERT INTO ZWAMESSAGE VALUES (5, 1, 0, 787755125.0, '', 'msg 5', NULL);
        """)

        // Page 1: limit=2 scans PK 1 (keep) and PK 2 (skip), detects PK 3 via LIMIT+1 -> hasMore=true
        let p1 = WhatsAppReader.read(
            options: WhatsAppReadOptions(
                dbPath: dbURL.path,
                afterPk: 0,
                jids: ["keep@g.us"],
                batchLimit: 2
            )
        )
        XCTAssertTrue(p1.ok)
        XCTAssertTrue(p1.hasMore)
        XCTAssertEqual(p1.scannedCount, 2)
        XCTAssertEqual(p1.maxPk, 2)
        XCTAssertEqual(p1.messages?.map(\.pk), [1])
        XCTAssertTrue(p1.sessions.isEmpty)

        // Page 2: afterPk=2, limit=2 scans PK 3 (skip) and PK 4 (keep), detects PK 5 -> hasMore=true
        let p2 = WhatsAppReader.read(
            options: WhatsAppReadOptions(
                dbPath: dbURL.path,
                afterPk: p1.maxPk,
                jids: ["keep@g.us"],
                batchLimit: 2
            )
        )
        XCTAssertTrue(p2.ok)
        XCTAssertTrue(p2.hasMore)
        XCTAssertEqual(p2.scannedCount, 2)
        XCTAssertEqual(p2.maxPk, 4)
        XCTAssertEqual(p2.messages?.map(\.pk), [4])

        // Page 3: afterPk=4, limit=2 scans PK 5 only -> hasMore=false
        let p3 = WhatsAppReader.read(
            options: WhatsAppReadOptions(
                dbPath: dbURL.path,
                afterPk: p2.maxPk,
                jids: ["keep@g.us"],
                batchLimit: 2
            )
        )
        XCTAssertTrue(p3.ok)
        XCTAssertFalse(p3.hasMore)
        XCTAssertEqual(p3.scannedCount, 1)
        XCTAssertEqual(p3.maxPk, 5)
        XCTAssertEqual(p3.messages?.map(\.pk), [5])

        // Exact-multiple boundary: afterPk=3, limit=2 has exactly 2 rows left (PK 4, 5) -> hasMore=false!
        let exact = WhatsAppReader.read(
            options: WhatsAppReadOptions(
                dbPath: dbURL.path,
                afterPk: 3,
                jids: ["keep@g.us"],
                batchLimit: 2
            )
        )
        XCTAssertTrue(exact.ok)
        XCTAssertFalse(exact.hasMore)
        XCTAssertEqual(exact.scannedCount, 2)
        XCTAssertEqual(exact.maxPk, 5)
        XCTAssertEqual(exact.messages?.map(\.pk), [4, 5])
    }

    func testHomePathExpansionSupportsDollarHomeBracedHomeAndTilde() throws {
        let subDir = tempDir.appendingPathComponent("wa-home", isDirectory: true)
        try FileManager.default.createDirectory(at: subDir, withIntermediateDirectories: true)
        let dbURL = subDir.appendingPathComponent("ChatStorage.sqlite")

        var writer: OpaquePointer?
        XCTAssertEqual(sqlite3_open_v2(dbURL.path, &writer, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, nil), SQLITE_OK)
        defer { if let writer { sqlite3_close(writer) } }
        let db = try XCTUnwrap(writer)
        try createBaseSchema(db)
        try execSQL(db, """
        INSERT INTO ZWACHATSESSION VALUES (1, '12036300010001@g.us', 'Demo Group', 1, 787755120.0);
        INSERT INTO ZWAMESSAGE VALUES (42, 1, 0, 787755120.0, '', 'expanded path ok', NULL);
        """)

        let prevHome = getenv("HOME").map { String(cString: $0) }
        XCTAssertEqual(setenv("HOME", tempDir.path, 1), 0)
        defer {
            if let prevHome {
                _ = setenv("HOME", prevHome, 1)
            } else {
                _ = unsetenv("HOME")
            }
        }

        // Verify token boundary preservation
        XCTAssertEqual(WhatsAppReader.expandPath("$HOME_OTHER/db.sqlite"), "$HOME_OTHER/db.sqlite")

        for template in [
            "$HOME/wa-home/ChatStorage.sqlite",
            "${HOME}/wa-home/ChatStorage.sqlite",
            "~/wa-home/ChatStorage.sqlite"
        ] {
            let res = WhatsAppReader.read(options: WhatsAppReadOptions(dbPath: template, afterPk: 0))
            XCTAssertTrue(res.ok, "Failed for path template: \(template), err=\(res.errorCode ?? "nil")")
            XCTAssertEqual(res.maxPk, 42)
            XCTAssertEqual(res.messages?.first?.text, "expanded path ok")
        }
    }

    func testGroupMemberSenderAndMediaTitleCaptionAndMinimalSchema() throws {
        // 1. Full macOS WhatsApp schema with ZWAGROUPMEMBER + ZWAMEDIAITEM.ZTITLE + Message/Media layout
        let dbURL = tempDir.appendingPathComponent("FullSchema.sqlite")
        let msgMediaDir = tempDir.appendingPathComponent("Message/Media", isDirectory: true)
        try FileManager.default.createDirectory(at: msgMediaDir, withIntermediateDirectories: true)
        let capFile = msgMediaDir.appendingPathComponent("cap.jpg")
        FileManager.default.createFile(atPath: capFile.path, contents: Data([0xFF, 0xD8]))

        var writer: OpaquePointer?
        XCTAssertEqual(sqlite3_open_v2(dbURL.path, &writer, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, nil), SQLITE_OK)
        defer { if let writer { sqlite3_close(writer) } }
        let db = try XCTUnwrap(writer)

        try execSQL(db, """
        PRAGMA journal_mode=WAL;
        CREATE TABLE ZWACHATSESSION (
            Z_PK INTEGER PRIMARY KEY,
            ZCONTACTJID TEXT,
            ZPARTNERNAME TEXT,
            ZSESSIONTYPE INTEGER,
            ZLASTMESSAGEDATE REAL
        );
        CREATE TABLE ZWAMEDIAITEM (
            Z_PK INTEGER PRIMARY KEY,
            ZMEDIALOCALPATH TEXT,
            ZTITLE TEXT
        );
        CREATE TABLE ZWAGROUPMEMBER (
            Z_PK INTEGER PRIMARY KEY,
            ZMEMBERJID TEXT,
            ZCONTACTNAME TEXT
        );
        CREATE TABLE ZWAMESSAGE (
            Z_PK INTEGER PRIMARY KEY,
            ZCHATSESSION INTEGER,
            ZISFROMME INTEGER,
            ZMESSAGEDATE REAL,
            ZFROMJID TEXT,
            ZTEXT TEXT,
            ZMEDIAITEM INTEGER,
            ZGROUPMEMBER INTEGER
        );
        INSERT INTO ZWACHATSESSION VALUES (1, '120363000001@g.us', 'Acme Project Group', 1, 787755200.0);
        INSERT INTO ZWAGROUPMEMBER VALUES (10, '10002@s.whatsapp.net', 'Alice');
        INSERT INTO ZWAGROUPMEMBER VALUES (11, '10003@s.whatsapp.net', NULL);
        INSERT INTO ZWAMEDIAITEM VALUES (20, 'Media/cap.jpg', 'Photo caption from ZTITLE');
        INSERT INTO ZWAMEDIAITEM VALUES (21, NULL, 'Undownloaded caption');
        INSERT INTO ZWAMESSAGE VALUES (1, 1, 0, 787755120.0, '120363000001@g.us', NULL, 20, 10);
        INSERT INTO ZWAMESSAGE VALUES (2, 1, 0, 787755125.0, '', '', 21, 11);
        INSERT INTO ZWAMESSAGE VALUES (3, 1, 1, 787755130.0, '', 'My reply', NULL, 10);
        """)

        let res = WhatsAppReader.read(
            options: WhatsAppReadOptions(
                dbPath: dbURL.path,
                afterPk: 0,
                jids: ["120363000001@g.us"]
            )
        )
        XCTAssertTrue(res.ok)
        XCTAssertTrue(res.sessions.isEmpty)
        XCTAssertEqual(res.messages?.count, 3)

        // Group member with both name & JID + caption from ZTITLE + resolved Message/Media path
        XCTAssertEqual(res.messages?[0].sender, "Alice (10002@s.whatsapp.net)")
        XCTAssertEqual(res.messages?[0].text, "Photo caption from ZTITLE")
        XCTAssertEqual(res.messages?[0].mediaMissing, false)
        XCTAssertEqual(res.messages?[0].mediaPath, (capFile.path as NSString).standardizingPath)

        // Group member with JID only + undownloaded media caption from ZTITLE
        XCTAssertEqual(res.messages?[1].sender, "10003@s.whatsapp.net")
        XCTAssertEqual(res.messages?[1].text, "Undownloaded caption")
        XCTAssertNil(res.messages?[1].mediaPath)
        XCTAssertEqual(res.messages?[1].mediaMissing, true)

        // Outgoing message in group
        XCTAssertEqual(res.messages?[2].sender, "me")
        XCTAssertEqual(res.messages?[2].text, "My reply")
        XCTAssertNil(res.messages?[2].mediaPath)
        XCTAssertEqual(res.messages?[2].mediaMissing, false)

        // 2. Minimal DB without ZWAMEDIAITEM / ZWAGROUPMEMBER tables or optional columns
        let minURL = tempDir.appendingPathComponent("Minimal.sqlite")
        var minWriter: OpaquePointer?
        XCTAssertEqual(sqlite3_open_v2(minURL.path, &minWriter, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, nil), SQLITE_OK)
        defer { if let minWriter { sqlite3_close(minWriter) } }
        let minDb = try XCTUnwrap(minWriter)
        try execSQL(minDb, """
        CREATE TABLE ZWACHATSESSION (Z_PK INTEGER PRIMARY KEY, ZCONTACTJID TEXT, ZPARTNERNAME TEXT);
        CREATE TABLE ZWAMESSAGE (Z_PK INTEGER PRIMARY KEY, ZCHATSESSION INTEGER, ZISFROMME INTEGER, ZMESSAGEDATE REAL, ZTEXT TEXT);
        INSERT INTO ZWACHATSESSION VALUES (1, '12036300010001@g.us', 'Minimal Group');
        INSERT INTO ZWAMESSAGE VALUES (9, 1, 0, 787755120.0, 'minimal hello');
        """)

        let minRes = WhatsAppReader.read(options: WhatsAppReadOptions(dbPath: minURL.path, afterPk: 0))
        XCTAssertTrue(minRes.ok, "Minimal schema failed: \(minRes.errorCode ?? "nil")")
        XCTAssertEqual(minRes.messages?.count, 1)
        XCTAssertEqual(minRes.messages?[0].sender, "Minimal Group")
        XCTAssertEqual(minRes.messages?[0].text, "minimal hello")
        XCTAssertNil(minRes.messages?[0].mediaPath)
        XCTAssertEqual(minRes.messages?[0].mediaMissing, false)
    }

    func testSqliteBusyMapsToSqliteBusyErrorCode() throws {
        let dbURL = tempDir.appendingPathComponent("Busy.sqlite")
        var writer: OpaquePointer?
        XCTAssertEqual(sqlite3_open_v2(dbURL.path, &writer, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, nil), SQLITE_OK)
        defer { if let writer { sqlite3_close(writer) } }
        let db = try XCTUnwrap(writer)

        // Rollback journal + EXCLUSIVE lock blocks concurrent readers with SQLITE_BUSY.
        try execSQL(db, """
        PRAGMA journal_mode=DELETE;
        CREATE TABLE ZWACHATSESSION (Z_PK INTEGER PRIMARY KEY, ZCONTACTJID TEXT, ZPARTNERNAME TEXT, ZSESSIONTYPE INTEGER, ZLASTMESSAGEDATE REAL);
        CREATE TABLE ZWAMESSAGE (Z_PK INTEGER PRIMARY KEY, ZCHATSESSION INTEGER, ZISFROMME INTEGER, ZMESSAGEDATE REAL, ZFROMJID TEXT, ZTEXT TEXT);
        INSERT INTO ZWACHATSESSION VALUES (1, '10001@s.whatsapp.net', 'Demo', 0, 787755120.0);
        BEGIN EXCLUSIVE;
        INSERT INTO ZWAMESSAGE VALUES (1, 1, 0, 787755120.0, '', 'locked row');
        """)
        defer { _ = sqlite3_exec(db, "ROLLBACK;", nil, nil, nil) }

        let res = WhatsAppReader.read(options: WhatsAppReadOptions(dbPath: dbURL.path, afterPk: 0))
        XCTAssertFalse(res.ok)
        XCTAssertEqual(res.errorCode, "sqlite_busy")
        XCTAssertFalse(res.hasMore)
        XCTAssertEqual(res.scannedCount, 0)
    }

    func testSessionsOnlyOmitsMessagesAndNeverQueriesZTEXT() throws {
        let dbURL = tempDir.appendingPathComponent("SessionsOnly.sqlite")
        var writer: OpaquePointer?
        XCTAssertEqual(sqlite3_open_v2(dbURL.path, &writer, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, nil), SQLITE_OK)
        defer { if let writer { sqlite3_close(writer) } }
        let db = try XCTUnwrap(writer)

        // Intentionally omit ZWAMESSAGE completely to prove --sessions-only never queries ZTEXT/ZWAMESSAGE,
        // and verify strictly @g.us group sessions are returned while @lid, @s.whatsapp.net, status@broadcast, and @newsletter are excluded.
        try execSQL(db, """
        CREATE TABLE ZWACHATSESSION (
            Z_PK INTEGER PRIMARY KEY,
            ZCONTACTJID TEXT,
            ZPARTNERNAME TEXT,
            ZSESSIONTYPE INTEGER,
            ZLASTMESSAGEDATE REAL
        );
        INSERT INTO ZWACHATSESSION VALUES (7, 'demo@g.us', 'Demo Group', 1, 787755120.0);
        INSERT INTO ZWACHATSESSION VALUES (8, '123456@lid', 'Personal LID DM', 0, 787755200.0);
        INSERT INTO ZWACHATSESSION VALUES (9, '8613800000000@s.whatsapp.net', 'Direct DM', 0, 787755210.0);
        INSERT INTO ZWACHATSESSION VALUES (10, 'status@broadcast', 'Status Broadcast', 2, 787755220.0);
        INSERT INTO ZWACHATSESSION VALUES (11, '120363999@newsletter', 'Official Channel', 3, 787755230.0);
        """)

        let res = WhatsAppReader.read(options: WhatsAppReadOptions(dbPath: dbURL.path, afterPk: 0, sessionsOnly: true))
        XCTAssertTrue(res.ok)
        XCTAssertNil(res.messages)
        XCTAssertFalse(res.hasMore)
        XCTAssertEqual(res.scannedCount, 0)
        XCTAssertEqual(res.sessions.count, 1)
        XCTAssertEqual(res.sessions[0].jid, "demo@g.us")
    }

    func testGroupOnlyMessageFilterExcludesDmsLidAndBroadcastsEvenIfRequested() throws {
        let dbURL = tempDir.appendingPathComponent("GroupOnly.sqlite")
        var writer: OpaquePointer?
        XCTAssertEqual(sqlite3_open_v2(dbURL.path, &writer, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, nil), SQLITE_OK)
        defer { if let writer { sqlite3_close(writer) } }
        let db = try XCTUnwrap(writer)
        try createBaseSchema(db)

        try execSQL(db, """
        INSERT INTO ZWACHATSESSION VALUES (1, '120363000088@G.US', 'Upper Group', 1, 787755120.0);
        INSERT INTO ZWACHATSESSION VALUES (2, '10001@s.whatsapp.net', 'DM User', 0, 787755125.0);
        INSERT INTO ZWACHATSESSION VALUES (3, '99999@lid', 'LID User', 0, 787755126.0);
        INSERT INTO ZWACHATSESSION VALUES (4, 'status@broadcast', 'Broadcast', 2, 787755127.0);
        INSERT INTO ZWACHATSESSION VALUES (5, 'news@newsletter', 'Newsletter', 3, 787755128.0);
        INSERT INTO ZWAMESSAGE VALUES (1, 1, 0, 787755120.0, 'member@s.whatsapp.net', 'group msg', NULL);
        INSERT INTO ZWAMESSAGE VALUES (2, 2, 0, 787755125.0, '10001@s.whatsapp.net', 'dm msg', NULL);
        INSERT INTO ZWAMESSAGE VALUES (3, 3, 0, 787755126.0, '99999@lid', 'lid msg', NULL);
        INSERT INTO ZWAMESSAGE VALUES (4, 4, 0, 787755127.0, 'status@broadcast', 'broadcast msg', NULL);
        INSERT INTO ZWAMESSAGE VALUES (5, 5, 0, 787755128.0, 'news@newsletter', 'newsletter msg', NULL);
        """)

        // Unfiltered read still excludes all non-@g.us rows while advancing maxPk across all 5 rows
        let allRes = WhatsAppReader.read(options: WhatsAppReadOptions(dbPath: dbURL.path, afterPk: 0))
        XCTAssertTrue(allRes.ok)
        XCTAssertEqual(allRes.maxPk, 5)
        XCTAssertEqual(allRes.messages?.map(\.pk), [1])

        // Even if a caller explicitly requests DM/LID/broadcast JIDs, fail closed to group-only
        let explicitNonGroup = WhatsAppReader.read(
            options: WhatsAppReadOptions(
                dbPath: dbURL.path,
                afterPk: 0,
                jids: ["10001@s.whatsapp.net", "99999@lid", "status@broadcast", "news@newsletter"]
            )
        )
        XCTAssertTrue(explicitNonGroup.ok)
        XCTAssertEqual(explicitNonGroup.messages?.count, 0)
    }

    func testEmptyFilterJidsFailsClosedWithZeroRows() throws {
        let dbURL = tempDir.appendingPathComponent("EmptyJids.sqlite")
        var writer: OpaquePointer?
        XCTAssertEqual(sqlite3_open_v2(dbURL.path, &writer, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, nil), SQLITE_OK)
        defer { if let writer { sqlite3_close(writer) } }
        let db = try XCTUnwrap(writer)
        try createBaseSchema(db)

        try execSQL(db, """
        INSERT INTO ZWACHATSESSION VALUES (1, 'private1@s.whatsapp.net', 'Private Contact', 0, 787755120.0);
        INSERT INTO ZWACHATSESSION VALUES (2, '120363000099@g.us', 'Demo Group', 1, 787755130.0);
        INSERT INTO ZWAMESSAGE VALUES (1, 1, 0, 787755120.0, 'private1@s.whatsapp.net', 'private msg 1', NULL);
        INSERT INTO ZWAMESSAGE VALUES (2, 2, 0, 787755125.0, '10001@s.whatsapp.net', 'group msg 2', NULL);
        INSERT INTO ZWAMESSAGE VALUES (3, 1, 1, 787755130.0, '', 'private msg 3', NULL);
        """)

        // Explicit empty Set([]) MUST fail closed (0 messages returned, never dump private chats).
        let emptyFilterRes = WhatsAppReader.read(
            options: WhatsAppReadOptions(
                dbPath: dbURL.path,
                afterPk: 0,
                jids: Set([])
            )
        )
        XCTAssertTrue(emptyFilterRes.ok)
        XCTAssertNil(emptyFilterRes.errorCode)
        XCTAssertEqual(emptyFilterRes.messages?.count, 0, "Explicit empty jids set must fail closed and return 0 rows")

        // Control: explicit non-empty whitelist still returns only matching rows.
        let filteredRes = WhatsAppReader.read(
            options: WhatsAppReadOptions(
                dbPath: dbURL.path,
                afterPk: 0,
                jids: ["120363000099@g.us"]
            )
        )
        XCTAssertTrue(filteredRes.ok)
        XCTAssertEqual(filteredRes.messages?.map(\.pk), [2])
    }

    func testGroupMessagePopulatesAndSerializesChatName() throws {
        let dbURL = tempDir.appendingPathComponent("ChatName.sqlite")
        var writer: OpaquePointer?
        XCTAssertEqual(sqlite3_open_v2(dbURL.path, &writer, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, nil), SQLITE_OK)
        defer { if let writer { sqlite3_close(writer) } }
        let db = try XCTUnwrap(writer)
        try createBaseSchema(db)

        try execSQL(db, """
        INSERT INTO ZWACHATSESSION VALUES (1, '120363000123@g.us', '  Demo Ops Group  ', 1, 787755120.0);
        INSERT INTO ZWAMESSAGE VALUES (1, 1, 0, 787755120.0, '10001@s.whatsapp.net', 'status update', NULL);
        """)

        let res = WhatsAppReader.read(options: WhatsAppReadOptions(dbPath: dbURL.path, afterPk: 0))
        XCTAssertTrue(res.ok)
        let msg = try XCTUnwrap(res.messages?.first)
        XCTAssertEqual(msg.chatName, "Demo Ops Group")

        let encoded = try JSONEncoder().encode(msg)
        let jsonObj = try XCTUnwrap(try JSONSerialization.jsonObject(with: encoded) as? [String: Any])
        XCTAssertEqual(jsonObj["chat_name"] as? String, "Demo Ops Group")

        // Backwards compatibility: legacy JSON without "chat_name" decodes to ""
        let legacyJSON = """
        {"pk":2,"chat_session":1,"jid":"120363000123@g.us","is_from_me":false,"message_date_unix":1766062320,"sender":"Demo","text":"hi","media_path":null,"media_missing":false}
        """
        let legacyMsg = try JSONDecoder().decode(WhatsAppMessage.self, from: Data(legacyJSON.utf8))
        XCTAssertEqual(legacyMsg.chatName, "")
    }
}
