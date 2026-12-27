import Darwin
import Foundation
import SQLite3
import XCTest
@testable import WorkbenchBridge

final class BridgeContractTests: XCTestCase {
    private var tempDir: URL!

    override func setUpWithError() throws {
        tempDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("wb-contract-test-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
    }

    override func tearDownWithError() throws {
        if let tempDir {
            try? FileManager.default.removeItem(at: tempDir)
        }
    }

    func testConfigStoreAtomicSaveAndFailClosedValidation() throws {
        let store = ConfigStore(assistantHome: tempDir)
        var cfg = MonitorConfig()
        cfg.llm.baseUrl = "https://api.example.com/v1"
        cfg.channels.wechat.wave1ChatIds = ["50000000001@chatroom"]
        cfg.channels.invoice.expectedBuyerTaxId = "91310000MA1FL8XQ30"
        try store.saveMonitorConfig(cfg)

        let loaded = try store.loadMonitorConfig()
        XCTAssertEqual(loaded.schemaVersion, 1)
        XCTAssertTrue(loaded.global.redactOutbound)
        XCTAssertEqual(loaded.channels.wechat.wave1ChatIds, ["50000000001@chatroom"])
        XCTAssertEqual(loaded.channels.invoice.expectedBuyerTaxId, "91310000MA1FL8XQ30")
        XCTAssertEqual(store.configLockURL.lastPathComponent, "monitor_config.lock")
        XCTAssertTrue(FileManager.default.fileExists(atPath: store.configLockURL.path))
        XCTAssertFalse(
            FileManager.default.fileExists(atPath: store.locksDirURL.appendingPathComponent("config.lock").path),
            "Legacy locks/config.lock must not be created"
        )

        // Fail closed on bad schema_version
        var badVersion = loaded
        badVersion.schemaVersion = 99
        XCTAssertThrowsError(try ConfigStore.validate(badVersion))

        // Fail closed on redact_outbound = false
        var badRedact = loaded
        badRedact.global.redactOutbound = false
        XCTAssertThrowsError(try ConfigStore.validate(badRedact))

        // Fail closed on zero flood thresholds, zero llm timeout, and zero task interval/timeout
        var badFloodMsgs = loaded
        badFloodMsgs.global.floodThresholdMsgs = 0
        XCTAssertThrowsError(try ConfigStore.validate(badFloodMsgs))

        var badFloodHours = loaded
        badFloodHours.global.floodThresholdHours = 0
        XCTAssertThrowsError(try ConfigStore.validate(badFloodHours))

        var badLlmTimeout = loaded
        badLlmTimeout.llm.timeoutSec = 0
        XCTAssertThrowsError(try ConfigStore.validate(badLlmTimeout))

        var badTaskInterval = loaded
        badTaskInterval.tasks["collect_wechat"] = TaskConfig(enabled: false, intervalSec: 0, timeoutSec: 120, dryRun: true)
        XCTAssertThrowsError(try ConfigStore.validate(badTaskInterval))

        var badTaskTimeout = loaded
        badTaskTimeout.tasks["collect_wechat"] = TaskConfig(enabled: false, intervalSec: 900, timeoutSec: 0, dryRun: true)
        XCTAssertThrowsError(try ConfigStore.validate(badTaskTimeout))

        // Fail closed on invalid channels.wechat.mcp_url (must be loopback when non-empty)
        for badMcp in [
            "http://10.0.0.5:21454/mcp",
            "http://example.com/mcp",
            "ftp://127.0.0.1:21454/mcp",
            "http://127.0.0.2:21454/mcp",
            "http://[::1%25lo0]:21454/mcp"
        ] {
            var badCfg = loaded
            badCfg.channels.wechat.mcpUrl = badMcp
            XCTAssertThrowsError(try ConfigStore.validate(badCfg), "Expected mcp_url rejected: \(badMcp)")
        }
        for okMcp in ["http://127.0.0.1:21454/mcp", "http://localhost:21454/mcp", "http://[::1]:21454/mcp"] {
            var okCfg = loaded
            okCfg.channels.wechat.mcpUrl = okMcp
            XCTAssertNoThrow(try ConfigStore.validate(okCfg), "Expected loopback mcp_url allowed: \(okMcp)")
        }

        // Fail closed on unsafe channels.invoice.ledger_filename
        for badLedger in [
            "../evil.xlsx",
            "sub/ledger.xlsx",
            "sub\\ledger.xlsx",
            ".hidden.xlsx",
            "~$locked.xlsx",
            ".xlsx",
            "ledger.csv",
            "ledger.xlsx.txt",
            "bad\0.xlsx"
        ] {
            var badCfg = loaded
            badCfg.channels.invoice.ledgerFilename = badLedger
            XCTAssertThrowsError(try ConfigStore.validate(badCfg), "Expected ledger_filename rejected: \(badLedger)")
        }
        for okLedger in ["reimbursement_ledger.xlsx", "发票台账.xlsx"] {
            var okCfg = loaded
            okCfg.channels.invoice.ledgerFilename = okLedger
            XCTAssertNoThrow(try ConfigStore.validate(okCfg), "Expected ledger_filename allowed: \(okLedger)")
        }

        // Fail closed on forbidden system/home channels.invoice.root_dir
        let homeDir = FileManager.default.homeDirectoryForCurrentUser.path
        for badRoot in ["/", "/etc", "/etc/hosts", "/usr", "/System", "/Library", "/tmp", "/private/tmp", "/var", "~", homeDir] {
            var badCfg = loaded
            badCfg.channels.invoice.rootDir = badRoot
            XCTAssertThrowsError(try ConfigStore.validate(badCfg), "Expected invoice.root_dir rejected: \(badRoot)")
        }
        for okRoot in ["/tmp/wb_nested_invoices", "~/demo_invoices", "$ASSISTANT_HOME/invoices"] {
            var okCfg = loaded
            okCfg.channels.invoice.rootDir = okRoot
            XCTAssertNoThrow(try ConfigStore.validate(okCfg), "Expected invoice.root_dir allowed: \(okRoot)")
        }

        // Focused locked RMW updates only the targeted task under locks/monitor_config.lock
        let rmwUpdated = try store.updateMonitorConfigLocked { diskCfg in
            var t = diskCfg.tasks["collect_dev"] ?? TaskConfig()
            t.enabled = true
            diskCfg.tasks["collect_dev"] = t
        }
        XCTAssertEqual(rmwUpdated.tasks["collect_dev"]?.enabled, true)
        XCTAssertEqual(try store.loadMonitorConfig().tasks["collect_dev"]?.enabled, true)
        XCTAssertEqual(try store.loadMonitorConfig().channels.wechat.wave1ChatIds, ["50000000001@chatroom"])

        // Fail closed on empty or whitespace-only default_model
        var emptyModel = loaded
        emptyModel.llm.defaultModel = "   \t\n "
        XCTAssertThrowsError(try ConfigStore.validate(emptyModel)) { err in
            XCTAssertEqual(err as? ConfigStoreError, .emptyDefaultModel)
        }

        // Fail closed on identical notify_window start/end
        var sameWindow = loaded
        sameWindow.global.notifyWindow = "09:00-09:00"
        XCTAssertThrowsError(try ConfigStore.validate(sameWindow))

        // Fail closed on non-HTTPS non-loopback URL
        var badURL = loaded
        badURL.llm.baseUrl = "http://10.0.0.5/v1"
        badURL.llm.allowInsecureLocalTest = true
        XCTAssertThrowsError(try ConfigStore.validate(badURL))

        // Loopback allowed ONLY when allowInsecureLocalTest == true
        var blockedLoopback = loaded
        blockedLoopback.llm.baseUrl = "https://127.0.0.1:8080/v1"
        blockedLoopback.llm.allowInsecureLocalTest = false
        XCTAssertThrowsError(try ConfigStore.validate(blockedLoopback))

        var okLoopback = loaded
        okLoopback.llm.baseUrl = "http://127.0.0.1:8080/v1"
        okLoopback.llm.allowInsecureLocalTest = true
        XCTAssertNoThrow(try ConfigStore.validate(okLoopback))
    }

    func testModelsDefaultsRedactAddressInvoiceTaxIdAndDaemonHealth() throws {
        // GlobalConfig.allowHardP0Night defaults to true (matching Rust core/src/config.rs)
        let defaultGlobal = GlobalConfig()
        XCTAssertTrue(defaultGlobal.allowHardP0Night)
        XCTAssertTrue(defaultGlobal.redactOutbound)
        let decodedEmptyGlobal = try JSONDecoder().decode(GlobalConfig.self, from: Data("{}".utf8))
        XCTAssertEqual(decodedEmptyGlobal, defaultGlobal)
        XCTAssertTrue(decodedEmptyGlobal.allowHardP0Night)

        // TaskConfig defaults must be fail-closed: enabled = false, dryRun = true
        let defaultTask = TaskConfig()
        XCTAssertFalse(defaultTask.enabled)
        XCTAssertEqual(defaultTask.intervalSec, 900)
        XCTAssertEqual(defaultTask.timeoutSec, 120)
        XCTAssertTrue(defaultTask.dryRun)

        let decodedEmptyTask = try JSONDecoder().decode(TaskConfig.self, from: Data("{}".utf8))
        XCTAssertEqual(decodedEmptyTask, defaultTask)

        // RedactCounts uses "address" (matching Rust core/src/redact.rs)
        let redactJSON = """
        {"redacted":"[ADDR_1]","total_replacements":6,"counts":{"phone":1,"tax_id":1,"bank_acct":1,"otp":1,"id_card":1,"address":1}}
        """
        let redactResp = try JSONDecoder().decode(RedactTestResponse.self, from: Data(redactJSON.utf8))
        XCTAssertEqual(redactResp.counts.address, 1)
        let reencoded = try JSONEncoder().encode(redactResp.counts)
        let reencodedObj = try XCTUnwrap(try JSONSerialization.jsonObject(with: reencoded) as? [String: Any])
        XCTAssertEqual(reencodedObj["address"] as? Int, 1)
        XCTAssertNil(reencodedObj["addr"])

        // Old health.json missing rss_mb, fd_count, scys_last_used_at still decodes cleanly
        let legacyHealthJSON = """
        {
          "schema_version": 1,
          "updated_at": "2026-12-20T09:00:00+08:00",
          "daemon": { "pid": 42, "started_at": "2026-12-20T08:00:00+08:00" },
          "checks": { "db_integrity_ok": true }
        }
        """
        let legacyHealth = try JSONDecoder().decode(HealthState.self, from: Data(legacyHealthJSON.utf8))
        XCTAssertEqual(legacyHealth.daemon.pid, 42)
        XCTAssertEqual(legacyHealth.daemon.rssMb, 0)
        XCTAssertEqual(legacyHealth.daemon.fdCount, 0)
        XCTAssertEqual(legacyHealth.checks.scysLastUsedAt, "")

        // New health.json with rss_mb & fd_count decodes accurately
        let modernHealthJSON = """
        {
          "schema_version": 1,
          "daemon": { "pid": 99, "rss_mb": 48.5, "fd_count": 37 },
          "checks": { "scys_last_used_at": "2026-12-20T10:00:00+08:00" }
        }
        """
        let modernHealth = try JSONDecoder().decode(HealthSnapshot.self, from: Data(modernHealthJSON.utf8))
        XCTAssertEqual(modernHealth.daemon.rssMb, 48.5)
        XCTAssertEqual(modernHealth.daemon.fdCount, 37)
        XCTAssertEqual(modernHealth.checks.scysLastUsedAt, "2026-12-20T10:00:00+08:00")

        // Verify SwiftUI-compatible WritableKeyPath on @Defaulted properties
        let _: WritableKeyPath<GlobalConfig, String> = \.notifyWindow
        let _: WritableKeyPath<InvoiceConfig, String> = \.expectedBuyerTaxId
        let _: WritableKeyPath<TaskConfig, Bool> = \.dryRun
    }

    func testConfigStorePreservesUnknownKeysRollingSnapshotsAndOfflineRollback() throws {
        let store = ConfigStore(assistantHome: tempDir)

        // Seed monitor_config.json with unknown top-level, nested channel, and per-task keys
        let initialJSON = """
        {
          "schema_version": 1,
          "future_top_flag": true,
          "global": {
            "paused": false,
            "notify_window": "09:00-23:00",
            "redact_outbound": true,
            "future_global_note": "keep_global"
          },
          "llm": {
            "base_url": "https://api.example.com/v1",
            "default_model": "gpt-4o-mini",
            "task_models": { "collect_wechat": "gpt-4o" }
          },
          "tasks": {
            "collect_wechat": { "enabled": false, "interval_sec": 900, "timeout_sec": 120, "dry_run": true, "custom_task_meta": 99 }
          },
          "channels": {
            "wechat": { "mcp_url": "http://127.0.0.1:21454/mcp", "future_wechat_opt": "keep_me" },
            "invoice": { "expected_buyer_name": "Acme Corp", "expected_buyer_tax_id": "91310000MA1FL8XQ30" }
          },
          "groups": {}
        }
        """
        try Data(initialJSON.utf8).write(to: store.monitorConfigURL)

        var cfg = try store.loadMonitorConfig()
        XCTAssertEqual(cfg.llm.taskModels["collect_wechat"], "gpt-4o")
        XCTAssertEqual(cfg.channels.invoice.expectedBuyerTaxId, "91310000MA1FL8XQ30")

        // Edit config, clear task_models, and save
        cfg.global.notifyWindow = "08:30-22:30"
        cfg.llm.taskModels.removeAll()
        try store.saveMonitorConfig(cfg)

        // Verify unknown keys survived while cleared task_models did NOT resurrect
        let rawSaved = try Data(contentsOf: store.monitorConfigURL)
        let savedObj = try XCTUnwrap(try JSONSerialization.jsonObject(with: rawSaved) as? [String: Any])
        XCTAssertEqual(savedObj["future_top_flag"] as? Bool, true)
        XCTAssertEqual((savedObj["global"] as? [String: Any])?["future_global_note"] as? String, "keep_global")
        XCTAssertEqual(((savedObj["channels"] as? [String: Any])?["wechat"] as? [String: Any])?["future_wechat_opt"] as? String, "keep_me")
        XCTAssertEqual(((savedObj["tasks"] as? [String: Any])?["collect_wechat"] as? [String: Any])?["custom_task_meta"] as? Int, 99)
        let savedTaskModels = try XCTUnwrap((savedObj["llm"] as? [String: Any])?["task_models"] as? [String: Any])
        XCTAssertTrue(savedTaskModels.isEmpty, "Removed task_models entry must not resurrect on save")

        // Verify both pre-save (09:00-23:00) and post-save (08:30-22:30) snapshots exist with 0600 mode
        let snapsAfterFirstEdit = store.listConfigSnapshots()
        XCTAssertEqual(snapsAfterFirstEdit.count, 2)
        for snap in snapsAfterFirstEdit {
            let attrs = try FileManager.default.attributesOfItem(atPath: snap.path.path)
            let perms = (attrs[.posixPermissions] as? NSNumber)?.intValue
            XCTAssertEqual(perms, 0o600, "Snapshot \(snap.filename) must have 0600 permissions")
        }

        // Offline rollback (no daemon running) to oldest snapshot restores 09:00-23:00 and unknown keys
        let oldestSnap = try XCTUnwrap(snapsAfterFirstEdit.last)
        let rolledBack = try store.rollbackSnapshot(oldestSnap.filename)
        XCTAssertEqual(rolledBack.global.notifyWindow, "09:00-23:00")
        XCTAssertEqual(rolledBack.llm.taskModels["collect_wechat"], "gpt-4o")
        XCTAssertEqual(try store.loadMonitorConfig().global.notifyWindow, "09:00-23:00")

        // Reject snapshot path traversal fail-closed
        for badName in ["", "../monitor_config.json", "sub/snap.json", "snap.txt", ".hidden.json"] {
            XCTAssertThrowsError(try store.rollbackSnapshot(badName)) { err in
                XCTAssertEqual(err as? ConfigStoreError, .invalidSnapshotName(badName))
            }
        }

        // Rolling cap: 12 distinct saves keep at most 10 snapshots
        for i in 1...12 {
            var next = cfg
            next.global.floodThresholdMsgs = UInt32(50 + i)
            try store.saveMonitorConfig(next)
        }
        XCTAssertEqual(store.listConfigSnapshots().count, ConfigStore.maxConfigSnapshots)
    }

    func testSSRFValidationIPv6AndRedirectBlocking() async throws {
        // Blocked URLs (IPv4 private/CGNAT/link-local/multicast/unspecified/legacy, IPv6 private/link-local/mapped/loopback, .local)
        let blockedWithoutLocalTest = [
            "http://api.example.com/v1",
            "https://127.0.0.1/v1",
            "https://localhost/v1",
            "https://[::1]/v1",
            "https://10.0.0.1/v1",
            "https://172.16.0.1/v1",
            "https://192.168.1.10/v1",
            "https://169.254.169.254/latest/meta-data",
            "https://100.64.0.1/v1",
            "https://0.0.0.0/v1",
            "https://224.0.0.1/v1",
            "https://127.1/v1",
            "https://2130706433/v1",
            "https://[fe80::1]/v1",
            "https://[fc00::1]/v1",
            "https://[fd12:3456::1]/v1",
            "https://[::]/v1",
            "https://[ff02::1]/v1",
            "https://[::ffff:127.0.0.1]/v1",
            "https://[::ffff:169.254.169.254]/v1",
            "https://[fe80::1%25en0]/v1",
            "https://printer.local/v1",
            "https://api.localhost/v1"
        ]
        for url in blockedWithoutLocalTest {
            XCTAssertFalse(ConfigStore.isValidLlmBaseUrl(url, allowInsecureLocalTest: false), "Expected blocked: \(url)")
        }

        // Even with allowInsecureLocalTest == true, non-loopback & IPv4-mapped loopback stay blocked
        for url in [
            "https://10.0.0.1/v1",
            "https://127.0.0.2/v1",
            "https://[fe80::1]/v1",
            "https://[::ffff:127.0.0.1]/v1",
            "http://192.168.1.1/v1",
            "https://printer.local/v1"
        ] {
            XCTAssertFalse(ConfigStore.isValidLlmBaseUrl(url, allowInsecureLocalTest: true), "Expected blocked even in local test mode: \(url)")
        }

        // Allowed URLs
        XCTAssertTrue(ConfigStore.isValidLlmBaseUrl("https://api.example.com/v1", allowInsecureLocalTest: false))
        XCTAssertTrue(ConfigStore.isValidLlmBaseUrl("https://1.1.1.1/v1", allowInsecureLocalTest: false))
        XCTAssertTrue(ConfigStore.isValidLlmBaseUrl("https://[2606:4700:4700::1111]/v1", allowInsecureLocalTest: false))
        XCTAssertTrue(ConfigStore.isValidLlmBaseUrl("http://127.0.0.1:8080/v1", allowInsecureLocalTest: true))
        XCTAssertTrue(ConfigStore.isValidLlmBaseUrl("http://[::1]:8080/v1", allowInsecureLocalTest: true))
        XCTAssertTrue(ConfigStore.isValidLlmBaseUrl("http://localhost:8080/v1", allowInsecureLocalTest: true))

        // Live loopback HTTP server verifying:
        // (1) Redirect target is NEVER followed; testLlmConnectivity throws redirectBlocked(302)
        // (2) Direct 200 OK succeeds and returns resolved 127.0.0.1
        // (3) allowInsecureLocalTest=false blocks BEFORE connecting
        let (targetFd, targetPort) = try bindLoopbackTCPServer()
        defer { Darwin.close(targetFd) }
        var targetHitCount: Int32 = 0
        let targetQueue = DispatchQueue(label: "wb.ssrf.redirect.target")
        targetQueue.async {
            let client = Darwin.accept(targetFd, nil, nil)
            if client >= 0 {
                OSAtomicIncrement32(&targetHitCount)
                let resp = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK"
                _ = resp.withCString { Darwin.write(client, $0, strlen($0)) }
                Darwin.close(client)
            }
        }

        let (redirectFd, redirectPort) = try bindLoopbackTCPServer()
        defer { Darwin.close(redirectFd) }
        let redirectDone = expectation(description: "redirect server served 302")
        DispatchQueue.global(qos: .userInitiated).async {
            let client = Darwin.accept(redirectFd, nil, nil)
            if client >= 0 {
                defer { Darwin.close(client) }
                var buf = [UInt8](repeating: 0, count: 1024)
                let n = Darwin.read(client, &buf, buf.count)
                let reqStr = n > 0 ? String(decoding: buf[0..<n], as: UTF8.self) : ""
                let response: String
                if reqStr.hasPrefix("GET /v1/models ") {
                    response = "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:\(targetPort)/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    response = "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                }
                _ = response.withCString { Darwin.write(client, $0, strlen($0)) }
            }
            redirectDone.fulfill()
        }

        do {
            _ = try await ConfigStore.testLlmConnectivity(
                baseUrl: "http://127.0.0.1:\(redirectPort)/v1",
                apiKey: nil,
                allowInsecureLocalTest: true,
                timeoutSec: 5
            )
            XCTFail("Expected HTTP 302 redirect to be blocked")
        } catch let err as ConfigStoreError {
            XCTAssertEqual(err, .redirectBlocked(302))
        }
        await fulfillment(of: [redirectDone], timeout: 3.0)
        XCTAssertEqual(targetHitCount, 0, "Redirect destination must NEVER be contacted")

        // Direct 200 OK on loopback when allowInsecureLocalTest=true
        let (okFd, okPort) = try bindLoopbackTCPServer()
        defer { Darwin.close(okFd) }
        let okDone = expectation(description: "ok server served 200")
        DispatchQueue.global(qos: .userInitiated).async {
            let client = Darwin.accept(okFd, nil, nil)
            if client >= 0 {
                defer { Darwin.close(client) }
                var buf = [UInt8](repeating: 0, count: 1024)
                let n = Darwin.read(client, &buf, buf.count)
                let reqStr = n > 0 ? String(decoding: buf[0..<n], as: UTF8.self) : ""
                let resp = reqStr.hasPrefix("GET /v1/models ")
                    ? "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"data\":[]}"
                    : "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                _ = resp.withCString { Darwin.write(client, $0, strlen($0)) }
            }
            okDone.fulfill()
        }

        let connRes = try await ConfigStore.testLlmConnectivity(
            baseUrl: "http://127.0.0.1:\(okPort)/v1",
            apiKey: "sk-demo-test",
            allowInsecureLocalTest: true,
            timeoutSec: 5
        )
        await fulfillment(of: [okDone], timeout: 3.0)
        XCTAssertEqual(connRes.statusCode, 200)
        XCTAssertTrue(connRes.resolvedAddresses.contains("127.0.0.1"))

        // Loopback refused BEFORE connecting when allowInsecureLocalTest == false
        do {
            _ = try await ConfigStore.testLlmConnectivity(
                baseUrl: "http://127.0.0.1:\(okPort)/v1",
                allowInsecureLocalTest: false,
                timeoutSec: 2
            )
            XCTFail("Expected loopback blocked when allowInsecureLocalTest == false")
        } catch let err as ConfigStoreError {
            guard case .invalidLlmBaseUrl = err else {
                XCTFail("Unexpected error: \(err)")
                return
            }
        }

        // Streaming > 64 KiB body is bounded via session.bytes(for:) without hanging or OOM
        let (bigFd, bigPort) = try bindLoopbackTCPServer()
        defer { Darwin.close(bigFd) }
        DispatchQueue.global(qos: .userInitiated).async {
            let client = Darwin.accept(bigFd, nil, nil)
            if client >= 0 {
                defer { Darwin.close(client) }
                var buf = [UInt8](repeating: 0, count: 1024)
                _ = Darwin.read(client, &buf, buf.count)
                let bodyLen = 192 * 1024
                let header = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: \(bodyLen)\r\nConnection: close\r\n\r\n"
                _ = header.withCString { Darwin.write(client, $0, strlen($0)) }
                let chunk = [UInt8](repeating: UInt8(ascii: "x"), count: 16 * 1024)
                var remaining = bodyLen
                while remaining > 0 {
                    let toWrite = min(remaining, chunk.count)
                    let written = chunk.withUnsafeBytes { raw in
                        Darwin.write(client, raw.baseAddress, toWrite)
                    }
                    if written <= 0 { break }
                    remaining -= written
                }
            }
        }
        let boundedRes = try await ConfigStore.testLlmConnectivity(
            baseUrl: "http://127.0.0.1:\(bigPort)/v1",
            apiKey: nil,
            allowInsecureLocalTest: true,
            timeoutSec: 5
        )
        XCTAssertEqual(boundedRes.statusCode, 200)
    }

    func testIPCClientLoopbackUDSRoundtrip() throws {
        // Keep socket path short (< 104 bytes on macOS sockaddr_un.sun_path)
        let sockDir = URL(fileURLWithPath: "/tmp/wb-ipc-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(at: sockDir, withIntermediateDirectories: true)
        XCTAssertEqual(chmod(sockDir.path, 0o700), 0)
        defer { try? FileManager.default.removeItem(at: sockDir) }

        let sockPath = sockDir.appendingPathComponent("ipc.sock").path
        let serverFd = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        XCTAssertGreaterThanOrEqual(serverFd, 0)
        defer { Darwin.close(serverFd) }

        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let pathBytes = sockPath.utf8CString
        withUnsafeMutableBytes(of: &addr.sun_path) { dst in
            pathBytes.withUnsafeBytes { src in
                dst.copyMemory(from: src)
            }
        }
        let addrLen = socklen_t(MemoryLayout<sockaddr_un>.offset(of: \.sun_path)! + pathBytes.count)
        let bindRc = withUnsafePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                Darwin.bind(serverFd, sockPtr, addrLen)
            }
        }
        XCTAssertEqual(bindRc, 0)
        XCTAssertEqual(Darwin.listen(serverFd, 4), 0)

        let serverQueue = DispatchQueue(label: "wb.ipc.test.server")
        let serverDone = expectation(description: "UDS server handled request")
        serverQueue.async {
            let clientFd = Darwin.accept(serverFd, nil, nil)
            if clientFd >= 0 {
                defer { Darwin.close(clientFd) }
                var buf = [UInt8](repeating: 0, count: 2048)
                let n = Darwin.read(clientFd, &buf, buf.count)
                if n > 0,
                   let req = try? JSONDecoder().decode(IPCRequest.self, from: Data(buf[0..<n])) {
                    let resp = IPCResponse(
                        id: req.id,
                        ok: true,
                        data: .object(["cmd_echo": .string(req.cmd)]),
                        error: nil
                    )
                    if var out = try? JSONEncoder().encode(resp) {
                        out.append(0x0A)
                        _ = out.withUnsafeBytes { raw in
                            Darwin.write(clientFd, raw.baseAddress, raw.count)
                        }
                    }
                }
            }
            serverDone.fulfill()
        }

        let client = IPCClient(socketPath: sockPath, timeoutSeconds: 3)
        let resp = try client.send(cmd: "status")
        wait(for: [serverDone], timeout: 3.0)

        XCTAssertTrue(resp.ok)
        XCTAssertEqual(resp.data?.objectValue?["cmd_echo"]?.stringValue, "status")
    }

    func testStoreReaderReadsHealthAndSingleConnectionDashboardSnapshot() throws {
        let reader = StoreReader(assistantHome: tempDir)

        // Missing DB returns empty snapshot cleanly
        let emptySnap = try reader.readDashboardSnapshot()
        XCTAssertTrue(emptySnap.runs.isEmpty)
        XCTAssertEqual(emptySnap.openItemsCount, 0)

        let health = HealthSnapshot(
            schemaVersion: 1,
            updatedAt: "2026-12-20T09:00:00+08:00",
            globalPaused: false,
            sources: [
                "collect_wechat": SourceHealth(status: "ok", latestEventAt: "2026-12-20T08:55:00+08:00", sourceUpdatedAt: "2026-12-20T08:55:00+08:00", lastOkFetchedAt: "2026-12-20T09:00:00+08:00", lastErr: "", consecutiveFails: 0, lastSample: "12 chats")
            ],
            daemon: DaemonHealth(pid: 1234, startedAt: "2026-12-20T08:00:00+08:00", larkEventPid: 1235, larkEventConnected: true, larkEventUptimeSec: 3600, lastReconnectAt: "", lastHeartbeatAt: "2026-12-20T09:00:00+08:00", rssMb: 64.2, fdCount: 41),
            checks: ChecksHealth(tccWhatsappOk: true, wechatMcpOk: true, larkCliOk: true, ghOk: true, whisperModelOk: false, scysLastUsedAt: "2026-12-19T12:00:00+08:00", diskFreeGb: 256.5, dbIntegrityOk: true)
        )
        let healthData = try JSONEncoder().encode(health)
        try ConfigStore.atomicWrite(data: healthData, to: reader.healthURL)

        let fmt = DateFormatter()
        fmt.locale = Locale(identifier: "en_US_POSIX")
        fmt.dateFormat = "yyyy-MM-dd"
        let today = fmt.string(from: Date())
        let month = String(today.prefix(7))

        var db: OpaquePointer?
        XCTAssertEqual(sqlite3_open_v2(reader.databaseURL.path, &db, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, nil), SQLITE_OK)
        defer { if let db { sqlite3_close(db) } }
        let sql = """
        CREATE TABLE events (id INTEGER PRIMARY KEY AUTOINCREMENT, channel TEXT NOT NULL, chat_id TEXT NOT NULL, msg_id TEXT NOT NULL, sender TEXT NOT NULL DEFAULT '', occurred_at TEXT NOT NULL, source_updated_at TEXT NOT NULL DEFAULT '', fetched_at TEXT NOT NULL, provenance TEXT NOT NULL, body TEXT NOT NULL);
        CREATE TABLE items (id INTEGER PRIMARY KEY AUTOINCREMENT, status TEXT NOT NULL);
        CREATE TABLE promises (id INTEGER PRIMARY KEY AUTOINCREMENT, status TEXT NOT NULL);
        CREATE TABLE llm_call_ledger (id INTEGER PRIMARY KEY AUTOINCREMENT, called_at TEXT NOT NULL, task_id TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'reserved');
        CREATE TABLE runs (id INTEGER PRIMARY KEY AUTOINCREMENT, task_id TEXT NOT NULL, started_at TEXT NOT NULL, finished_at TEXT NOT NULL, duration_ms INTEGER NOT NULL, exit_code INTEGER NOT NULL, status TEXT NOT NULL, coverage_range TEXT NOT NULL DEFAULT '', fetched_count INTEGER NOT NULL DEFAULT 0, inserted_count INTEGER NOT NULL DEFAULT 0, skipped_count INTEGER NOT NULL DEFAULT 0, redacted_count INTEGER NOT NULL DEFAULT 0, llm_calls INTEGER NOT NULL DEFAULT 0, est_tokens INTEGER NOT NULL DEFAULT 0, error_summary TEXT NOT NULL DEFAULT '');
        CREATE TABLE notifications (id INTEGER PRIMARY KEY AUTOINCREMENT, dedup_key TEXT NOT NULL UNIQUE, channel TEXT NOT NULL, priority TEXT NOT NULL, title TEXT NOT NULL, body_summary TEXT NOT NULL, open_message_id TEXT NOT NULL DEFAULT '', callback_token TEXT NOT NULL DEFAULT '', callback_update_count INTEGER NOT NULL DEFAULT 0, callback_expires_at TEXT, status TEXT NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
        CREATE TABLE pending_queue (id INTEGER PRIMARY KEY AUTOINCREMENT, dedup_key TEXT NOT NULL UNIQUE, priority TEXT NOT NULL, title TEXT NOT NULL, payload_json TEXT NOT NULL, available_after TEXT NOT NULL, status TEXT NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
        CREATE TABLE cursors (source_key TEXT PRIMARY KEY, latest_event_at TEXT NOT NULL DEFAULT '', source_updated_at TEXT NOT NULL DEFAULT '', last_ok_fetched_at TEXT NOT NULL DEFAULT '', last_ok_cursor TEXT NOT NULL DEFAULT '', processed_cursor TEXT NOT NULL DEFAULT '', writeback_status TEXT NOT NULL DEFAULT 'pending', last_err TEXT NOT NULL DEFAULT '', consecutive_fails INTEGER NOT NULL DEFAULT 0, meta_json TEXT NOT NULL DEFAULT '{}');
        CREATE TABLE invoice_jobs (id INTEGER PRIMARY KEY AUTOINCREMENT, source_sha256 TEXT NOT NULL, item_index INTEGER NOT NULL DEFAULT 0, invoice_code TEXT NOT NULL DEFAULT '', invoice_number TEXT NOT NULL DEFAULT '', invoice_date TEXT NOT NULL DEFAULT '', source_msg_id TEXT NOT NULL DEFAULT '', file_path TEXT NOT NULL, doc_kind TEXT NOT NULL, reimburse_mode TEXT, expense_type TEXT NOT NULL DEFAULT '', expense_content TEXT NOT NULL DEFAULT '', payment_method TEXT NOT NULL DEFAULT '', target_folder TEXT NOT NULL DEFAULT '', buyer_name TEXT NOT NULL DEFAULT '', buyer_tax_id TEXT NOT NULL DEFAULT '', seller_name TEXT NOT NULL DEFAULT '', seller_tax_id TEXT NOT NULL DEFAULT '', item_content TEXT NOT NULL DEFAULT '', amount_cents INTEGER, currency TEXT NOT NULL DEFAULT 'CNY', has_invoice INTEGER NOT NULL DEFAULT 1, needs_manual_amount INTEGER NOT NULL DEFAULT 0, remarks TEXT NOT NULL DEFAULT '', batch_id TEXT NOT NULL DEFAULT '', etc_group_id TEXT NOT NULL DEFAULT '', excel_writeback_status TEXT NOT NULL DEFAULT 'pending', status TEXT NOT NULL, approval_instance_code TEXT NOT NULL DEFAULT '', card_message_id TEXT NOT NULL DEFAULT '', error_msg TEXT NOT NULL DEFAULT '', created_at TEXT NOT NULL, updated_at TEXT NOT NULL);

        INSERT INTO runs (task_id, started_at, finished_at, duration_ms, exit_code, status, coverage_range, fetched_count, inserted_count, skipped_count, redacted_count, llm_calls, est_tokens, error_summary)
        VALUES ('collect_wechat', '\(today)T09:00:00+08:00', '\(today)T09:00:02+08:00', 2000, 0, 'ok', '08:30..09:00', 10, 4, 6, 1, 2, 1500, '');
        INSERT INTO llm_call_ledger (called_at, task_id, status) VALUES ('\(today)T09:01:00+08:00', 'collect_wechat', 'committed');
        INSERT INTO llm_call_ledger (called_at, task_id, status) VALUES ('\(today)T09:02:00+08:00', 'collect_wechat', 'committed');
        INSERT INTO llm_call_ledger (called_at, task_id, status) VALUES ('\(today)T09:03:00+08:00', 'collect_feishu', 'reserved');
        INSERT INTO llm_call_ledger (called_at, task_id, status) VALUES ('\(month)-01T08:00:00+08:00', 'collect_dev', 'committed');

        INSERT INTO invoice_jobs (source_sha256, item_index, invoice_number, file_path, doc_kind, expense_type, buyer_name, seller_name, amount_cents, status, created_at, updated_at)
        VALUES ('deadbeef', 0, '12345678', '/tmp/demo.pdf', 'pdf_text', 'Traffic', 'Acme Corp', 'Demo Vendor', 12000, 'pending_submit', '\(today)T09:00:00+08:00', '\(today)T09:00:00+08:00');
        INSERT INTO invoice_jobs (source_sha256, item_index, invoice_number, file_path, doc_kind, expense_type, buyer_name, seller_name, amount_cents, status, created_at, updated_at)
        VALUES ('cafebabe', 0, '87654321', '/tmp/demo2.pdf', 'xml', 'Meal', 'Acme Corp', 'Demo Bistro', 5600, 'card_sent', '\(today)T09:10:00+08:00', '\(today)T09:10:00+08:00');

        INSERT INTO pending_queue (dedup_key, priority, title, payload_json, available_after, status, created_at, updated_at)
        VALUES ('pq_1', 'P1', 'Quiet hours item', '{}', '\(today)T09:00:00+08:00', 'queued', '\(today)T08:00:00+08:00', '\(today)T08:00:00+08:00');

        INSERT INTO items (status) VALUES ('open'), ('open'), ('done');
        INSERT INTO promises (status) VALUES ('todo'), ('doing'), ('overdue'), ('done'), ('cancelled');

        INSERT INTO events (channel, chat_id, msg_id, sender, occurred_at, fetched_at, provenance, body)
        VALUES
          ('whatsapp', '120363000000000001@g.us', 'm1', 'Partner', '2026-12-20T08:00:00+08:00', '2026-12-20T08:01:00+08:00', 'external_untrusted', 'hi'),
          ('whatsapp', '120363000000000001@g.us', 'm2', 'Partner', '2026-12-20T09:30:00+08:00', '2026-12-20T09:31:00+08:00', 'external_untrusted', 'update'),
          ('whatsapp', '8613800138000@s.whatsapp.net', 'm3', 'Contact', '2026-12-20T10:00:00+08:00', '2026-12-20T10:01:00+08:00', 'external_untrusted', 'dm'),
          ('wechat', '50000000001@chatroom', 'w1', 'Alice', '2026-12-20T10:05:00+08:00', '2026-12-20T10:06:00+08:00', 'external_untrusted', 'ignore');
        """
        XCTAssertEqual(sqlite3_exec(db, sql, nil, nil, nil), SQLITE_OK)

        let readHealth = try XCTUnwrap(try reader.readHealth())
        XCTAssertEqual(readHealth.daemon.pid, 1234)
        XCTAssertEqual(readHealth.daemon.rssMb, 64.2)
        XCTAssertEqual(readHealth.daemon.fdCount, 41)
        XCTAssertEqual(try reader.readRuns().count, 1)
        let invSummary = try reader.readInvoiceSummary()
        XCTAssertEqual(invSummary.pendingSubmit, 1)
        XCTAssertEqual(try reader.readPendingSubmitInvoiceJobs().first?.sellerName, "Demo Vendor")

        let snap = try reader.readDashboardSnapshot(runLimit: 50, invoiceLimit: 100)
        XCTAssertEqual(snap.runs.count, 1)
        XCTAssertEqual(snap.invoiceJobs.count, 2)
        XCTAssertEqual(snap.pendingSubmitJobs.count, 1)
        XCTAssertEqual(snap.pendingQueue.count, 1)
        XCTAssertEqual(snap.queuedPendingCount, 1)
        XCTAssertEqual(snap.openItemsCount, 2)
        XCTAssertEqual(snap.openPromisesCount, 3)
        XCTAssertEqual(snap.todayLlmCalls, 3)
        XCTAssertEqual(snap.monthLlmCalls, 4)
        XCTAssertEqual(snap.whatsappSessions.count, 2)
        XCTAssertEqual(
            snap.whatsappSessions["120363000000000001@g.us"],
            WhatsappSessionMeta(jid: "120363000000000001@g.us", isGroup: true, lastMessageAt: "2026-12-20T09:30:00+08:00", messageCount: 2)
        )
        XCTAssertEqual(
            snap.whatsappSessions["8613800138000@s.whatsapp.net"],
            WhatsappSessionMeta(jid: "8613800138000@s.whatsapp.net", isGroup: false, lastMessageAt: "2026-12-20T10:00:00+08:00", messageCount: 1)
        )
    }

    func testCLIRunnerRedactViaFilePathMergeOutputCapFromNowAndProcessGroupKill() async throws {
        // Verify mergedChildPath ALWAYS includes required Homebrew + system dirs
        let merged = CLIRunner.mergedChildPath(existing: "/usr/bin:/bin")
        for req in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"] {
            XCTAssertTrue(merged.split(separator: ":").contains(Substring(req)), "Missing \(req) in \(merged)")
        }

        // Strict mock assistant-core binary that rejects unexpected subcommands/flags with exit 2
        let mockBin = tempDir.appendingPathComponent("mock-assistant-core")
        let capturedTmpPathFile = tempDir.appendingPathComponent("redact_file_path.txt")
        let grandchildPidFile = tempDir.appendingPathComponent("grandchild.pid")
        let script = """
        #!/bin/sh
        set -eu
        cmd="${1:-}"
        shift || true
        case "$cmd" in
          redact-test)
            file_arg=""
            json_flag=0
            while [ $# -gt 0 ]; do
              case "$1" in
                --file)
                  shift
                  file_arg="${1:-}"
                  ;;
                --json)
                  json_flag=1
                  ;;
                --text)
                  echo "FORBIDDEN --text flag passed in argv" >&2
                  exit 2
                  ;;
                *)
                  echo "Unexpected flag: $1" >&2
                  exit 2
                  ;;
              esac
              shift || true
            done
            [ -n "$file_arg" ] || { echo "Missing --file" >&2; exit 2; }
            [ "$json_flag" -eq 1 ] || { echo "Missing --json" >&2; exit 2; }
            perms=$(stat -f '%Lp' "$file_arg")
            [ "$perms" = "600" ] || { echo "Bad perms: $perms" >&2; exit 2; }
            printf '%s' "$file_arg" > '\(capturedTmpPathFile.path)'
            content=$(cat "$file_arg")
            case "$content" in
              *"13800138000"*)
                printf '{"redacted":"tel [PHONE_1]","total_replacements":1,"counts":{"phone":1,"tax_id":0,"bank_acct":0,"otp":0,"id_card":0,"address":0}}\n'
                ;;
              *)
                echo "Unexpected input content" >&2
                exit 2
                ;;
            esac
            ;;
          run)
            task_id=""
            from_now=0
            json_flag=0
            dry_run=0
            while [ $# -gt 0 ]; do
              case "$1" in
                --task) shift; task_id="${1:-}" ;;
                --from-now) from_now=1 ;;
                --json) json_flag=1 ;;
                --dry-run) dry_run=1 ;;
                *) echo "Unexpected run flag: $1" >&2; exit 2 ;;
              esac
              shift || true
            done
            [ -n "$task_id" ] || { echo "Missing --task" >&2; exit 2; }
            if [ "$from_now" -eq 1 ] && [ "$json_flag" -eq 1 ]; then
              printf '{"task_id":"%s","status":"ok","summary":"cursor advanced (from_now)"}\n' "$task_id"
              exit 0
            fi
            if [ "$task_id" = "collect_dev" ] && [ "$dry_run" -eq 1 ]; then
              sleep 30 &
              gc=$!
              printf '%s' "$gc" > '\(grandchildPidFile.path)'
              wait "$gc"
              exit 0
            fi
            echo "Unexpected run invocation" >&2
            exit 2
            ;;
          *)
            echo "Unknown subcommand: $cmd" >&2
            exit 2
            ;;
        esac
        """
        try Data(script.utf8).write(to: mockBin)
        XCTAssertEqual(chmod(mockBin.path, 0o700), 0)

        let runner = CLIRunner(assistantHome: tempDir, binaryPath: mockBin.path)
        XCTAssertEqual(runner.resolveBinaryPath(), mockBin.path)

        // 1. redactTest uses --file with 0600 temp file (never --text argv) and deletes it in defer
        let redactResp = try await runner.redactTest(text: "Contact 13800138000")
        XCTAssertEqual(redactResp.redacted, "tel [PHONE_1]")
        XCTAssertEqual(redactResp.counts.phone, 1)
        XCTAssertEqual(redactResp.counts.address, 0)
        let usedTmpPath = try String(contentsOf: capturedTmpPathFile, encoding: .utf8)
        XCTAssertFalse(FileManager.default.fileExists(atPath: usedTmpPath), "Temp file must be removed in defer")

        // 2. advanceFromNow invokes live CLI contract: `run --task <tid> --from-now --json`
        let fromNowRes = try await runner.advanceFromNow(taskId: "collect_feishu")
        XCTAssertEqual(fromNowRes.exitCode, 0)
        XCTAssertTrue(fromNowRes.stdout.contains("from_now"))

        // 3. Output byte cap bounds stdout without hanging or OOM
        let floodRes = try await CLIRunner.execute(
            executablePath: "/bin/sh",
            arguments: ["-c", "head -c 32768 /dev/zero | tr '\\0' 'A'"],
            assistantHome: tempDir,
            timeoutSec: 5,
            maxOutputBytes: 4096
        )
        XCTAssertEqual(floodRes.exitCode, 0)
        XCTAssertTrue(floodRes.truncated)
        XCTAssertEqual(floodRes.stdout.utf8.count, 4096)

        // 4. killTask terminates local process group including grandchild process
        let taskHandle = Task {
            try await runner.runTaskOnce(taskId: "collect_dev", dryRun: true)
        }
        let waitStart = Date()
        while !FileManager.default.fileExists(atPath: grandchildPidFile.path)
            && Date().timeIntervalSince(waitStart) < 3.0 {
            try await Task.sleep(nanoseconds: 50_000_000)
        }
        let gcPidStr = try String(contentsOf: grandchildPidFile, encoding: .utf8)
            .trimmingCharacters(in: .whitespacesAndNewlines)
        let gcPid = try XCTUnwrap(pid_t(gcPidStr))
        XCTAssertEqual(Darwin.kill(gcPid, 0), 0, "Grandchild should be running before killTask")

        XCTAssertTrue(runner.killTask(taskId: "collect_dev"))
        do {
            _ = try await taskHandle.value
            XCTFail("Expected runTaskOnce to fail with cancellation after killTask")
        } catch let err as CLIRunnerError {
            guard case .cancelled = err else {
                XCTFail("Expected CLIRunnerError.cancelled, got \(err)")
                return
            }
        }
        // Grandchild in the same process group must also be terminated
        let killCheckDeadline = Date().addingTimeInterval(2.5)
        while Darwin.kill(gcPid, 0) == 0 && Date() < killCheckDeadline {
            try await Task.sleep(nanoseconds: 50_000_000)
        }
        XCTAssertNotEqual(Darwin.kill(gcPid, 0), 0, "Grandchild process must be dead after process-group kill")
    }

    func testKeychainStoreAndHonestLocalNotifier() async throws {
        // Test pinned constants & WORKBENCH_KEYCHAIN_GROUP parsing
        XCTAssertEqual(KeychainStore.pinnedService, "local-ai-workbench")
        XCTAssertEqual(KeychainStore.pinnedAccount, "llm_api_key")
        XCTAssertNil(KeychainStore.configuredAccessGroup(environment: [:]))
        XCTAssertNil(KeychainStore.configuredAccessGroup(environment: ["WORKBENCH_KEYCHAIN_GROUP": "   "]))
        XCTAssertEqual(
            KeychainStore.configuredAccessGroup(environment: ["WORKBENCH_KEYCHAIN_GROUP": " TEAM.com.example.group "]),
            "TEAM.com.example.group"
        )

        // Ephemeral isolated test item (also verifies unentitled Data Protection group falls back cleanly)
        let testStore = KeychainStore(
            service: "local-ai-workbench-test",
            account: "ephemeral_\(UUID().uuidString)",
            accessGroup: "TESTTEAM.com.local-ai-workbench.shared"
        )
        defer { try? testStore.deleteAPIKey() }

        do {
            try testStore.saveAPIKey("sk-demo-1234567890")
            let loaded = try testStore.readAPIKey()
            XCTAssertEqual(loaded, "sk-demo-1234567890")
            XCTAssertEqual(KeychainStore.maskSecret("sk-demo-1234567890"), "sk-d••••7890")
            try testStore.deleteAPIKey()
            XCTAssertNil(try testStore.readAPIKey())
        } catch let err as KeychainError {
            if case .osStatus(let code) = err,
               code == errSecInteractionNotAllowed || code == errSecMissingEntitlement || code == -34018 {
                throw XCTSkip("Headless Keychain access unavailable in this test environment (status \(code))")
            }
            throw err
        }

        // LocalNotifier must detect unbundled test context and NEVER fabricate delivered=true on failure
        XCTAssertFalse(LocalNotifier.isBundledAppContext())
        let disabledResult = await LocalNotifier.send(
            title: "Test Notice",
            body: "Safe unbundled test",
            allowAppleScriptFallback: false
        )
        XCTAssertFalse(disabledResult.delivered)
        XCTAssertEqual(disabledResult.backend, "none")
        XCTAssertFalse((disabledResult.error ?? "").isEmpty)

        // Failing osascript returns delivered=false with non-empty error
        let failingScript = tempDir.appendingPathComponent("fail-osascript")
        try Data("#!/bin/sh\necho 'notification service unavailable' >&2\nexit 1\n".utf8).write(to: failingScript)
        XCTAssertEqual(chmod(failingScript.path, 0o700), 0)
        let failedResult = await LocalNotifier.send(
            title: "Alert",
            body: "Body",
            allowAppleScriptFallback: true,
            osascriptPath: failingScript.path
        )
        XCTAssertFalse(failedResult.delivered)
        XCTAssertEqual(failedResult.backend, "none")
        XCTAssertTrue((failedResult.error ?? "").contains("notification service unavailable"))

        // Succeeding strict mock osascript validates safe argv passing (`on run argv ... -- <body> <title>`)
        let okScript = tempDir.appendingPathComponent("ok-osascript")
        let okContent = """
        #!/bin/sh
        set -eu
        [ "${1:-}" = "-e" ] && [ "${2:-}" = "on run argv" ] || exit 2
        [ "${3:-}" = "-e" ] || exit 2
        [ "${5:-}" = "-e" ] && [ "${6:-}" = "end run" ] || exit 2
        [ "${7:-}" = "--" ] || exit 2
        [ "${8:-}" = 'Body "quoted" $HOME' ] || exit 2
        [ "${9:-}" = "Title" ] || exit 2
        exit 0
        """
        try Data(okContent.utf8).write(to: okScript)
        XCTAssertEqual(chmod(okScript.path, 0o700), 0)
        let okResult = await LocalNotifier.send(
            title: "Title",
            body: "Body \"quoted\" $HOME",
            allowAppleScriptFallback: true,
            osascriptPath: okScript.path
        )
        XCTAssertTrue(okResult.delivered)
        XCTAssertEqual(okResult.backend, "osascript")
        XCTAssertNil(okResult.error)
    }

    func testHelperJSONSchemaMatchesSpec49() throws {
        let respWithMsg = WhatsAppReadResponse(
            ok: true,
            errorCode: nil,
            unchanged: false,
            whatsappRunning: true,
            dbStat: FileStatInfo(mtimeNs: 100, size: 2048),
            walStat: FileStatInfo(mtimeNs: 0, size: 0),
            maxPk: 2622,
            sessions: [
                WhatsAppSession(pk: 1, jid: "123@s.whatsapp.net", partnerName: "Demo", sessionType: 0, lastMessageDate: 787755120.0)
            ],
            messages: [
                WhatsAppMessage(pk: 2622, chatSession: 1, jid: "123@s.whatsapp.net", isFromMe: false, messageDateUnix: 1766062320, sender: "Demo", text: "hi", mediaPath: nil, mediaMissing: false)
            ]
        )
        let data = try JSONEncoder().encode(respWithMsg)
        let obj = try XCTUnwrap(try JSONSerialization.jsonObject(with: data) as? [String: Any])
        XCTAssertTrue(obj.keys.contains("error_code"))
        XCTAssertTrue(obj["error_code"] is NSNull)
        XCTAssertTrue(obj.keys.contains("messages"))
        let msgs = try XCTUnwrap(obj["messages"] as? [[String: Any]])
        XCTAssertTrue(msgs[0].keys.contains("media_path"))
        XCTAssertTrue(msgs[0]["media_path"] is NSNull)

        let sessionsOnlyResp = WhatsAppReadResponse(
            ok: true,
            errorCode: nil,
            unchanged: false,
            whatsappRunning: false,
            dbStat: FileStatInfo(),
            walStat: FileStatInfo(),
            maxPk: 0,
            sessions: [],
            messages: nil
        )
        let soData = try JSONEncoder().encode(sessionsOnlyResp)
        let soObj = try XCTUnwrap(try JSONSerialization.jsonObject(with: soData) as? [String: Any])
        XCTAssertFalse(soObj.keys.contains("messages"), "--sessions-only must omit messages key")
    }

    func testDecodeRustInitDemoPartialMonitorConfig() throws {
        // Exact partial JSON shape emitted by `assistant-core init --demo` (cli/src/main.rs)
        let demoJSON = """
        {
          "schema_version": 1,
          "global": {
            "paused": false,
            "notify_window": "09:00-23:00",
            "allow_hard_p0_night": false,
            "flood_threshold_msgs": 50,
            "flood_threshold_hours": 6,
            "max_concurrent_tasks": 2,
            "redact_outbound": true,
            "dry_run": true
          },
          "llm": {
            "base_url": "https://api.example.com/v1",
            "default_model": "gpt-4o-mini",
            "task_models": {},
            "daily_call_cap": 120,
            "monthly_call_cap": 2500,
            "max_response_bytes": 1048576,
            "timeout_sec": 60,
            "allow_insecure_local_test": false
          },
          "tasks": {
            "collect_wechat": { "enabled": false, "interval_sec": 900, "timeout_sec": 120, "dry_run": true },
            "job_digest_and_health": { "enabled": true, "interval_sec": 3600, "timeout_sec": 180, "dry_run": true }
          },
          "channels": {
            "wechat": { "mcp_url": "http://127.0.0.1:21454/mcp" },
            "whatsapp": { "db_path": "", "whitelist_jids": [], "max_batch_rows": 500 },
            "feishu": { "bot_app_id": "cli_demo_app", "user_open_id": "ou_demo_user" },
            "dev": {},
            "invoice": { "expected_buyer_name": "Acme Corp" },
            "voice": {},
            "integrations": {}
          },
          "groups": {}
        }
        """
        let store = ConfigStore(assistantHome: tempDir)
        try Data(demoJSON.utf8).write(to: store.monitorConfigURL)
        let decoded = try store.loadMonitorConfig()

        XCTAssertEqual(decoded.schemaVersion, 1)
        XCTAssertTrue(decoded.global.redactOutbound)
        XCTAssertEqual(decoded.channels.wechat.mcpUrl, "http://127.0.0.1:21454/mcp")
        XCTAssertEqual(decoded.channels.feishu.botAppId, "cli_demo_app")
        XCTAssertEqual(decoded.channels.invoice.expectedBuyerName, "Acme Corp")
        XCTAssertEqual(decoded.channels.invoice.expectedBuyerTaxId, "")
        XCTAssertEqual(decoded.channels.invoice.maxArchiveDepth, 2)
        XCTAssertEqual(decoded.channels.invoice.maxExtractBytes, 31_457_280)
        XCTAssertEqual(decoded.channels.invoice.maxArchiveEntries, 500)
        XCTAssertEqual(decoded.channels.voice.segmentThresholdSec, 1800)
        XCTAssertEqual(decoded.channels.integrations.swiftHelperBin, "workbench-helper")
        XCTAssertEqual(decoded.groups.g1Products, [:])
        // Legacy configs missing new LLM window fields fall back to large-window defaults.
        XCTAssertEqual(decoded.llm.maxOutputTokens, 65_536)
        XCTAssertEqual(decoded.llm.triagePromptMaxBytes, 400_000)
        XCTAssertEqual(decoded.llm.triageHistLimitPerChat, 50)
        XCTAssertEqual(decoded.llm.triageNewEventsPerGroup, 100)

        // Fresh LlmConfig defaults match cross-end Rust contract.
        let freshLlm = LlmConfig()
        XCTAssertEqual(freshLlm.timeoutSec, 180)
        XCTAssertEqual(freshLlm.maxOutputTokens, 65_536)
        XCTAssertEqual(freshLlm.maxResponseBytes, 8_388_608)
        XCTAssertEqual(freshLlm.triagePromptMaxBytes, 400_000)
        XCTAssertEqual(freshLlm.triageHistLimitPerChat, 50)
        XCTAssertEqual(freshLlm.triageNewEventsPerGroup, 100)

        // maxOutputTokens == 0 (auto/omit) is valid; 128 and 200_000 must fail closed.
        var autoOut = decoded
        autoOut.llm.maxOutputTokens = 0
        XCTAssertNoThrow(try ConfigStore.validate(autoOut))

        var bad = decoded
        bad.llm.maxOutputTokens = 128
        XCTAssertThrowsError(try ConfigStore.validate(bad))
        var badHighOut = decoded
        badHighOut.llm.maxOutputTokens = 200_000
        XCTAssertThrowsError(try ConfigStore.validate(badHighOut))
        var bad2 = decoded
        bad2.llm.triagePromptMaxBytes = 512
        XCTAssertThrowsError(try ConfigStore.validate(bad2))
        var bad3 = decoded
        bad3.llm.triageHistLimitPerChat = 0
        XCTAssertThrowsError(try ConfigStore.validate(bad3))
        var bad4 = decoded
        bad4.llm.triageNewEventsPerGroup = 501
        XCTAssertThrowsError(try ConfigStore.validate(bad4))
    }

    func testEntitiesConfigCanonicalRoundtripPreservesContactsAndUnknownFields() throws {
        let canonicalJSON = """
        {
          "company": "Acme Corp",
          "products": [
            { "model": "SK27", "aliases": ["SK-27", "SK27 Pro"], "sku_prefix": "SK" },
            { "model": "RK3576", "aliases": ["Board-3576"] }
          ],
          "contacts": [
            {
              "name": "Demo User",
              "role": "owner",
              "feishu_open_id": "ou_demo_user",
              "email": "demo@example.com"
            },
            {
              "name": "Vendor Partner",
              "role": "supplier",
              "wechat_id": "wxid_demo_partner",
              "whatsapp_jid": "120363000000000001@g.us"
            }
          ],
          "excluded_work_scopes": [
            {
              "scope": "财务打款、预付款、退款、水单",
              "owner": "财务部",
              "note": "仅当被明确 @ 审批时提醒"
            },
            {
              "scope": "日常行政采购"
            }
          ],
          "custom_metadata": { "version": 2 }
        }
        """
        let store = ConfigStore(assistantHome: tempDir)
        try Data(canonicalJSON.utf8).write(to: store.entitiesConfigURL)

        var entities = try store.loadEntitiesConfig()
        XCTAssertEqual(entities.company, "Acme Corp")
        XCTAssertEqual(entities.products.count, 2)
        XCTAssertEqual(entities.products[0].model, "SK27")
        XCTAssertEqual(entities.products[0].aliases, ["SK-27", "SK27 Pro"])
        XCTAssertEqual(entities.contacts.count, 2)
        XCTAssertEqual(entities.excludedWorkScopes.count, 2)
        XCTAssertEqual(entities.excludedWorkScopes[0].scope, "财务打款、预付款、退款、水单")
        XCTAssertEqual(entities.excludedWorkScopes[0].owner, "财务部")
        XCTAssertEqual(entities.excludedWorkScopes[0].note, "仅当被明确 @ 审批时提醒")
        XCTAssertEqual(entities.excludedWorkScopes[1].scope, "日常行政采购")
        XCTAssertEqual(entities.excludedWorkScopes[1].owner, "")
        XCTAssertEqual(entities.excludedWorkScopes[1].note, "")
        XCTAssertNil(entities.extraFields["excluded_work_scopes"], "excluded_work_scopes must decode into typed field, not extraFields")
        XCTAssertEqual(entities.extraFields["custom_metadata"]?.objectValue?["version"]?.intValue, 2)

        // Mutate products and excluded_work_scopes and roundtrip save/load; contacts & unknown fields must NOT be wiped
        entities.products.append(ProductEntity(model: "FA8", aliases: ["FA-8"]))
        entities.excludedWorkScopes.append(ExcludedWorkScope(scope: "法务合同盖章", owner: "法务部", note: ""))
        try store.saveEntitiesConfig(entities)

        let reloaded = try store.loadEntitiesConfig()
        XCTAssertEqual(reloaded.company, "Acme Corp")
        XCTAssertEqual(reloaded.products.count, 3)
        XCTAssertEqual(reloaded.products[0].extraFields["sku_prefix"]?.stringValue, "SK")
        XCTAssertEqual(reloaded.contacts.count, 2)
        XCTAssertEqual(reloaded.contacts[0]["feishu_open_id"]?.stringValue, "ou_demo_user")
        XCTAssertEqual(reloaded.excludedWorkScopes.count, 3)
        XCTAssertEqual(reloaded.excludedWorkScopes[2].scope, "法务合同盖章")
        XCTAssertEqual(reloaded.excludedWorkScopes[2].owner, "法务部")
        XCTAssertEqual(reloaded.extraFields["custom_metadata"]?.objectValue?["version"]?.intValue, 2)
    }

    func testSaveEntitiesConfigRejectsCorruptFileInsideEntitiesLock() throws {
        let store = ConfigStore(assistantHome: tempDir)
        let corruptBytes = Data("{not-valid-entities-json".utf8)
        try corruptBytes.write(to: store.entitiesConfigURL)

        XCTAssertThrowsError(try store.saveEntitiesConfig(EntitiesConfig(company: "Acme Corp"))) { err in
            guard case ConfigStoreError.ioFailed(let msg) = err else {
                XCTFail("Expected ConfigStoreError.ioFailed, got \(err)")
                return
            }
            XCTAssertTrue(msg.contains("解析失败"), "Unexpected error message: \(msg)")
        }

        XCTAssertTrue(
            FileManager.default.fileExists(atPath: store.entitiesLockURL.path),
            "Corrupt-file guard must execute inside locks/entities.lock"
        )
        let remaining = try Data(contentsOf: store.entitiesConfigURL)
        XCTAssertEqual(remaining, corruptBytes, "Corrupt entities.json must never be overwritten")
    }

    func testStoreReaderQueuedPendingCountAccuratePast50FlushedRowsAndQueuedSortedFirst() throws {
        let reader = StoreReader(assistantHome: tempDir)
        var db: OpaquePointer?
        XCTAssertEqual(sqlite3_open_v2(reader.databaseURL.path, &db, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, nil), SQLITE_OK)
        defer { if let db { sqlite3_close(db) } }

        let createSql = """
        CREATE TABLE pending_queue (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            dedup_key TEXT NOT NULL UNIQUE,
            priority TEXT NOT NULL,
            title TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            available_after TEXT NOT NULL,
            status TEXT NOT NULL,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        """
        XCTAssertEqual(sqlite3_exec(db, createSql, nil, nil, nil), SQLITE_OK)

        // Insert 3 older `queued` rows first, followed by 60 newer `flushed` rows and 5 `cancelled` rows.
        var inserts: [String] = []
        for i in 1...3 {
            inserts.append("INSERT INTO pending_queue (dedup_key, priority, title, payload_json, available_after, status, created_at, updated_at) VALUES ('queued_\(i)', 'P1', 'Queued \(i)', '{}', '2026-12-20T09:00:00+08:00', 'queued', '2026-12-20T01:00:00+08:00', '2026-12-20T01:00:00+08:00');")
        }
        for i in 1...60 {
            inserts.append("INSERT INTO pending_queue (dedup_key, priority, title, payload_json, available_after, status, created_at, updated_at) VALUES ('flushed_\(i)', 'P2', 'Flushed \(i)', '{}', '2026-12-20T09:00:00+08:00', 'flushed', '2026-12-20T09:00:00+08:00', '2026-12-20T09:05:00+08:00');")
        }
        for i in 1...5 {
            inserts.append("INSERT INTO pending_queue (dedup_key, priority, title, payload_json, available_after, status, created_at, updated_at) VALUES ('cancelled_\(i)', 'P2', 'Cancelled \(i)', '{}', '2026-12-20T09:00:00+08:00', 'cancelled', '2026-12-20T09:10:00+08:00', '2026-12-20T09:10:00+08:00');")
        }
        XCTAssertEqual(sqlite3_exec(db, inserts.joined(separator: "\n"), nil, nil, nil), SQLITE_OK)

        let snap = try reader.readDashboardSnapshot(pendingLimit: 50)
        XCTAssertEqual(snap.queuedPendingCount, 3, "queuedPendingCount must reflect full SQLite count, not truncated slice")
        XCTAssertEqual(snap.pendingQueue.count, 50)
        XCTAssertEqual(snap.pendingQueue[0].status, "queued")
        XCTAssertEqual(snap.pendingQueue[1].status, "queued")
        XCTAssertEqual(snap.pendingQueue[2].status, "queued")
        XCTAssertEqual(snap.pendingQueue[0].dedupKey, "queued_3")
        XCTAssertEqual(snap.pendingQueue[1].dedupKey, "queued_2")
        XCTAssertEqual(snap.pendingQueue[2].dedupKey, "queued_1")
        XCTAssertNotEqual(snap.pendingQueue[3].status, "queued")
    }

    func testCLIRunnerAdvanceFromNowStrictJsonStatusLlmTestDelegationAndBoundedPostExitPipe() async throws {
        let mockBin = tempDir.appendingPathComponent("mock-strict-cli")
        let script = """
        #!/bin/sh
        set -eu
        cmd="${1:-}"
        shift || true
        case "$cmd" in
          run)
            task_id=""
            from_now=0
            json_flag=0
            while [ $# -gt 0 ]; do
              case "$1" in
                --task) shift; task_id="${1:-}" ;;
                --from-now) from_now=1 ;;
                --json) json_flag=1 ;;
                *) echo "Unexpected run flag: $1" >&2; exit 2 ;;
              esac
              shift || true
            done
            [ -n "$task_id" ] && [ "$from_now" -eq 1 ] && [ "$json_flag" -eq 1 ] || exit 2
            case "$task_id" in
              collect_feishu)
                printf '{"task_id":"collect_feishu","status":"skipped","summary":"task already running (flock busy)"}\n'
                exit 0
                ;;
              collect_wechat)
                printf '{"task_id":"collect_wechat","status":"fail","error_summary":"db busy"}\n'
                exit 0
                ;;
              collect_dev)
                printf '{}\n'
                exit 0
                ;;
              collect_whatsapp)
                printf '{"task_id":"collect_whatsapp","status":"ok","summary":"cursor advanced (from_now)"}\n'
                exit 0
                ;;
              *)
                exit 2
                ;;
            esac
            ;;
          llm-test)
            base_url=""
            model=""
            allow_local=0
            json_flag=0
            while [ $# -gt 0 ]; do
              case "$1" in
                --base-url) shift; base_url="${1:-}" ;;
                --model) shift; model="${1:-}" ;;
                --allow-insecure-local-test) allow_local=1 ;;
                --json) json_flag=1 ;;
                *) echo "Unexpected llm-test flag: $1" >&2; exit 2 ;;
              esac
              shift || true
            done
            [ -n "$base_url" ] && [ "$json_flag" -eq 1 ] || exit 2
            case "$base_url" in
              "https://api.example.com/v1")
                [ "$model" = "gpt-4o-mini" ] && [ "$allow_local" -eq 0 ] || exit 2
                printf '{"ok":false,"reachable":true,"status_code":401,"base_url":"https://api.example.com/v1","model":"gpt-4o-mini"}\n'
                exit 0
                ;;
              "https://blocked.example.com/v1")
                echo "error: SSRF blocked: resolved IP 169.254.169.254 for blocked.example.com is blocked by SSRF policy" >&2
                exit 1
                ;;
              *)
                exit 2
                ;;
            esac
            ;;
          *)
            echo "Unknown subcommand: $cmd" >&2
            exit 2
            ;;
        esac
        """
        try Data(script.utf8).write(to: mockBin)
        XCTAssertEqual(chmod(mockBin.path, 0o700), 0)

        let runner = CLIRunner(assistantHome: tempDir, binaryPath: mockBin.path)

        // 1. advanceFromNow MUST fail closed on exit-0 {"status":"skipped"}, {"status":"fail"}, and missing status
        for failingTask in ["collect_feishu", "collect_wechat", "collect_dev"] {
            do {
                _ = try await runner.advanceFromNow(taskId: failingTask)
                XCTFail("Expected advanceFromNow(\(failingTask)) to fail closed")
            } catch let err as CLIRunnerError {
                guard case .invalidOutput = err else {
                    XCTFail("Expected CLIRunnerError.invalidOutput for \(failingTask), got \(err)")
                    return
                }
            }
        }

        // 2. advanceFromNow succeeds ONLY on exit-0 {"status":"ok"}
        let okFromNow = try await runner.advanceFromNow(taskId: "collect_whatsapp")
        XCTAssertEqual(okFromNow.exitCode, 0)

        // 3. ConfigStore.testLlmConnectivity delegates non-local URLs to assistant-core llm-test
        let delegatedRes = try await ConfigStore.testLlmConnectivity(
            baseUrl: "https://api.example.com/v1",
            apiKey: nil,
            allowInsecureLocalTest: false,
            timeoutSec: 5,
            model: "gpt-4o-mini",
            cliRunner: runner
        )
        XCTAssertEqual(delegatedRes.statusCode, 401)
        XCTAssertTrue(delegatedRes.message.contains("401"))

        // 4. SSRF failure from assistant-core llm-test fails closed (never silently falls back to URLSession)
        do {
            _ = try await ConfigStore.testLlmConnectivity(
                baseUrl: "https://blocked.example.com/v1",
                apiKey: nil,
                allowInsecureLocalTest: false,
                timeoutSec: 5,
                model: "gpt-4o-mini",
                cliRunner: runner
            )
            XCTFail("Expected SSRF error from llm-test to fail closed")
        } catch let err as ConfigStoreError {
            guard case .ssrfBlocked = err else {
                XCTFail("Expected ConfigStoreError.ssrfBlocked, got \(err)")
                return
            }
        }

        // 5. Detached grandchild holding stdout open after child exits must NOT block for timeoutSec (30s)
        let detachedPidFile = tempDir.appendingPathComponent("detached_sleep.pid")
        defer {
            if let pidStr = try? String(contentsOf: detachedPidFile, encoding: .utf8).trimmingCharacters(in: .whitespacesAndNewlines),
               let dPid = pid_t(pidStr), dPid > 0 {
                _ = Darwin.kill(dPid, SIGKILL)
            }
        }
        let start = Date()
        let detachedRes = try await CLIRunner.execute(
            executablePath: "/bin/sh",
            arguments: ["-c", "echo done; sleep 30 & echo $! > '\(detachedPidFile.path)'; exit 0"],
            assistantHome: tempDir,
            timeoutSec: 30
        )
        let elapsed = Date().timeIntervalSince(start)
        XCTAssertEqual(detachedRes.exitCode, 0)
        XCTAssertTrue(detachedRes.stdout.contains("done"), "Already-written stdout must be preserved, got: \(detachedRes.stdout)")
        XCTAssertLessThan(elapsed, 6.0, "Post-exit pipe drain must be bounded near 2.0s instead of waiting 30s (took \(elapsed)s)")
    }

    func testStoreReaderReadsWalDatabaseWithoutShmAndFallsBackOnReadOnlyDir() throws {
        let walHome = tempDir.appendingPathComponent("wal_home", isDirectory: true)
        try FileManager.default.createDirectory(at: walHome, withIntermediateDirectories: true)
        let dbURL = walHome.appendingPathComponent("assistant.db", isDirectory: false)

        var db: OpaquePointer?
        XCTAssertEqual(sqlite3_open(dbURL.path, &db), SQLITE_OK)
        XCTAssertEqual(sqlite3_exec(db, "PRAGMA journal_mode = WAL;", nil, nil, nil), SQLITE_OK)
        XCTAssertEqual(
            sqlite3_exec(
                db,
                """
                CREATE TABLE runs (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    task_id TEXT NOT NULL,
                    started_at TEXT NOT NULL,
                    finished_at TEXT NOT NULL,
                    duration_ms INTEGER NOT NULL,
                    exit_code INTEGER NOT NULL,
                    status TEXT NOT NULL,
                    coverage_range TEXT NOT NULL DEFAULT '',
                    fetched_count INTEGER NOT NULL DEFAULT 0,
                    inserted_count INTEGER NOT NULL DEFAULT 0,
                    skipped_count INTEGER NOT NULL DEFAULT 0,
                    redacted_count INTEGER NOT NULL DEFAULT 0,
                    llm_calls INTEGER NOT NULL DEFAULT 0,
                    est_tokens INTEGER NOT NULL DEFAULT 0,
                    error_summary TEXT NOT NULL DEFAULT ''
                );
                INSERT INTO runs (task_id, started_at, finished_at, duration_ms, exit_code, status, coverage_range)
                VALUES ('job_digest_and_health', '2026-12-21T09:00:00+08:00', '2026-12-21T09:00:01+08:00', 1000, 0, 'ok', 'wal ok');
                """,
                nil,
                nil,
                nil
            ),
            SQLITE_OK
        )
        sqlite3_close(db)

        // Ensure -wal and -shm are absent (exact state after Rust Store::open cleanly closes)
        try? FileManager.default.removeItem(atPath: dbURL.path + "-wal")
        try? FileManager.default.removeItem(atPath: dbURL.path + "-shm")
        XCTAssertFalse(FileManager.default.fileExists(atPath: dbURL.path + "-shm"))

        // 1. Standard WAL DB without -shm MUST open cleanly under PRAGMA query_only=ON
        let reader = StoreReader(assistantHome: walHome)
        let snap1 = try reader.readDashboardSnapshot()
        XCTAssertEqual(snap1.runs.count, 1)
        XCTAssertEqual(snap1.runs[0].taskId, "job_digest_and_health")
        XCTAssertEqual(snap1.runs[0].coverageRange, "wal ok")

        // 2. Read-only file + read-only dir MUST cleanly fall back to URI mode=ro&immutable=1
        try? FileManager.default.removeItem(atPath: dbURL.path + "-wal")
        try? FileManager.default.removeItem(atPath: dbURL.path + "-shm")
        XCTAssertEqual(chmod(dbURL.path, 0o444), 0)
        XCTAssertEqual(chmod(walHome.path, 0o555), 0)
        defer {
            _ = chmod(walHome.path, 0o755)
            _ = chmod(dbURL.path, 0o644)
        }
        let snap2 = try reader.readDashboardSnapshot()
        XCTAssertEqual(snap2.runs.count, 1)
        XCTAssertEqual(snap2.runs[0].coverageRange, "wal ok")
    }

    func testStoreReaderWorkspaceTablesMigratedAndLegacySchemasAndLatestDigest() throws {
        // 1. Migrated DB with resolution_note + snoozed_until + recurring_issues + daily/*.md
        let migratedHome = tempDir.appendingPathComponent("migrated_home", isDirectory: true)
        try FileManager.default.createDirectory(at: migratedHome, withIntermediateDirectories: true)
        let reader = StoreReader(assistantHome: migratedHome)

        var db: OpaquePointer?
        XCTAssertEqual(sqlite3_open_v2(reader.databaseURL.path, &db, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, nil), SQLITE_OK)
        defer { if let db { sqlite3_close(db) } }

        let migratedSQL = """
        CREATE TABLE items (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            channel TEXT NOT NULL,
            chat_id TEXT NOT NULL DEFAULT '',
            priority TEXT NOT NULL,
            kind TEXT NOT NULL DEFAULT 'action',
            relation TEXT NOT NULL DEFAULT '',
            title TEXT NOT NULL,
            summary TEXT NOT NULL DEFAULT '',
            source_ref TEXT NOT NULL DEFAULT '',
            status TEXT NOT NULL DEFAULT 'open',
            occurred_at TEXT NOT NULL,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            entity TEXT NOT NULL DEFAULT '',
            action_needed TEXT NOT NULL DEFAULT '',
            owner TEXT NOT NULL DEFAULT '',
            due TEXT NOT NULL DEFAULT '',
            resolution_note TEXT NOT NULL DEFAULT '',
            snoozed_until TEXT NOT NULL DEFAULT ''
        );
        CREATE TABLE promises (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            direction TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'todo',
            text TEXT NOT NULL,
            counterpart TEXT NOT NULL DEFAULT '',
            owner TEXT NOT NULL DEFAULT '',
            due TEXT NOT NULL DEFAULT '',
            source_ref TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            resolution_note TEXT NOT NULL DEFAULT ''
        );
        CREATE TABLE recurring_issues (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            bucket TEXT NOT NULL,
            model_or_vendor TEXT NOT NULL,
            symptom TEXT NOT NULL,
            root_cause_or_fix TEXT NOT NULL DEFAULT '',
            occurrence_count INTEGER NOT NULL DEFAULT 1,
            last_seen_at TEXT NOT NULL,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            source_ref TEXT NOT NULL DEFAULT ''
        );

        INSERT INTO items (channel, chat_id, priority, kind, relation, title, summary, source_ref, status, occurred_at, created_at, updated_at, entity, action_needed, owner, due, resolution_note, snoozed_until)
        VALUES
          ('feishu', 'oc_demo1', 'P2', 'action', '', 'Regular open item', 'Summary 2', 'feishu:chat:oc_demo1', 'open', '2026-12-21T08:00:00+08:00', '2026-12-21T08:00:00+08:00', '2026-12-21T08:00:00+08:00', 'Model-A', 'Check doc', 'OwnerA', '2026-12-24', '', ''),
          ('wechat', '100@chatroom', 'P0', 'risk', '', 'Urgent P0 blocker', 'Line stopped', 'wechat:100@chatroom:交付群', 'open', '2026-12-21T09:00:00+08:00', '2026-12-21T09:00:00+08:00', '2026-12-21T09:00:00+08:00', 'Model-B', 'Approve hotfix', 'OwnerB', '2026-12-21', 'Will review at 10am', '2026-12-21T10:00:00+08:00'),
          ('feishu', 'oc_demo1', 'P0', 'action', '', 'Already finished P0', 'Closed', 'feishu:chat:oc_demo1', 'done', '2026-12-21T09:30:00+08:00', '2026-12-21T09:30:00+08:00', '2026-12-21T09:30:00+08:00', 'Model-A', '', 'OwnerA', '', 'Shipped', '');

        INSERT INTO promises (direction, status, text, counterpart, owner, due, source_ref, created_at, updated_at, resolution_note)
        VALUES
          ('i_owe', 'todo', 'Send updated spec', 'PartnerX', 'Me', '2026-12-22', 'feishu:chat:oc_demo1', '2026-12-21T08:00:00+08:00', '2026-12-21T08:00:00+08:00', 'Draft ready'),
          ('they_owe', 'done', 'Provide sample batch', 'VendorY', 'VendorY', '2026-12-20', 'wechat:100@chatroom', '2026-12-19T08:00:00+08:00', '2026-12-20T12:00:00+08:00', 'Received');

        INSERT INTO recurring_issues (bucket, model_or_vendor, symptom, root_cause_or_fix, occurrence_count, last_seen_at, created_at, updated_at, source_ref)
        VALUES
          ('hardware', 'Model-A', 'Thermal throttle on idle', 'Pending', 2, '2026-12-20T09:00:00+08:00', '2026-12-19T09:00:00+08:00', '2026-12-20T09:00:00+08:00', 'feishu:chat:oc_demo1'),
          ('supply', 'VendorY', 'Connector pin bent', 'Updated jig', 5, '2026-12-21T09:00:00+08:00', '2026-12-18T09:00:00+08:00', '2026-12-21T09:00:00+08:00', 'wechat:100@chatroom');
        """
        XCTAssertEqual(sqlite3_exec(db, migratedSQL, nil, nil, nil), SQLITE_OK)

        // Create two daily digest markdown files
        try FileManager.default.createDirectory(at: reader.dailyDirURL, withIntermediateDirectories: true)
        try Data("# 2026-12-20 晨报\n旧内容".utf8).write(to: reader.dailyDirURL.appendingPathComponent("2026-12-20.md"))
        try Data("# 2026-12-21 晨报\n- 关键事项一".utf8).write(to: reader.dailyDirURL.appendingPathComponent("2026-12-21.md"))

        let snap = try reader.readDashboardSnapshot()
        XCTAssertEqual(snap.openItemsCount, 2)
        XCTAssertEqual(snap.items.count, 3)
        // Ordering: open P0 before open P2 before done P0
        XCTAssertEqual(snap.items[0].title, "Urgent P0 blocker")
        XCTAssertEqual(snap.items[0].resolutionNote, "Will review at 10am")
        XCTAssertEqual(snap.items[0].snoozedUntil, "2026-12-21T10:00:00+08:00")
        XCTAssertEqual(snap.items[1].title, "Regular open item")
        XCTAssertEqual(snap.items[2].title, "Already finished P0")

        XCTAssertEqual(snap.openPromisesCount, 1)
        XCTAssertEqual(snap.promises.count, 2)
        XCTAssertEqual(snap.promises[0].text, "Send updated spec")
        XCTAssertEqual(snap.promises[0].resolutionNote, "Draft ready")
        XCTAssertTrue(snap.promises[0].isIOwe)
        XCTAssertTrue(snap.promises[1].isTheyOwe)

        XCTAssertEqual(snap.recurringIssues.count, 2)
        XCTAssertEqual(snap.recurringIssues[0].occurrenceCount, 5)
        XCTAssertEqual(snap.recurringIssues[0].modelOrVendor, "VendorY")
        XCTAssertEqual(snap.recurringIssues[0].rootCauseOrFix, "Updated jig")

        let digest = try XCTUnwrap(snap.latestDigest)
        XCTAssertEqual(digest.filename, "2026-12-21.md")
        XCTAssertFalse(digest.truncated)
        XCTAssertTrue(digest.markdown.contains("关键事项一"))

        // Bounded UTF-8 safe truncation test on multi-byte CJK digest
        let bigCJK = String(repeating: "汉", count: 800) // 2400 UTF-8 bytes
        try Data(bigCJK.utf8).write(to: reader.dailyDirURL.appendingPathComponent("2026-12-22.md"))
        let truncatedDigest = try XCTUnwrap(reader.readLatestDigest(maxBytes: 1025)) // 1025 is mid-3-byte-char!
        XCTAssertEqual(truncatedDigest.filename, "2026-12-22.md")
        XCTAssertTrue(truncatedDigest.truncated)
        XCTAssertFalse(truncatedDigest.markdown.contains("\u{FFFD}"), "Truncated UTF-8 must never split a multi-byte character")
        XCTAssertLessThanOrEqual(truncatedDigest.markdown.utf8.count, 1025)

        // 2. Legacy DB WITHOUT resolution_note or snoozed_until columns MUST read cleanly with empty strings
        let legacyHome = tempDir.appendingPathComponent("legacy_home", isDirectory: true)
        try FileManager.default.createDirectory(at: legacyHome, withIntermediateDirectories: true)
        let legacyReader = StoreReader(assistantHome: legacyHome)

        var legacyDb: OpaquePointer?
        XCTAssertEqual(sqlite3_open_v2(legacyReader.databaseURL.path, &legacyDb, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, nil), SQLITE_OK)
        defer { if let legacyDb { sqlite3_close(legacyDb) } }

        let legacySQL = """
        CREATE TABLE items (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            channel TEXT NOT NULL,
            chat_id TEXT NOT NULL DEFAULT '',
            priority TEXT NOT NULL,
            kind TEXT NOT NULL DEFAULT 'action',
            relation TEXT NOT NULL DEFAULT '',
            title TEXT NOT NULL,
            summary TEXT NOT NULL DEFAULT '',
            source_ref TEXT NOT NULL DEFAULT '',
            status TEXT NOT NULL DEFAULT 'open',
            occurred_at TEXT NOT NULL,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            entity TEXT NOT NULL DEFAULT '',
            action_needed TEXT NOT NULL DEFAULT '',
            owner TEXT NOT NULL DEFAULT '',
            due TEXT NOT NULL DEFAULT ''
        );
        CREATE TABLE promises (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            direction TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'todo',
            text TEXT NOT NULL,
            counterpart TEXT NOT NULL DEFAULT '',
            owner TEXT NOT NULL DEFAULT '',
            due TEXT NOT NULL DEFAULT '',
            source_ref TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        INSERT INTO items (channel, chat_id, priority, title, occurred_at, created_at, updated_at)
        VALUES ('feishu', 'oc_legacy', 'P1', 'Legacy item row', '2026-12-20T09:00:00+08:00', '2026-12-20T09:00:00+08:00', '2026-12-20T09:00:00+08:00');
        INSERT INTO promises (direction, status, text, created_at, updated_at)
        VALUES ('outbound', 'todo', 'Legacy promise row', '2026-12-20T09:00:00+08:00', '2026-12-20T09:00:00+08:00');
        """
        XCTAssertEqual(sqlite3_exec(legacyDb, legacySQL, nil, nil, nil), SQLITE_OK)

        let legacySnap = try legacyReader.readDashboardSnapshot()
        XCTAssertEqual(legacySnap.items.count, 1)
        XCTAssertEqual(legacySnap.items[0].title, "Legacy item row")
        XCTAssertEqual(legacySnap.items[0].resolutionNote, "")
        XCTAssertEqual(legacySnap.items[0].snoozedUntil, "")
        XCTAssertEqual(legacySnap.promises.count, 1)
        XCTAssertEqual(legacySnap.promises[0].text, "Legacy promise row")
        XCTAssertEqual(legacySnap.promises[0].resolutionNote, "")
        XCTAssertTrue(legacySnap.promises[0].isIOwe)
    }

    func testSourceDisplayFormatterResolvesReadableNamesWithoutLeakingRawIds() {
        let chatNames: [String: String] = [
            "oc_demo": "研发协同群",
            "123@chatroom": "供应链群",
            "12036300001@g.us": "Overseas Ops"
        ]

        XCTAssertEqual(
            SourceDisplayFormatter.displayName(channel: "feishu", chatId: "oc_demo", sourceRef: "feishu:chat:oc_demo", chatNames: chatNames),
            "飞书 · 研发协同群"
        )
        XCTAssertEqual(
            SourceDisplayFormatter.displayName(channel: "", chatId: "", sourceRef: "feishu:oc_demo", chatNames: chatNames),
            "飞书 · 研发协同群"
        )
        XCTAssertEqual(
            SourceDisplayFormatter.displayName(channel: "wechat", chatId: "123@chatroom", sourceRef: "wechat:123@chatroom", chatNames: chatNames),
            "微信 · 供应链群"
        )
        XCTAssertEqual(
            SourceDisplayFormatter.displayName(channel: "wechat", chatId: "", sourceRef: "wechat:999@chatroom:交付通知群", chatNames: [:]),
            "微信 · 交付通知群"
        )
        XCTAssertEqual(
            SourceDisplayFormatter.displayName(channel: "whatsapp", chatId: "12036300001@g.us", sourceRef: "", chatNames: chatNames),
            "WhatsApp · Overseas Ops"
        )

        // Unmapped raw IDs must NEVER leak into display text
        let unmappedFeishu = SourceDisplayFormatter.displayName(channel: "feishu", chatId: "oc_demo_unmapped", sourceRef: "feishu:chat:oc_demo_unmapped", chatNames: [:])
        XCTAssertEqual(unmappedFeishu, "飞书 · 群聊")
        XCTAssertFalse(unmappedFeishu.contains("oc_demo_unmapped"))

        let unmappedWechat = SourceDisplayFormatter.displayName(channel: "wechat", chatId: "50000000099@chatroom", sourceRef: "wechat:50000000099@chatroom", chatNames: [:])
        XCTAssertEqual(unmappedWechat, "微信 · 群聊")
        XCTAssertFalse(unmappedWechat.contains("50000000099"))

        let unmappedWaDm = SourceDisplayFormatter.displayName(channel: "whatsapp", chatId: "8613800000000@s.whatsapp.net", sourceRef: "", chatNames: [:])
        XCTAssertEqual(unmappedWaDm, "WhatsApp · 私聊")
        XCTAssertFalse(unmappedWaDm.contains("8613800000000"))

        XCTAssertEqual(
            SourceDisplayFormatter.displayName(channel: "dev", chatId: "", sourceRef: "github:acme/demo#42", chatNames: [:]),
            "研发与 Git · acme/demo#42"
        )
        XCTAssertEqual(
            SourceDisplayFormatter.displayName(channel: "feishu_task", chatId: "", sourceRef: "feishu:task:550e8400-e29b-41d4-a716-446655440000", chatNames: [:]),
            "飞书任务"
        )
        XCTAssertEqual(
            SourceDisplayFormatter.displayName(channel: "feishu_task", chatId: "task_12345", sourceRef: "", chatNames: [:]),
            "飞书任务"
        )
        XCTAssertEqual(
            SourceDisplayFormatter.displayName(channel: "", chatId: "", sourceRef: "feishu:task:550e8400-e29b-41d4-a716-446655440000", chatNames: [:]),
            "飞书任务"
        )
        XCTAssertEqual(
            SourceDisplayFormatter.displayName(channel: "feishu_mail", chatId: "", sourceRef: "", chatNames: [:]),
            "飞书邮件"
        )
        XCTAssertEqual(
            SourceDisplayFormatter.displayName(channel: "feishu_calendar", chatId: "", sourceRef: "feishu:calendar:evt_999", chatNames: [:]),
            "飞书日历"
        )
        XCTAssertEqual(
            SourceDisplayFormatter.displayName(channel: "voice", chatId: "", sourceRef: "", chatNames: [:]),
            "录音纪要"
        )

        // extractChatNames pulls from chat_names, chat_catalog, and contacts
        let entities = EntitiesConfig(
            contacts: [["name": .string("Partner Contact"), "wechat_id": .string("wxid_demo_1")]],
            extraFields: [
                "chat_names": .object(["oc_demo": .string("飞书研发群")]),
                "chat_catalog": .object(["123@chatroom": .object(["name": .string("微信交付群")])])
            ]
        )
        let extracted = SourceDisplayFormatter.extractChatNames(from: entities)
        XCTAssertEqual(extracted["oc_demo"], "飞书研发群")
        XCTAssertEqual(extracted["123@chatroom"], "微信交付群")
        XCTAssertEqual(extracted["wxid_demo_1"], "Partner Contact")
    }

    func testIPCAndCLIRunnerWorkspaceMutationContracts() async throws {
        // 1. IPCClient item_update / promise_update / issue_update roundtrip over real UDS
        let sockDir = URL(fileURLWithPath: "/tmp/wb-mut-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(at: sockDir, withIntermediateDirectories: true)
        XCTAssertEqual(chmod(sockDir.path, 0o700), 0)
        defer { try? FileManager.default.removeItem(at: sockDir) }

        let sockPath = sockDir.appendingPathComponent("ipc.sock").path
        let serverFd = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        XCTAssertGreaterThanOrEqual(serverFd, 0)
        defer { Darwin.close(serverFd) }

        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let pathBytes = sockPath.utf8CString
        withUnsafeMutableBytes(of: &addr.sun_path) { dst in
            pathBytes.withUnsafeBytes { src in dst.copyMemory(from: src) }
        }
        let addrLen = socklen_t(MemoryLayout<sockaddr_un>.offset(of: \.sun_path)! + pathBytes.count)
        let bindRc = withUnsafePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { Darwin.bind(serverFd, $0, addrLen) }
        }
        XCTAssertEqual(bindRc, 0)
        XCTAssertEqual(Darwin.listen(serverFd, 4), 0)

        let serverQueue = DispatchQueue(label: "wb.ipc.mut.server")
        let serverDone = expectation(description: "UDS server handled 4 mutation commands")
        var capturedRequests: [IPCRequest] = []
        let captureLock = NSLock()
        serverQueue.async {
            for _ in 0..<4 {
                let clientFd = Darwin.accept(serverFd, nil, nil)
                if clientFd >= 0 {
                    defer { Darwin.close(clientFd) }
                    var buf = [UInt8](repeating: 0, count: 4096)
                    let n = Darwin.read(clientFd, &buf, buf.count)
                    if n > 0, let req = try? JSONDecoder().decode(IPCRequest.self, from: Data(buf[0..<n])) {
                        captureLock.lock()
                        capturedRequests.append(req)
                        captureLock.unlock()
                        let resp = IPCResponse(id: req.id, ok: true, data: .object(["updated": .bool(true), "deleted": .bool(req.cmd == "issue_delete")]), error: nil)
                        if var out = try? JSONEncoder().encode(resp) {
                            out.append(0x0A)
                            _ = out.withUnsafeBytes { Darwin.write(clientFd, $0.baseAddress, $0.count) }
                        }
                    }
                }
            }
            serverDone.fulfill()
        }

        let client = IPCClient(socketPath: sockPath, timeoutSeconds: 3)
        XCTAssertTrue(try client.updateItem(id: 7, status: "done", resolutionNote: "Reviewed", snoozedUntil: "").ok)
        XCTAssertTrue(try client.updatePromise(id: 9, status: "doing", resolutionNote: "In progress").ok)
        XCTAssertTrue(try client.updateRecurringIssue(id: 11, rootCauseOrFix: "Tightened connector").ok)
        let delVal = try await client.deleteRecurringIssue(id: 11)
        XCTAssertEqual(delVal.objectValue?["deleted"]?.boolValue, true)
        await fulfillment(of: [serverDone], timeout: 3.0)

        XCTAssertEqual(capturedRequests.count, 4)
        XCTAssertEqual(capturedRequests[0].cmd, "item_update")
        XCTAssertEqual(capturedRequests[0].args["id"], .integer(7))
        XCTAssertEqual(capturedRequests[0].args["status"], .string("done"))
        XCTAssertEqual(capturedRequests[0].args["resolution_note"], .string("Reviewed"))
        XCTAssertEqual(capturedRequests[0].args["snoozed_until"], .string(""))

        XCTAssertEqual(capturedRequests[1].cmd, "promise_update")
        XCTAssertEqual(capturedRequests[1].args["id"], .integer(9))
        XCTAssertEqual(capturedRequests[1].args["status"], .string("doing"))
        XCTAssertEqual(capturedRequests[1].args["resolution_note"], .string("In progress"))

        XCTAssertEqual(capturedRequests[2].cmd, "issue_update")
        XCTAssertEqual(capturedRequests[2].args["id"], .integer(11))
        XCTAssertEqual(capturedRequests[2].args["root_cause_or_fix"], .string("Tightened connector"))

        XCTAssertEqual(capturedRequests[3].cmd, "issue_delete")
        XCTAssertEqual(capturedRequests[3].args["id"], .integer(11))

        // 2. CLIRunner fallback subcommands use equals-form (safe for hyphen-prefixed notes/fixes) + fail-closed on {"ok":false}
        let mockBin = tempDir.appendingPathComponent("mock-mutation-cli")
        let script = """
        #!/bin/sh
        set -eu
        cmd="${1:-}"
        shift || true
        case "$cmd" in
          item-update)
            [ "$1" = "--id" ] && [ "$2" = "7" ] && [ "$3" = "--status=done" ] && [ "$4" = "--note=- bullet item" ] && [ "$5" = "--snooze-until=2026-12-22" ] && [ "$6" = "--json" ] || exit 2
            printf '{"ok":true,"id":7}\n'
            ;;
          promise-update)
            [ "$1" = "--id" ] && [ "$2" = "9" ] && [ "$3" = "--status=done" ] && [ "$4" = "--note=- delivered" ] && [ "$5" = "--json" ] || exit 2
            printf '{"ok":true,"id":9}\n'
            ;;
          issue-update)
            if [ "$2" = "999" ]; then
              printf '{"ok":false,"error":"issue not found"}\n'
              exit 0
            fi
            [ "$1" = "--id" ] && [ "$2" = "11" ] && [ "$3" = "--fix=-5%" ] && [ "$4" = "--json" ] || exit 2
            printf '{"ok":true,"id":11}\n'
            ;;
          issue-delete)
            if [ "$2" = "404" ]; then
              printf '{"ok":false,"error":"not found"}\n'
              exit 0
            fi
            if [ "$2" = "409" ]; then
              printf '{"id":409,"deleted":false}\n'
              exit 0
            fi
            if [ "$2" = "500" ]; then
              printf 'not-json\n'
              exit 0
            fi
            [ "$1" = "--id" ] && [ "$2" = "11" ] && [ "$3" = "--json" ] || exit 2
            printf '{"id":11,"deleted":true}\n'
            ;;
          *)
            exit 2
            ;;
        esac
        """
        try Data(script.utf8).write(to: mockBin)
        XCTAssertEqual(chmod(mockBin.path, 0o700), 0)

        let runner = CLIRunner(assistantHome: tempDir, binaryPath: mockBin.path)
        _ = try await runner.updateItem(id: 7, status: "done", resolutionNote: "- bullet item", snoozedUntil: "2026-12-22")
        _ = try await runner.updatePromise(id: 9, status: "done", resolutionNote: "- delivered")
        _ = try await runner.updateRecurringIssue(id: 11, rootCauseOrFix: "-5%")
        try await runner.deleteRecurringIssue(id: 11)

        do {
            _ = try await runner.updateRecurringIssue(id: 999, rootCauseOrFix: "missing")
            XCTFail("Expected ok=false JSON to fail closed")
        } catch let err as CLIRunnerError {
            guard case .invalidOutput = err else {
                XCTFail("Expected CLIRunnerError.invalidOutput, got \(err)")
                return
            }
        }
        for badId in [Int64(404), Int64(409), Int64(500)] {
            do {
                try await runner.deleteRecurringIssue(id: badId)
                XCTFail("Expected deleteRecurringIssue(\(badId)) to fail closed")
            } catch let err as CLIRunnerError {
                guard case .invalidOutput = err else {
                    XCTFail("Expected CLIRunnerError.invalidOutput for \(badId), got \(err)")
                    return
                }
            }
        }
    }

    func testReadLatestDigestTransitiveOrderingExcludesFloodAndPrefersCanonicalOverDryRun() throws {
        let digestHome = tempDir.appendingPathComponent("digest_order_home", isDirectory: true)
        let reader = StoreReader(assistantHome: digestHome)
        try FileManager.default.createDirectory(at: reader.dailyDirURL, withIntermediateDirectories: true)

        let f21 = reader.dailyDirURL.appendingPathComponent("2026-12-21.md")
        let f20 = reader.dailyDirURL.appendingPathComponent("2026-12-20.md")
        let fFlood = reader.dailyDirURL.appendingPathComponent("flood_2026-12-21_120000.md")
        let fDryRun = reader.dailyDirURL.appendingPathComponent("dry_run_2026-12-22.md")
        let fNotes = reader.dailyDirURL.appendingPathComponent("notes.md")

        try Data("# 2026-12-21".utf8).write(to: f21)
        try Data("# 2026-12-20".utf8).write(to: f20)
        try Data("# flood dump".utf8).write(to: fFlood)
        try Data("# dry run 2026-12-22".utf8).write(to: fDryRun)
        try Data("# misc notes".utf8).write(to: fNotes)

        // Intentionally assign adversarial mtimes that would create a cycle in a non-transitive comparator
        let now = Date()
        try FileManager.default.setAttributes([.modificationDate: now.addingTimeInterval(-3600)], ofItemAtPath: f21.path) // oldest
        try FileManager.default.setAttributes([.modificationDate: now], ofItemAtPath: f20.path) // newest
        try FileManager.default.setAttributes([.modificationDate: now.addingTimeInterval(-1800)], ofItemAtPath: fFlood.path) // middle
        try FileManager.default.setAttributes([.modificationDate: now.addingTimeInterval(-1200)], ofItemAtPath: fNotes.path) // middle
        try FileManager.default.setAttributes([.modificationDate: now.addingTimeInterval(-600)], ofItemAtPath: fDryRun.path)

        let picked1 = try XCTUnwrap(reader.readLatestDigest())
        XCTAssertEqual(picked1.filename, "2026-12-21.md")

        // Without canonical daily digests, dry_run_YYYY-MM-DD.md (tier 1) beats misc notes.md (tier 2) and ignores flood_*.md
        try FileManager.default.removeItem(at: f21)
        try FileManager.default.removeItem(at: f20)
        let picked2 = try XCTUnwrap(reader.readLatestDigest())
        XCTAssertEqual(picked2.filename, "dry_run_2026-12-22.md")

        // If only flood_*.md remains, readLatestDigest returns nil
        try FileManager.default.removeItem(at: fDryRun)
        try FileManager.default.removeItem(at: fNotes)
        XCTAssertNil(reader.readLatestDigest())
    }

    func testItemRecordSnoozeHelpersAndDeprioritizedSorting() throws {
        let iso = ISO8601DateFormatter()
        iso.formatOptions = [.withInternetDateTime]
        let now = try XCTUnwrap(iso.date(from: "2026-12-21T10:00:00+08:00"))
        let futureISO = "2026-12-21T14:30:00+08:00"
        let pastISO = "2026-12-21T08:00:00+08:00"

        let snoozedP0 = ItemRecord(id: 1, priority: "P0", title: "Snoozed P0", status: "open", snoozedUntil: futureISO)
        let activeP0 = ItemRecord(id: 2, priority: "P0", title: "Active P0", status: "open", snoozedUntil: "")
        let expiredP1 = ItemRecord(id: 3, priority: "P1", title: "Expired Snooze P1", status: "open", snoozedUntil: pastISO)
        let snoozedP1 = ItemRecord(id: 4, priority: "P1", title: "Snoozed P1", status: "open", snoozedUntil: futureISO)
        let doneSnoozed = ItemRecord(id: 5, priority: "P0", title: "Done item", status: "done", snoozedUntil: futureISO)
        let malformedSnooze = ItemRecord(id: 6, priority: "P2", title: "Bad date", status: "open", snoozedUntil: "not-a-date")

        XCTAssertTrue(snoozedP0.isActivelySnoozed(at: now))
        XCTAssertTrue(snoozedP0.snoozeLabel(at: now)?.hasPrefix("已暂缓至 ") == true)
        XCTAssertTrue(snoozedP0.compactSnoozeLabel(at: now)?.hasPrefix("⏰ ") == true)

        XCTAssertFalse(activeP0.isActivelySnoozed(at: now))
        XCTAssertNil(activeP0.snoozeLabel(at: now))
        XCTAssertFalse(expiredP1.isActivelySnoozed(at: now))
        XCTAssertNil(expiredP1.compactSnoozeLabel(at: now))
        XCTAssertFalse(doneSnoozed.isActivelySnoozed(at: now))
        XCTAssertFalse(malformedSnooze.isActivelySnoozed(at: now))

        let sorted = ItemRecord.sortedDeprioritizingSnoozed([snoozedP0, snoozedP1, activeP0, expiredP1], at: now)
        XCTAssertEqual(sorted.map(\.id), [2, 1, 3, 4])
    }

    func testRuntimeDisplayFormatterHumanizesDurationTokensTimeAndSamples() throws {
        XCTAssertEqual(RuntimeDisplayFormatter.humanDuration(ms: 350), "< 1 秒")
        XCTAssertEqual(RuntimeDisplayFormatter.humanDuration(ms: 45_600), "45.6 秒")
        XCTAssertEqual(RuntimeDisplayFormatter.humanDuration(ms: 161_678), "2 分 41 秒")
        XCTAssertEqual(RuntimeDisplayFormatter.humanDuration(ms: 3_720_000), "1 小时 2 分")

        XCTAssertEqual(RuntimeDisplayFormatter.humanTokenCount(850), "约 850 Token")
        XCTAssertEqual(RuntimeDisplayFormatter.humanTokenCount(26_685), "约 2.7 万 Token")

        let iso = ISO8601DateFormatter()
        iso.formatOptions = [.withInternetDateTime]
        let now = try XCTUnwrap(iso.date(from: "2026-12-21T18:10:00+08:00"))
        XCTAssertEqual(RuntimeDisplayFormatter.humanRelativeTime("2026-12-21T18:09:40+08:00", now: now), "刚刚")
        XCTAssertTrue(RuntimeDisplayFormatter.humanRelativeTime("2026-12-21T18:06:40.226135+08:00", now: now).hasPrefix("今天 "))

        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeSample("2 chats scanned, 5 events inserted"),
            "已巡检 2 个群，新采集 5 条消息"
        )
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeSample("3 chats scanned, 0 events"),
            "已巡检 3 个群，暂无新增消息"
        )
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeSample("whatsapp whitelist_jids empty or has no @g.us group JIDs"),
            "未勾选监控群聊（请到「设置 → 监测范围」添加）"
        )
        XCTAssertEqual(RuntimeDisplayFormatter.humanizeSample("feishu idle (0 new events)"), "暂无新增消息")
        XCTAssertEqual(RuntimeDisplayFormatter.humanizeSample("0 feishu events inserted"), "暂无新增飞书与邮件消息")
        XCTAssertEqual(RuntimeDisplayFormatter.humanizeSample("5 feishu events inserted"), "新采集 5 条飞书与邮件消息")
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeSample("0 feishu events inserted (scanned 12/24 chats)"),
            "已巡检 12/24 群，暂无新增消息"
        )
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeSample("3 feishu events inserted (scanned 12/24 chats)"),
            "已巡检 12/24 群，新采集 3 条飞书与邮件消息"
        )
        XCTAssertEqual(RuntimeDisplayFormatter.humanizeSample("0 dev events inserted"), "暂无新增研发动态")
        XCTAssertEqual(RuntimeDisplayFormatter.humanizeSample("7 dev events inserted"), "新采集 7 条研发动态")
        XCTAssertEqual(RuntimeDisplayFormatter.humanizeSample("invoice scanned=4 inserted=2 skipped=2"), "已扫描 4 份，新处理 2 份发票")
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeSample("[dry-run] invoice scanned=0 would_ingest=0 skipped=0 errors=0"),
            "仅预览：暂无新增发票"
        )
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeSample("[dry-run] invoice scanned=5 would_ingest=2 skipped=3 errors=0"),
            "仅预览：扫描 5 条，待入库 2 张，跳过 3 条"
        )
        XCTAssertEqual(RuntimeDisplayFormatter.humanizeSample("voice scanned=1 processed=0 skipped=1 errors=0"), "收件箱暂无新录音")
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeSample("[dry-run] voice scanned=0 would_process=0 skipped=0"),
            "仅预览：暂无新增录音"
        )
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeSample("[dry-run] voice scanned=3 would_process=2 skipped=1"),
            "仅预览：扫描 3 条录音，待处理 2 条"
        )
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeError("task timed out after 180s"),
            "本轮巡检超时（超过 180 秒）"
        )
        XCTAssertEqual(RuntimeDisplayFormatter.humanizeError("connection refused"), "connection refused")
        XCTAssertEqual(RuntimeDisplayFormatter.humanizeError("   "), "")
    }

    func testLocalNotifierSpoolConsumptionAndMarkdownStripping() throws {
        // 1. Markdown stripping preserves plain text & snake_case identifiers while removing syntax noise
        let cleaned = LocalNotifier.stripMarkdownForBanner(
            title: "## **P0 告警**：`collect_wechat` 异常",
            body: """
            - 请检查 [诊断报告](https://example.com/report)
            > **原因**：__网络超时__ 与 *重试失败*
            ---
            `task_id` 保持完整
            """
        )
        XCTAssertEqual(cleaned.title, "P0 告警：collect_wechat 异常")
        XCTAssertTrue(cleaned.body.contains("· 请检查 诊断报告"))
        XCTAssertTrue(cleaned.body.contains("原因：网络超时 与 重试失败"))
        XCTAssertTrue(cleaned.body.contains("task_id 保持完整"))
        XCTAssertFalse(cleaned.body.contains("**"))
        XCTAssertFalse(cleaned.body.contains("__"))
        XCTAssertFalse(cleaned.body.contains("https://example.com/report"))

        // 2. Spool consumption reads sorted *.json files, strips Markdown, ignores hidden/tmp/symlinks, and removes claimed files
        let spoolDir = LocalNotifier.spoolDirectoryURL(assistantHome: tempDir)
        try FileManager.default.createDirectory(at: spoolDir, withIntermediateDirectories: true)

        let item1JSON = """
        {"id":"notif-001","title":"**紧急事项**","body":"- 请尽快查看 `Model-A` 进展","created_at":"2026-12-21T09:00:00+08:00"}
        """
        let item2JSON = """
        {"id":"notif-002","title":"晨报已生成","body":"今日共 3 条待办","created_at":"2026-12-21T09:01:00+08:00"}
        """
        try Data(item1JSON.utf8).write(to: spoolDir.appendingPathComponent("001_first.json"))
        try Data(item2JSON.utf8).write(to: spoolDir.appendingPathComponent("002_second.json"))
        try Data("{corrupt".utf8).write(to: spoolDir.appendingPathComponent("003_corrupt.json"))
        try Data("{}".utf8).write(to: spoolDir.appendingPathComponent(".tmp.pending.json"))

        // Symlink pointing outside spool dir must NEVER be read or removed
        let outsideFile = tempDir.appendingPathComponent("outside.json")
        try Data(item2JSON.utf8).write(to: outsideFile)
        try FileManager.default.createSymbolicLink(
            at: spoolDir.appendingPathComponent("004_symlink.json"),
            withDestinationURL: outsideFile
        )

        let items = LocalNotifier.consumeSpoolItems(assistantHome: tempDir)
        XCTAssertEqual(items.count, 2)
        XCTAssertEqual(items[0].id, "notif-001")
        XCTAssertEqual(items[0].title, "紧急事项")
        XCTAssertEqual(items[0].body, "· 请尽快查看 Model-A 进展")
        XCTAssertEqual(items[1].id, "notif-002")
        XCTAssertEqual(items[1].title, "晨报已生成")
        XCTAssertEqual(items[1].body, "今日共 3 条待办")

        // Consumed files are removed atomically so a second drain returns empty (no duplicate banners)
        XCTAssertTrue(LocalNotifier.consumeSpoolItems(assistantHome: tempDir).isEmpty)
        XCTAssertFalse(FileManager.default.fileExists(atPath: spoolDir.appendingPathComponent("001_first.json").path))
        XCTAssertFalse(FileManager.default.fileExists(atPath: spoolDir.appendingPathComponent("002_second.json").path))
        XCTAssertTrue(FileManager.default.fileExists(atPath: outsideFile.path), "Symlink target outside spool dir must remain untouched")
    }

    func testPersonaConfigAndGlobalWorkspaceDirRoundTripAndValidation() throws {
        // 1. Defaults match backend contract (even when decoding legacy JSON missing new keys)
        let legacyDecoded = try JSONDecoder().decode(MonitorConfig.self, from: Data("""
        {
          "schema_version": 1,
          "global": { "redact_outbound": true },
          "llm": { "base_url": "https://api.example.com/v1", "default_model": "gpt-4o-mini" }
        }
        """.utf8))
        XCTAssertEqual(legacyDecoded.global.workspaceDir, "")
        XCTAssertEqual(legacyDecoded.channels.feishu.publicMailboxes, [])
        XCTAssertEqual(legacyDecoded.channels.feishu.selfEmail, "")
        XCTAssertTrue(legacyDecoded.persona.enabled)
        XCTAssertEqual(legacyDecoded.persona.evidenceThreshold, 3)
        XCTAssertEqual(legacyDecoded.persona.audienceOverrides, [:])
        XCTAssertEqual(legacyDecoded.persona.selfAliases, [])
        XCTAssertNoThrow(try ConfigStore.validate(legacyDecoded))

        // 2. Round-trip persistence via ConfigStore
        let store = ConfigStore(assistantHome: tempDir)
        var cfg = legacyDecoded
        cfg.global.workspaceDir = "~/demo-workbench"
        cfg.channels.feishu.publicMailboxes = ["sales@example.com", "support@example.com"]
        cfg.channels.feishu.selfEmail = "owner@example.com"
        cfg.persona = PersonaConfig(
            enabled: false,
            evidenceThreshold: 7,
            audienceOverrides: [
                "50000000001@chatroom": "supplier",
                "oc_demo_mgmt": "management"
            ],
            selfAliases: ["DemoOwner", "OwnerAlias"]
        )
        try store.saveMonitorConfig(cfg)
        let reloaded = try store.loadMonitorConfig()
        XCTAssertEqual(reloaded.global.workspaceDir, "~/demo-workbench")
        XCTAssertEqual(reloaded.channels.feishu.publicMailboxes, ["sales@example.com", "support@example.com"])
        XCTAssertEqual(reloaded.channels.feishu.selfEmail, "owner@example.com")
        XCTAssertEqual(reloaded.persona, cfg.persona)

        // 3. Fail-closed validation: threshold outside 1...20 and invalid audience bucket rejected
        for badThreshold: UInt32 in [0, 21, 99] {
            var bad = reloaded
            bad.persona.evidenceThreshold = badThreshold
            XCTAssertThrowsError(try ConfigStore.validate(bad)) { err in
                guard case .invalidPersonaConfig = err as? ConfigStoreError else {
                    XCTFail("Expected invalidPersonaConfig for threshold \(badThreshold), got \(err)")
                    return
                }
            }
        }
        for badBucket in ["", "all", "family", "unknown_bucket"] {
            var bad = reloaded
            bad.persona.audienceOverrides = ["oc_demo_team": badBucket]
            XCTAssertThrowsError(try ConfigStore.validate(bad)) { err in
                guard case .invalidPersonaConfig = err as? ConfigStoreError else {
                    XCTFail("Expected invalidPersonaConfig for bucket '\(badBucket)', got \(err)")
                    return
                }
            }
        }
        for badKey in ["", "   ", "\t\n"] {
            var bad = reloaded
            bad.persona.audienceOverrides = [badKey: "internal_team"]
            XCTAssertThrowsError(try store.saveMonitorConfig(bad)) { err in
                guard case .invalidPersonaConfig = err as? ConfigStoreError else {
                    XCTFail("Expected invalidPersonaConfig for key '\(badKey)', got \(err)")
                    return
                }
            }
        }
        // All 5 valid buckets pass validation
        for okBucket in AudienceBucket.concreteCases.map(\.rawValue) {
            var ok = reloaded
            ok.persona.audienceOverrides = ["oc_demo_test": okBucket]
            XCTAssertNoThrow(try ConfigStore.validate(ok), "Expected valid bucket: \(okBucket)")
        }
    }

    func testStoreReaderPersonaTablesV6AndLegacyPreV6AndReports() throws {
        // 1. Legacy pre-v6 DB (no behavior_episodes / persona_rules tables) returns empty safely
        let legacyHome = tempDir.appendingPathComponent("legacy_pre_v6", isDirectory: true)
        try FileManager.default.createDirectory(at: legacyHome, withIntermediateDirectories: true)
        let legacyReader = StoreReader(assistantHome: legacyHome)
        var legacyDb: OpaquePointer?
        XCTAssertEqual(sqlite3_open_v2(legacyReader.databaseURL.path, &legacyDb, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, nil), SQLITE_OK)
        XCTAssertEqual(sqlite3_exec(legacyDb, "CREATE TABLE items (id INTEGER PRIMARY KEY, status TEXT NOT NULL);", nil, nil, nil), SQLITE_OK)
        sqlite3_close(legacyDb)

        let legacySnap = try legacyReader.readDashboardSnapshot()
        XCTAssertTrue(legacySnap.behaviorEpisodes.isEmpty)
        XCTAssertTrue(legacySnap.personaRules.isEmpty)
        XCTAssertEqual(legacySnap.personaMetrics.totalEpisodes, 0)
        XCTAssertEqual(legacySnap.personaMetrics.confirmedRulesCount, 0)
        XCTAssertEqual(legacySnap.personaMetrics.candidateRulesCount, 0)
        XCTAssertNil(legacySnap.latestWeeklyReport)
        XCTAssertNil(legacySnap.latestMonthlyReport)
        XCTAssertTrue(try legacyReader.readBehaviorEpisodes().isEmpty)
        XCTAssertTrue(try legacyReader.readPersonaRules().isEmpty)

        // 2. v6 DB with behavior_episodes, persona_rules, weekly & monthly reports
        let v6Home = tempDir.appendingPathComponent("v6_persona_home", isDirectory: true)
        let v6Reader = StoreReader(assistantHome: v6Home)
        try FileManager.default.createDirectory(at: v6Reader.weeklyDirURL, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: v6Reader.monthlyDirURL, withIntermediateDirectories: true)

        let weeklyCanonical = v6Reader.weeklyDirURL.appendingPathComponent("2026-W51.md")
        let weeklyDryRun = v6Reader.weeklyDirURL.appendingPathComponent("dry_run_2026-W52.md")
        let weeklyFlood = v6Reader.weeklyDirURL.appendingPathComponent("flood_2026-W52.md")
        try Data("# Weekly W51".utf8).write(to: weeklyCanonical)
        try Data("# Weekly DryRun W52".utf8).write(to: weeklyDryRun)
        try Data("# Weekly Flood".utf8).write(to: weeklyFlood)

        let monthlyCanonical = v6Reader.monthlyDirURL.appendingPathComponent("2026-12.md")
        let monthlyOlder = v6Reader.monthlyDirURL.appendingPathComponent("2026-11.md")
        try Data("# Monthly Dec".utf8).write(to: monthlyCanonical)
        try Data("# Monthly Nov".utf8).write(to: monthlyOlder)

        // Reject symlinks escaping monthly directory
        let outsideReport = tempDir.appendingPathComponent("2026-13.md")
        try Data("# Escaped".utf8).write(to: outsideReport)
        try FileManager.default.createSymbolicLink(
            at: v6Reader.monthlyDirURL.appendingPathComponent("2026-13.md"),
            withDestinationURL: outsideReport
        )

        var v6Db: OpaquePointer?
        XCTAssertEqual(sqlite3_open_v2(v6Reader.databaseURL.path, &v6Db, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, nil), SQLITE_OK)
        defer { if let v6Db { sqlite3_close(v6Db) } }
        let v6SQL = """
        CREATE TABLE behavior_episodes (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            item_id INTEGER,
            channel TEXT NOT NULL DEFAULT '',
            chat_id TEXT NOT NULL DEFAULT '',
            audience_bucket TEXT NOT NULL DEFAULT '',
            topic_bucket TEXT NOT NULL DEFAULT '',
            context_summary TEXT NOT NULL DEFAULT '',
            ai_draft TEXT NOT NULL DEFAULT '',
            user_action TEXT NOT NULL DEFAULT '',
            user_reply TEXT NOT NULL DEFAULT '',
            delegate_to TEXT NOT NULL DEFAULT '',
            outcome TEXT NOT NULL DEFAULT '',
            edit_distance_ratio REAL,
            provenance TEXT NOT NULL DEFAULT '',
            source_ref TEXT NOT NULL DEFAULT '',
            dedup_key TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL DEFAULT '',
            updated_at TEXT NOT NULL DEFAULT ''
        );
        CREATE TABLE persona_rules (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            audience_bucket TEXT NOT NULL DEFAULT 'all',
            category TEXT NOT NULL DEFAULT 'decision',
            rule_text TEXT NOT NULL DEFAULT '',
            evidence_count INTEGER NOT NULL DEFAULT 0,
            status TEXT NOT NULL DEFAULT 'candidate',
            source_note TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL DEFAULT '',
            updated_at TEXT NOT NULL DEFAULT ''
        );
        INSERT INTO behavior_episodes (item_id, channel, chat_id, audience_bucket, topic_bucket, context_summary, ai_draft, user_action, user_reply, delegate_to, outcome, edit_distance_ratio, provenance, source_ref, dedup_key, created_at, updated_at)
        VALUES
            (10, 'wechat', '50000000001@chatroom', 'supplier', 'delivery', 'Confirm batch ETA', 'Please confirm ETA.', 'reply', 'Please confirm ETA today.', '', 'sent', 0.05, 'observed', 'wechat:50000000001@chatroom', 'ep_1', '2026-12-21T09:00:00+08:00', '2026-12-21T09:00:00+08:00'),
            (11, 'feishu', 'oc_demo_team', 'internal_team', 'bug', 'Debug login timeout', 'Check logs and retry.', 'reply', 'Check auth service logs first.', '', 'sent', 0.45, 'observed', 'feishu:oc_demo_team', 'ep_2', '2026-12-21T10:00:00+08:00', '2026-12-21T10:00:00+08:00'),
            (NULL, 'whatsapp', '120363000000000001@g.us', 'overseas_client', 'quote', 'Forward pricing query', '', 'delegate', '', 'SalesLead', 'delegated', NULL, 'observed', 'whatsapp:120363000000000001@g.us', 'ep_3', '2026-12-21T11:00:00+08:00', '2026-12-21T11:00:00+08:00');
        INSERT INTO persona_rules (audience_bucket, category, rule_text, evidence_count, status, source_note, created_at, updated_at)
        VALUES
            ('supplier', 'style', 'Keep ETA requests concise', 4, 'confirmed', 'auto', '2026-12-20T09:00:00+08:00', '2026-12-21T09:00:00+08:00'),
            ('overseas_client', 'decision', 'Confirm lead time before quoting', 3, 'candidate', 'auto', '2026-12-21T08:00:00+08:00', '2026-12-21T10:00:00+08:00'),
            ('internal_team', 'style', 'Old rejected rule', 1, 'rejected', 'manual', '2026-12-19T08:00:00+08:00', '2026-12-19T08:00:00+08:00');
        """
        XCTAssertEqual(sqlite3_exec(v6Db, v6SQL, nil, nil, nil), SQLITE_OK)

        let v6Snap = try v6Reader.readDashboardSnapshot()
        XCTAssertEqual(v6Snap.behaviorEpisodes.count, 3)
        XCTAssertNil(v6Snap.behaviorEpisodes.first?.itemId)
        XCTAssertNil(v6Snap.behaviorEpisodes.first?.editDistanceRatio)
        XCTAssertEqual(v6Snap.behaviorEpisodes.first?.userAction, "delegate")
        XCTAssertEqual(v6Snap.behaviorEpisodes[1].userAction, "reply")
        XCTAssertEqual(v6Snap.behaviorEpisodes[1].userReply, "Check auth service logs first.")
        XCTAssertEqual(v6Snap.personaRules.count, 3)
        XCTAssertEqual(v6Snap.personaRules.first?.status, "candidate", "Candidates should sort before confirmed/rejected")
        XCTAssertEqual(v6Snap.personaMetrics.totalEpisodes, 3)
        XCTAssertEqual(v6Snap.personaMetrics.draftReplyCount, 2)
        XCTAssertEqual(v6Snap.personaMetrics.directAdoptCount, 1)
        XCTAssertEqual(v6Snap.personaMetrics.directAdoptRate, 0.5, accuracy: 0.001)
        XCTAssertEqual(v6Snap.personaMetrics.avgEditDistanceRatio, 0.25, accuracy: 0.001)
        XCTAssertEqual(v6Snap.personaMetrics.confirmedRulesCount, 1)
        XCTAssertEqual(v6Snap.personaMetrics.candidateRulesCount, 1)
        XCTAssertEqual(v6Snap.personaMetrics.episodesByBucket["supplier"], 1)
        XCTAssertEqual(v6Snap.personaMetrics.episodesByBucket["internal_team"], 1)
        XCTAssertEqual(v6Snap.personaMetrics.episodesByBucket["overseas_client"], 1)

        XCTAssertEqual(v6Snap.latestWeeklyReport?.filename, "2026-W51.md")
        XCTAssertEqual(v6Snap.latestMonthlyReport?.filename, "2026-12.md")
        XCTAssertEqual(v6Reader.readLatestReport(subdir: "../daily")?.filename, nil)
    }

    func testStoreReaderPersonaMetricsExactAcrossMoreThan300Episodes() throws {
        let home = tempDir.appendingPathComponent("v6_persona_310_home", isDirectory: true)
        let reader = StoreReader(assistantHome: home)
        try FileManager.default.createDirectory(at: reader.databaseURL.deletingLastPathComponent(), withIntermediateDirectories: true)

        var db: OpaquePointer?
        XCTAssertEqual(sqlite3_open_v2(reader.databaseURL.path, &db, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, nil), SQLITE_OK)
        defer { if let db { sqlite3_close(db) } }

        let schemaSQL = """
        CREATE TABLE behavior_episodes (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            item_id INTEGER,
            channel TEXT NOT NULL DEFAULT '',
            chat_id TEXT NOT NULL DEFAULT '',
            audience_bucket TEXT NOT NULL DEFAULT '',
            topic_bucket TEXT NOT NULL DEFAULT '',
            context_summary TEXT NOT NULL DEFAULT '',
            ai_draft TEXT NOT NULL DEFAULT '',
            user_action TEXT NOT NULL DEFAULT '',
            user_reply TEXT NOT NULL DEFAULT '',
            delegate_to TEXT NOT NULL DEFAULT '',
            outcome TEXT NOT NULL DEFAULT '',
            edit_distance_ratio REAL,
            provenance TEXT NOT NULL DEFAULT '',
            source_ref TEXT NOT NULL DEFAULT '',
            dedup_key TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL DEFAULT '',
            updated_at TEXT NOT NULL DEFAULT ''
        );
        CREATE TABLE persona_rules (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            audience_bucket TEXT NOT NULL DEFAULT 'all',
            category TEXT NOT NULL DEFAULT 'decision',
            rule_text TEXT NOT NULL DEFAULT '',
            evidence_count INTEGER NOT NULL DEFAULT 0,
            status TEXT NOT NULL DEFAULT 'candidate',
            source_note TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL DEFAULT '',
            updated_at TEXT NOT NULL DEFAULT ''
        );
        BEGIN TRANSACTION;
        """
        XCTAssertEqual(sqlite3_exec(db, schemaSQL, nil, nil, nil), SQLITE_OK)

        let insertEpSQL = """
        INSERT INTO behavior_episodes (
            item_id, channel, chat_id, audience_bucket, topic_bucket, context_summary,
            ai_draft, user_action, user_reply, delegate_to, outcome, edit_distance_ratio,
            provenance, source_ref, dedup_key, created_at, updated_at
        ) VALUES (NULL, 'wechat', 'chat_demo', ?, 'delivery', 'Summary', ?, ?, 'Sent', '', 'sent', ?, 'observed', 'ref', ?, '2026-12-21T10:00:00+08:00', '2026-12-21T10:00:00+08:00');
        """
        var epStmt: OpaquePointer?
        XCTAssertEqual(sqlite3_prepare_v2(db, insertEpSQL, -1, &epStmt, nil), SQLITE_OK)
        defer { sqlite3_finalize(epStmt) }

        let SQLITE_TRANSIENT = unsafeBitCast(-1, to: sqlite3_destructor_type.self)
        func insertEpisode(bucket: String, draft: String, action: String, ratio: Double?, key: String) {
            sqlite3_reset(epStmt)
            sqlite3_clear_bindings(epStmt)
            sqlite3_bind_text(epStmt, 1, bucket, -1, SQLITE_TRANSIENT)
            sqlite3_bind_text(epStmt, 2, draft, -1, SQLITE_TRANSIENT)
            sqlite3_bind_text(epStmt, 3, action, -1, SQLITE_TRANSIENT)
            if let ratio {
                sqlite3_bind_double(epStmt, 4, ratio)
            } else {
                sqlite3_bind_null(epStmt, 4)
            }
            sqlite3_bind_text(epStmt, 5, key, -1, SQLITE_TRANSIENT)
            XCTAssertEqual(sqlite3_step(epStmt), SQLITE_DONE)
        }

        // 100 supplier draft replies: 99 ratio=0.10, 1 ratio=-0.20 (clamped to 0.0); 2 use mixed-case bucket/action
        for i in 0..<100 {
            let bucket = i < 2 ? " Supplier " : "supplier"
            let action = i < 2 ? "REPLY" : "reply"
            let ratio = i == 0 ? -0.20 : 0.10
            insertEpisode(bucket: bucket, draft: "Draft \(i)", action: action, ratio: ratio, key: "sup_\(i)")
        }
        // 100 internal_team draft replies: 99 ratio=0.50, 1 ratio=1.40 (clamped to 1.0)
        for i in 0..<100 {
            let ratio = i == 0 ? 1.40 : 0.50
            insertEpisode(bucket: "internal_team", draft: "Team draft \(i)", action: "reply", ratio: ratio, key: "team_\(i)")
        }
        // 100 passive overseas_client episodes: empty/whitespace ai_draft and ratio=0.0 must NOT dilute metrics
        for i in 0..<100 {
            let draft = i % 2 == 0 ? "" : "   "
            insertEpisode(bucket: "overseas_client", draft: draft, action: "reply", ratio: 0.0, key: "pass_\(i)")
        }
        // 10 management draft replies with NULL edit_distance_ratio
        for i in 0..<10 {
            insertEpisode(bucket: "management", draft: "Mgmt draft \(i)", action: "reply", ratio: nil, key: "mgmt_\(i)")
        }

        let insertRuleSQL = """
        INSERT INTO persona_rules (audience_bucket, category, rule_text, evidence_count, status, source_note, created_at, updated_at)
        VALUES ('supplier', 'style', ?, 3, ?, 'auto', '2026-12-21T09:00:00+08:00', '2026-12-21T09:00:00+08:00');
        """
        var ruleStmt: OpaquePointer?
        XCTAssertEqual(sqlite3_prepare_v2(db, insertRuleSQL, -1, &ruleStmt, nil), SQLITE_OK)
        defer { sqlite3_finalize(ruleStmt) }
        for i in 0..<305 {
            sqlite3_reset(ruleStmt)
            sqlite3_clear_bindings(ruleStmt)
            sqlite3_bind_text(ruleStmt, 1, "Rule \(i)", -1, SQLITE_TRANSIENT)
            sqlite3_bind_text(ruleStmt, 2, i < 150 ? "confirmed" : "candidate", -1, SQLITE_TRANSIENT)
            XCTAssertEqual(sqlite3_step(ruleStmt), SQLITE_DONE)
        }
        XCTAssertEqual(sqlite3_exec(db, "COMMIT;", nil, nil, nil), SQLITE_OK)

        let snap = try reader.readDashboardSnapshot()
        XCTAssertEqual(snap.behaviorEpisodes.count, 300)
        XCTAssertEqual(snap.personaRules.count, 300)
        XCTAssertEqual(snap.personaMetrics.totalEpisodes, 310)
        XCTAssertEqual(snap.personaMetrics.draftReplyCount, 210)
        XCTAssertEqual(snap.personaMetrics.directAdoptCount, 100)
        XCTAssertEqual(snap.personaMetrics.directAdoptRate, 100.0 / 210.0, accuracy: 0.0001)
        XCTAssertEqual(snap.personaMetrics.editDistanceSampleCount, 200)
        // Clamped sum: (99 * 0.10 + 0.0) + (99 * 0.50 + 1.0) = 60.4 over 200 samples
        XCTAssertEqual(snap.personaMetrics.avgEditDistanceRatio, 60.4 / 200.0, accuracy: 0.0001)
        XCTAssertEqual(snap.personaMetrics.episodesByBucket["supplier"], 100)
        XCTAssertEqual(snap.personaMetrics.episodesByBucket["internal_team"], 100)
        XCTAssertEqual(snap.personaMetrics.episodesByBucket["overseas_client"], 100)
        XCTAssertEqual(snap.personaMetrics.episodesByBucket["management"], 10)
        XCTAssertEqual(snap.personaMetrics.episodesByBucket.values.reduce(0, +), 310)
        XCTAssertEqual(snap.personaMetrics.confirmedRulesCount, 150)
        XCTAssertEqual(snap.personaMetrics.candidateRulesCount, 155)
    }

    func testForceDigestAndPersonaRuleMutationsOverIPCAndCLI() async throws {
        // 1. IPCClient round-trip for forceDigest & persona_rule_* commands
        let sockDir = URL(fileURLWithPath: "/tmp/wb-ipc-p-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(at: sockDir, withIntermediateDirectories: true)
        XCTAssertEqual(chmod(sockDir.path, 0o700), 0)
        defer { try? FileManager.default.removeItem(at: sockDir) }

        let sockPath = sockDir.appendingPathComponent("ipc.sock").path
        let serverFd = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        XCTAssertGreaterThanOrEqual(serverFd, 0)
        defer { Darwin.close(serverFd) }

        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let pathBytes = sockPath.utf8CString
        withUnsafeMutableBytes(of: &addr.sun_path) { dst in
            pathBytes.withUnsafeBytes { src in dst.copyMemory(from: src) }
        }
        let addrLen = socklen_t(MemoryLayout<sockaddr_un>.offset(of: \.sun_path)! + pathBytes.count)
        let bindRc = withUnsafePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                Darwin.bind(serverFd, sockPtr, addrLen)
            }
        }
        XCTAssertEqual(bindRc, 0)
        XCTAssertEqual(Darwin.listen(serverFd, 6), 0)

        var capturedRequests: [IPCRequest] = []
        let serverDone = expectation(description: "UDS server handled 4 persona/digest requests")
        DispatchQueue.global(qos: .userInitiated).async {
            for _ in 0..<4 {
                let clientFd = Darwin.accept(serverFd, nil, nil)
                if clientFd >= 0 {
                    defer { Darwin.close(clientFd) }
                    var buf = [UInt8](repeating: 0, count: 4096)
                    let n = Darwin.read(clientFd, &buf, buf.count)
                    if n > 0, let req = try? JSONDecoder().decode(IPCRequest.self, from: Data(buf[0..<n])) {
                        capturedRequests.append(req)
                        let payload: JSONValue = req.cmd == "persona_rule_delete"
                            ? .object(["deleted": .bool(true)])
                            : .object(["ok": .bool(true)])
                        let resp = IPCResponse(id: req.id, ok: true, data: payload, error: nil)
                        if var out = try? JSONEncoder().encode(resp) {
                            out.append(0x0A)
                            _ = out.withUnsafeBytes { raw in
                                Darwin.write(clientFd, raw.baseAddress, raw.count)
                            }
                        }
                    }
                }
            }
            serverDone.fulfill()
        }

        let client = IPCClient(socketPath: sockPath, timeoutSeconds: 3)
        XCTAssertTrue(try client.runTask(taskId: "job_digest_and_health", dryRun: false, forceDigest: true).ok)
        XCTAssertTrue(try client.upsertPersonaRule(audienceBucket: "supplier", category: "style", ruleText: "Be concise", status: "confirmed", sourceNote: "manual").ok)
        XCTAssertTrue(try client.updatePersonaRule(id: 5, status: "disabled", ruleText: "Updated rule").ok)
        let delResp = try await client.deletePersonaRule(id: 5)
        XCTAssertEqual(delResp.objectValue?["deleted"]?.boolValue, true)
        await fulfillment(of: [serverDone], timeout: 3.0)

        XCTAssertEqual(capturedRequests.count, 4)
        XCTAssertEqual(capturedRequests[0].cmd, "run")
        XCTAssertEqual(capturedRequests[0].args["task_id"], .string("job_digest_and_health"))
        XCTAssertEqual(capturedRequests[0].args["dry_run"], .bool(false))
        XCTAssertEqual(capturedRequests[0].args["force_digest"], .bool(true))

        XCTAssertEqual(capturedRequests[1].cmd, "persona_rule_upsert")
        XCTAssertEqual(capturedRequests[1].args["audience_bucket"], .string("supplier"))
        XCTAssertEqual(capturedRequests[1].args["category"], .string("style"))
        XCTAssertEqual(capturedRequests[1].args["rule_text"], .string("Be concise"))
        XCTAssertEqual(capturedRequests[1].args["status"], .string("confirmed"))
        XCTAssertEqual(capturedRequests[1].args["source_note"], .string("manual"))

        XCTAssertEqual(capturedRequests[2].cmd, "persona_rule_update")
        XCTAssertEqual(capturedRequests[2].args["id"], .integer(5))
        XCTAssertEqual(capturedRequests[2].args["status"], .string("disabled"))
        XCTAssertEqual(capturedRequests[2].args["rule_text"], .string("Updated rule"))

        XCTAssertEqual(capturedRequests[3].cmd, "persona_rule_delete")
        XCTAssertEqual(capturedRequests[3].args["id"], .integer(5))

        // 2. CLIRunner fallback subcommands use equals-form (safe for hyphen-prefixed text/notes) + fail-closed checks
        let mockBin = tempDir.appendingPathComponent("mock-persona-cli")
        let script = """
        #!/bin/sh
        set -eu
        cmd="${1:-}"
        shift || true
        case "$cmd" in
          run)
            [ "$1" = "--task" ] && [ "$2" = "job_digest_and_health" ] && [ "$3" = "--force-digest" ] || exit 2
            printf 'ok\n'
            ;;
          persona-rule-upsert)
            [ "$1" = "--bucket=supplier" ] && [ "$2" = "--category=style" ] && [ "$3" = "--text=- lead with deadline" ] && [ "$4" = "--status=confirmed" ] && [ "$5" = "--note=- manual" ] && [ "$6" = "--json" ] || exit 2
            printf '{"ok":true,"id":42}\n'
            ;;
          persona-rule-update)
            if [ "$2" = "999" ]; then
              printf '{"ok":false,"error":"rule not found"}\n'
              exit 0
            fi
            [ "$1" = "--id" ] && [ "$2" = "42" ] && [ "$3" = "--status=disabled" ] && [ "$4" = "--text=- revised" ] && [ "$5" = "--json" ] || exit 2
            printf '{"ok":true,"id":42}\n'
            ;;
          persona-rule-delete)
            if [ "$2" = "409" ]; then
              printf '{"id":409,"deleted":false}\n'
              exit 0
            fi
            [ "$1" = "--id" ] && [ "$2" = "42" ] && [ "$3" = "--json" ] || exit 2
            printf '{"id":42,"deleted":true}\n'
            ;;
          *)
            exit 2
            ;;
        esac
        """
        try Data(script.utf8).write(to: mockBin)
        XCTAssertEqual(chmod(mockBin.path, 0o700), 0)

        let runner = CLIRunner(assistantHome: tempDir, binaryPath: mockBin.path)
        _ = try await runner.runTaskOnce(taskId: "job_digest_and_health", dryRun: false, forceDigest: true)
        _ = try await runner.upsertPersonaRule(
            audienceBucket: "supplier",
            category: "style",
            ruleText: "- lead with deadline",
            status: "confirmed",
            sourceNote: "- manual"
        )
        _ = try await runner.updatePersonaRule(id: 42, status: "disabled", ruleText: "- revised")
        try await runner.deletePersonaRule(id: 42)

        do {
            _ = try await runner.updatePersonaRule(id: 999, status: "confirmed")
            XCTFail("Expected ok=false to fail closed")
        } catch let err as CLIRunnerError {
            guard case .invalidOutput = err else {
                XCTFail("Expected CLIRunnerError.invalidOutput, got \(err)")
                return
            }
        }
        do {
            try await runner.deletePersonaRule(id: 409)
            XCTFail("Expected deleted=false to fail closed")
        } catch let err as CLIRunnerError {
            guard case .invalidOutput = err else {
                XCTFail("Expected CLIRunnerError.invalidOutput, got \(err)")
                return
            }
        }
    }

    func testQueueFlushIPCPayloadAndPayloadSummaryExtraction() throws {
        // 1. RuntimeDisplayFormatter.extractPayloadSummary extracts readable summary without leaking raw JSON
        XCTAssertEqual(
            RuntimeDisplayFormatter.extractPayloadSummary(#"{"body_summary":"客户询问下批交付日期","card":{"type":"interactive"}}"#),
            "客户询问下批交付日期"
        )
        XCTAssertEqual(
            RuntimeDisplayFormatter.extractPayloadSummary(#"{"summary":"备用摘要"}"#),
            "备用摘要"
        )
        XCTAssertEqual(
            RuntimeDisplayFormatter.extractPayloadSummary(#"{"card":{"type":"interactive"}}"#),
            ""
        )
        XCTAssertEqual(RuntimeDisplayFormatter.extractPayloadSummary("{corrupt"), "")
        XCTAssertEqual(RuntimeDisplayFormatter.extractPayloadSummary("  纯文本提醒  "), "纯文本提醒")
        XCTAssertEqual(RuntimeDisplayFormatter.extractPayloadSummary("   "), "")

        let iso = ISO8601DateFormatter()
        iso.formatOptions = [.withInternetDateTime]
        let now = try XCTUnwrap(iso.date(from: "2026-12-21T23:00:00+08:00"))
        XCTAssertEqual(RuntimeDisplayFormatter.formatShortTimestamp("2026-12-22T09:00:00+08:00", now: now), "12-22 09:00")
        XCTAssertEqual(RuntimeDisplayFormatter.formatShortTimestamp("", now: now), "—")

        // 2. IPCClient.flushPendingQueue sends force & optional id properly
        let sockDir = URL(fileURLWithPath: "/tmp/wb-ipc-q-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(at: sockDir, withIntermediateDirectories: true)
        XCTAssertEqual(chmod(sockDir.path, 0o700), 0)
        defer { try? FileManager.default.removeItem(at: sockDir) }

        let sockPath = sockDir.appendingPathComponent("ipc.sock").path
        let serverFd = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        XCTAssertGreaterThanOrEqual(serverFd, 0)
        defer { Darwin.close(serverFd) }

        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let pathBytes = sockPath.utf8CString
        withUnsafeMutableBytes(of: &addr.sun_path) { dst in
            pathBytes.withUnsafeBytes { src in dst.copyMemory(from: src) }
        }
        let addrLen = socklen_t(MemoryLayout<sockaddr_un>.offset(of: \.sun_path)! + pathBytes.count)
        let bindRc = withUnsafePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                Darwin.bind(serverFd, sockPtr, addrLen)
            }
        }
        XCTAssertEqual(bindRc, 0)
        XCTAssertEqual(Darwin.listen(serverFd, 4), 0)

        var captured: [IPCRequest] = []
        let done = expectation(description: "UDS server handled 2 queue-flush requests")
        DispatchQueue.global(qos: .userInitiated).async {
            for _ in 0..<2 {
                let clientFd = Darwin.accept(serverFd, nil, nil)
                if clientFd >= 0 {
                    defer { Darwin.close(clientFd) }
                    var buf = [UInt8](repeating: 0, count: 4096)
                    let n = Darwin.read(clientFd, &buf, buf.count)
                    if n > 0, let req = try? JSONDecoder().decode(IPCRequest.self, from: Data(buf[0..<n])) {
                        captured.append(req)
                        let resp = IPCResponse(
                            id: req.id,
                            ok: true,
                            data: .object(["flushed_count": .integer(1), "dry_run": .bool(false)]),
                            error: nil
                        )
                        if var out = try? JSONEncoder().encode(resp) {
                            out.append(0x0A)
                            _ = out.withUnsafeBytes { raw in Darwin.write(clientFd, raw.baseAddress, raw.count) }
                        }
                    }
                }
            }
            done.fulfill()
        }

        let client = IPCClient(socketPath: sockPath, timeoutSeconds: 3)
        XCTAssertTrue(try client.flushPendingQueue(dryRun: false, force: true, id: nil).ok)
        XCTAssertTrue(try client.flushPendingQueue(dryRun: true, force: true, id: 79).ok)
        wait(for: [done], timeout: 3.0)

        XCTAssertEqual(captured.count, 2)
        XCTAssertEqual(captured[0].cmd, "queue-flush")
        XCTAssertEqual(captured[0].args["dry_run"], .bool(false))
        XCTAssertEqual(captured[0].args["force"], .bool(true))
        XCTAssertNil(captured[0].args["id"])

        XCTAssertEqual(captured[1].cmd, "queue-flush")
        XCTAssertEqual(captured[1].args["dry_run"], .bool(true))
        XCTAssertEqual(captured[1].args["force"], .bool(true))
        XCTAssertEqual(captured[1].args["id"], .integer(79))
    }

    func testDevChannelLocalGitScanSettingsRoundTripAndValidation() throws {
        // 1. Default & legacy JSON missing local_git_max_depth / local_git_exclude_dirs
        let defaults = DevChannelConfig.makeDefault()
        XCTAssertEqual(defaults.localGitMaxDepth, 4)
        XCTAssertEqual(defaults.localGitExcludeDirs, [])
        XCTAssertEqual(defaults.githubRepos, [])

        let legacyJSON = """
        { "github_orgs": ["acme-org"], "local_git_roots": ["~/demo-dev"] }
        """
        let legacyDecoded = try JSONDecoder().decode(DevChannelConfig.self, from: Data(legacyJSON.utf8))
        XCTAssertEqual(legacyDecoded.localGitMaxDepth, 4)
        XCTAssertEqual(legacyDecoded.localGitExcludeDirs, [])
        XCTAssertEqual(legacyDecoded.githubOrgs, ["acme-org"])
        XCTAssertEqual(legacyDecoded.githubRepos, [])

        // 2. Round-trip preserves custom values and snake_case keys
        let custom = DevChannelConfig(
            githubOrgs: ["acme-org"],
            githubRepos: ["acme-org/demo-repo"],
            localGitRoots: ["~/demo-dev"],
            localGitMaxDepth: 3,
            localGitExcludeDirs: ["archive_dir", "tools/private-proj"]
        )
        let encoded = try JSONEncoder().encode(custom)
        let rawObj = try XCTUnwrap(try JSONSerialization.jsonObject(with: encoded) as? [String: Any])
        XCTAssertEqual(rawObj["github_repos"] as? [String], ["acme-org/demo-repo"])
        XCTAssertEqual(rawObj["local_git_max_depth"] as? Int, 3)
        XCTAssertEqual(rawObj["local_git_exclude_dirs"] as? [String], ["archive_dir", "tools/private-proj"])
        let decoded = try JSONDecoder().decode(DevChannelConfig.self, from: encoded)
        XCTAssertEqual(decoded.githubRepos, ["acme-org/demo-repo"])
        XCTAssertEqual(decoded.localGitMaxDepth, 3)
        XCTAssertEqual(decoded.localGitExcludeDirs, ["archive_dir", "tools/private-proj"])

        // 3. ConfigStore validation: reject 0 and 9, accept 1 and 8
        for badDepth in [0, 9] {
            var badCfg = MonitorConfig()
            badCfg.channels.dev.localGitMaxDepth = badDepth
            XCTAssertThrowsError(try ConfigStore.validate(badCfg), "Expected depth \(badDepth) rejected") { err in
                guard case .invalidDevConfig = err as? ConfigStoreError else {
                    XCTFail("Expected invalidDevConfig for depth \(badDepth), got \(err)")
                    return
                }
            }
        }
        for okDepth in [1, 8] {
            var okCfg = MonitorConfig()
            okCfg.channels.dev.localGitMaxDepth = okDepth
            XCTAssertNoThrow(try ConfigStore.validate(okCfg), "Expected depth \(okDepth) accepted")
        }
    }

    func testConfigStoreMergeChatNamesPreservesKeysSanitizesAndRejectsCorruptOrSymlink() throws {
        let home = tempDir.appendingPathComponent("merge_chat_names_home", isDirectory: true)
        try FileManager.default.createDirectory(at: home, withIntermediateDirectories: true)
        let store = ConfigStore(assistantHome: home)

        // 1. Missing entities.json -> creates minimal 0600 file with sanitized chat_names
        let rawLong = String(repeating: "A", count: 140)
        let dirtyName = "  Ops\u{200B}\u{202E}\t\nGroup  \u{0007} Alpha  "
        let created = try store.mergeChatNames([
            "120363000000000001@g.us": dirtyName,
            "120363000000000002@g.us": rawLong,
            "120363000000000003@g.us": "\u{200B}\u{0007}   "
        ])
        XCTAssertEqual(created["120363000000000001@g.us"], "Ops Group Alpha")
        XCTAssertEqual(created["120363000000000002@g.us"]?.count, 120)
        XCTAssertNil(created["120363000000000003@g.us"])
        let perms = (try FileManager.default.attributesOfItem(atPath: store.entitiesConfigURL.path)[.posixPermissions] as? NSNumber)?.intValue
        XCTAssertEqual(perms, 0o600)

        // 2. Existing entities.json with contacts, products, other chat_names & unknown keys stays untouched
        let existingJSON = """
        {
          "company": "Acme Corp",
          "products": [{"model": "Model-X", "aliases": ["MX"]}],
          "contacts": [{"name": "Alice", "role": "PM"}],
          "future_field": true,
          "chat_names": {
            "50000000001@chatroom": "Supply Group"
          }
        }
        """
        try Data(existingJSON.utf8).write(to: store.entitiesConfigURL)

        let merged = try store.mergeChatNames([
            "120363000000000001@g.us": "  Ops   Group\nBeta  "
        ])
        XCTAssertEqual(merged["50000000001@chatroom"], "Supply Group")
        XCTAssertEqual(merged["120363000000000001@g.us"], "Ops Group Beta")

        let diskRaw = try Data(contentsOf: store.entitiesConfigURL)
        let diskObj = try XCTUnwrap(try JSONSerialization.jsonObject(with: diskRaw) as? [String: Any])
        XCTAssertEqual(diskObj["company"] as? String, "Acme Corp")
        XCTAssertEqual(diskObj["future_field"] as? Bool, true)
        XCTAssertEqual((diskObj["products"] as? [[String: Any]])?.first?["model"] as? String, "Model-X")
        XCTAssertEqual((diskObj["contacts"] as? [[String: Any]])?.first?["name"] as? String, "Alice")
        let diskChatNames = try XCTUnwrap(diskObj["chat_names"] as? [String: String])
        XCTAssertEqual(diskChatNames["50000000001@chatroom"], "Supply Group")
        XCTAssertEqual(diskChatNames["120363000000000001@g.us"], "Ops Group Beta")

        // 3. No-op merge skips rewriting file
        let oldDate = Date(timeIntervalSince1970: 1_700_000_000)
        try FileManager.default.setAttributes([.modificationDate: oldDate], ofItemAtPath: store.entitiesConfigURL.path)
        _ = try store.mergeChatNames(["120363000000000001@g.us": "Ops Group Beta"])
        let mtimeAfterNoop = try FileManager.default.attributesOfItem(atPath: store.entitiesConfigURL.path)[.modificationDate] as? Date
        XCTAssertEqual(mtimeAfterNoop, oldDate)

        // 4. Reject corrupt JSON, non-object chat_names, and symlink without overwriting
        try Data("{corrupt".utf8).write(to: store.entitiesConfigURL)
        XCTAssertThrowsError(try store.mergeChatNames(["120363000000000009@g.us": "New"]))
        XCTAssertEqual(try String(contentsOf: store.entitiesConfigURL, encoding: .utf8), "{corrupt")

        try Data(#"{"chat_names":["bad"]}"#.utf8).write(to: store.entitiesConfigURL)
        XCTAssertThrowsError(try store.mergeChatNames(["120363000000000009@g.us": "New"]))

        let targetFile = tempDir.appendingPathComponent("outside_entities.json")
        try Data(#"{"chat_names":{}}"#.utf8).write(to: targetFile)
        try FileManager.default.removeItem(at: store.entitiesConfigURL)
        try FileManager.default.createSymbolicLink(at: store.entitiesConfigURL, withDestinationURL: targetFile)
        XCTAssertThrowsError(try store.mergeChatNames(["120363000000000009@g.us": "New"]))
        XCTAssertEqual(try String(contentsOf: targetFile, encoding: .utf8), #"{"chat_names":{}}"#)
    }

    func testVoiceChannelConfigDefaultsModelScannerAndStoreReaderV7AndLegacy() throws {
        // 1. Legacy JSON missing new voice/integrations keys decodes cleanly with expected defaults
        let legacyVoice = try JSONDecoder().decode(VoiceChannelConfig.self, from: Data("{}".utf8))
        XCTAssertEqual(legacyVoice.engine, "sense_voice")
        XCTAssertEqual(legacyVoice.language, "auto")
        XCTAssertTrue(legacyVoice.priorityFeishuMinutes)
        XCTAssertEqual(legacyVoice.senseVoiceModelDir, "$ASSISTANT_HOME/models/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2025-09-09")
        XCTAssertTrue(legacyVoice.diarizationEnabled)
        XCTAssertEqual(legacyVoice.segmentationModelPath, "$ASSISTANT_HOME/models/sherpa-onnx-pyannote-segmentation-3-0/model.int8.onnx")
        XCTAssertEqual(legacyVoice.speakerEmbeddingModelPath, "$ASSISTANT_HOME/models/3dspeaker_speech_campplus_sv_zh_en_16k-common_advanced.onnx")
        XCTAssertEqual(legacyVoice.voiceprintMatchThreshold, 0.62, accuracy: 0.0001)
        XCTAssertEqual(legacyVoice.hotwordReplaceThreshold, 0.85, accuracy: 0.0001)
        XCTAssertEqual(legacyVoice.hotwordHintThreshold, 0.60, accuracy: 0.0001)
        XCTAssertEqual(legacyVoice.hotwordBlacklist, [])
        XCTAssertEqual(legacyVoice.hotwordAliases, [:])

        let legacyIntegrations = try JSONDecoder().decode(IntegrationsConfig.self, from: Data("{}".utf8))
        XCTAssertEqual(legacyIntegrations.sherpaOnnxBinDir, "$ASSISTANT_HOME/sherpa-onnx/bin")

        // Round-trip snake_case check
        var customVoice = legacyVoice
        customVoice.engine = "whisper_cpp"
        customVoice.language = "zh"
        customVoice.priorityFeishuMinutes = false
        customVoice.hotwordBlacklist = ["示例词"]
        customVoice.hotwordAliases = ["Model-X": ["模型X", "MX"]]
        let encVoice = try JSONEncoder().encode(customVoice)
        let rawVoice = try XCTUnwrap(try JSONSerialization.jsonObject(with: encVoice) as? [String: Any])
        XCTAssertEqual(rawVoice["priority_feishu_minutes"] as? Bool, false)
        XCTAssertEqual(rawVoice["hotword_blacklist"] as? [String], ["示例词"])
        XCTAssertEqual((rawVoice["hotword_aliases"] as? [String: [String]])?["Model-X"], ["模型X", "MX"])
        XCTAssertEqual(try JSONDecoder().decode(VoiceChannelConfig.self, from: encVoice), customVoice)

        // 2. LocalVoiceModelScanner discovers valid models and executable sherpa-onnx-offline
        let voiceHome = tempDir.appendingPathComponent("voice_scan_home", isDirectory: true)
        let modelsDir = voiceHome.appendingPathComponent("models", isDirectory: true)
        let validSenseDir = modelsDir.appendingPathComponent("sense-voice-demo-int8", isDirectory: true)
        let invalidSenseDir = modelsDir.appendingPathComponent("sense-voice-incomplete", isDirectory: true)
        let binDir = voiceHome.appendingPathComponent("sherpa-onnx/bin", isDirectory: true)
        try FileManager.default.createDirectory(at: validSenseDir, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: invalidSenseDir, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: binDir, withIntermediateDirectories: true)

        let ggmlFile = modelsDir.appendingPathComponent("ggml-small.bin")
        try Data("ggml".utf8).write(to: ggmlFile)
        try Data("tokens".utf8).write(to: validSenseDir.appendingPathComponent("tokens.txt"))
        try Data("onnx".utf8).write(to: validSenseDir.appendingPathComponent("model.int8.onnx"))
        try Data("tokens".utf8).write(to: invalidSenseDir.appendingPathComponent("tokens.txt"))
        let sherpaBin = binDir.appendingPathComponent("sherpa-onnx-offline")
        try Data("#!/bin/sh\nexit 0\n".utf8).write(to: sherpaBin)
        XCTAssertEqual(chmod(sherpaBin.path, 0o755), 0)

        let inv = LocalVoiceModelScanner.scan(assistantHome: voiceHome)
        XCTAssertEqual(
            inv.ggmlModels.map { URL(fileURLWithPath: $0).resolvingSymlinksInPath().path },
            [ggmlFile.resolvingSymlinksInPath().path]
        )
        XCTAssertEqual(
            inv.senseVoiceDirs.map { URL(fileURLWithPath: $0).resolvingSymlinksInPath().path },
            [validSenseDir.resolvingSymlinksInPath().path]
        )
        XCTAssertTrue(inv.sherpaOfflineOk)

        // 3. StoreReader legacy pre-v7 DB returns empty voiceprints & voiceRecords cleanly
        let legacyHome = tempDir.appendingPathComponent("voice_legacy_db", isDirectory: true)
        try FileManager.default.createDirectory(at: legacyHome, withIntermediateDirectories: true)
        let legacyReader = StoreReader(assistantHome: legacyHome)
        var legacyDb: OpaquePointer?
        XCTAssertEqual(sqlite3_open_v2(legacyReader.databaseURL.path, &legacyDb, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, nil), SQLITE_OK)
        XCTAssertEqual(sqlite3_exec(legacyDb, "CREATE TABLE items (id INTEGER PRIMARY KEY, status TEXT NOT NULL);", nil, nil, nil), SQLITE_OK)
        sqlite3_close(legacyDb)
        let legacySnap = try legacyReader.readDashboardSnapshot()
        XCTAssertTrue(legacySnap.voiceprints.isEmpty)
        XCTAssertTrue(legacySnap.voiceRecords.isEmpty)

        // 4. StoreReader v7 DB decodes voiceprints and voice_records JSON payloads using exact SCHEMA_V7_SQL
        let v7Home = tempDir.appendingPathComponent("voice_v7_db", isDirectory: true)
        try FileManager.default.createDirectory(at: v7Home, withIntermediateDirectories: true)
        let v7Reader = StoreReader(assistantHome: v7Home)
        var v7Db: OpaquePointer?
        XCTAssertEqual(sqlite3_open_v2(v7Reader.databaseURL.path, &v7Db, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, nil), SQLITE_OK)
        defer { if let v7Db { sqlite3_close(v7Db) } }
        let v7SQL = """
        CREATE TABLE IF NOT EXISTS voiceprints (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            display_name TEXT NOT NULL,
            embedding_json TEXT NOT NULL,
            embedding_dim INTEGER NOT NULL DEFAULT 0,
            sample_count INTEGER NOT NULL DEFAULT 1,
            source_record_id INTEGER,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_voiceprints_name ON voiceprints(display_name);
        CREATE TABLE IF NOT EXISTS voice_records (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            audio_sha256 TEXT NOT NULL UNIQUE,
            filename TEXT NOT NULL,
            recorded_date TEXT NOT NULL DEFAULT '',
            duration_sec REAL NOT NULL DEFAULT 0,
            channels INTEGER NOT NULL DEFAULT 1,
            engine TEXT NOT NULL DEFAULT 'sense_voice',
            language TEXT NOT NULL DEFAULT 'auto',
            status TEXT NOT NULL DEFAULT 'ok',
            segments_json TEXT NOT NULL DEFAULT '[]',
            transcript_text TEXT NOT NULL DEFAULT '',
            corrected_terms_json TEXT NOT NULL DEFAULT '[]',
            summary_markdown TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_voice_records_created ON voice_records(created_at);
        INSERT INTO voiceprints (display_name, embedding_json, embedding_dim, sample_count, source_record_id, created_at, updated_at)
        VALUES ('Speaker Demo', '[0.1,0.2]', 2, 3, 1, '2026-12-22T09:00:00+08:00', '2026-12-22T10:00:00+08:00');
        INSERT INTO voice_records (audio_sha256, filename, recorded_date, duration_sec, channels, engine, language, status, segments_json, transcript_text, corrected_terms_json, summary_markdown, created_at, updated_at)
        VALUES (
            'abc123sha',
            'recording-20261222-100000.wav',
            '2026-12-22',
            125.5,
            2,
            'sense_voice',
            'zh',
            'ok',
            '[{"start_sec":12.0,"end_sec":18.0,"speaker_label":"speaker_1","speaker_name":"Renamed Speaker","display_name":"Old Label","text":"Hello world","channel":"L"},{"start_sec":19.0,"end_sec":22.0,"speaker_label":"speaker_2","display_name":"Guest","text":"Hi","channel":"R"}]',
            'corrected transcript body',
            '[{"raw":"modl","corrected":"Model-X","score":0.91,"mode":"replace"},{"raw":"esdk","corrected":"SDK","score":0.66,"mode":"hint"},{"raw":"apii","corrected":"API","score":0.62,"kind":"hint"}]',
            '## Summary\n- Item 1',
            '2026-12-22T10:02:00+08:00',
            '2026-12-22T10:02:00+08:00'
        );
        """
        XCTAssertEqual(sqlite3_exec(v7Db, v7SQL, nil, nil, nil), SQLITE_OK)
        let v7Snap = try v7Reader.readDashboardSnapshot()
        XCTAssertEqual(v7Snap.voiceprints.count, 1)
        XCTAssertEqual(v7Snap.voiceprints[0].displayName, "Speaker Demo")
        XCTAssertEqual(v7Snap.voiceprints[0].sampleCount, 3)
        XCTAssertEqual(v7Snap.voiceRecords.count, 1)
        let listRec = v7Snap.voiceRecords[0]
        XCTAssertEqual(listRec.channels, 2)
        XCTAssertEqual(listRec.speakerCount, 2)
        XCTAssertEqual(listRec.formattedDuration, "02:06")
        XCTAssertTrue(listRec.segments.isEmpty, "List query must omit heavy segments_json blob")
        XCTAssertTrue(listRec.summaryMd.isEmpty, "List query must omit heavy summary_markdown blob")
        XCTAssertTrue(listRec.rawTranscript.isEmpty, "List query must omit heavy transcript_text blob")
        let rec = try XCTUnwrap(try v7Reader.readVoiceRecordDetail(recordId: listRec.id))
        XCTAssertEqual(rec.channels, 2)
        XCTAssertEqual(rec.speakerCount, 2)
        XCTAssertEqual(rec.formattedDuration, "02:06")
        XCTAssertEqual(rec.rawTranscript, "corrected transcript body")
        XCTAssertEqual(rec.correctedTranscript, "corrected transcript body")
        XCTAssertEqual(rec.summaryMd, "## Summary\n- Item 1")
        XCTAssertEqual(rec.segments.first?.formattedTimestamp, "00:12")
        XCTAssertEqual(rec.segments.first?.effectiveSpeakerName, "Renamed Speaker")
        XCTAssertEqual(rec.segments.last?.effectiveSpeakerName, "Guest")
        XCTAssertEqual(rec.correctedTerms.count, 1)
        XCTAssertEqual(rec.correctedTerms.first?.corrected, "Model-X")
        XCTAssertEqual(rec.hintTerms, ["SDK", "API"])
    }

    func testVoiceModelReadinessAndPendingVoiceFilesFiltering() throws {
        // 1. Model readiness sizes and missing flags
        let home = tempDir.appendingPathComponent("voice_readiness_home", isDirectory: true)
        let senseDir = home.appendingPathComponent("models/sense-voice-test", isDirectory: true)
        let binDir = home.appendingPathComponent("sherpa/bin", isDirectory: true)
        try FileManager.default.createDirectory(at: senseDir, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: binDir, withIntermediateDirectories: true)

        try Data(repeating: 0x41, count: 100).write(to: senseDir.appendingPathComponent("tokens.txt"))
        try Data(repeating: 0x42, count: 500).write(to: senseDir.appendingPathComponent("model.int8.onnx"))
        let segURL = home.appendingPathComponent("models/seg.onnx")
        try Data(repeating: 0x43, count: 250).write(to: segURL)
        let binURL = binDir.appendingPathComponent("sherpa-onnx-offline")
        try Data("#!/bin/sh\nexit 0\n".utf8).write(to: binURL)
        XCTAssertEqual(chmod(binURL.path, 0o755), 0)

        var voiceCfg = VoiceChannelConfig()
        voiceCfg.senseVoiceModelDir = "$ASSISTANT_HOME/models/sense-voice-test"
        voiceCfg.segmentationModelPath = "$ASSISTANT_HOME/models/seg.onnx"
        voiceCfg.speakerEmbeddingModelPath = "$ASSISTANT_HOME/models/missing-campplus.onnx"
        voiceCfg.whisperModelPath = "$ASSISTANT_HOME/models/missing-ggml.bin"
        var integrations = IntegrationsConfig()
        integrations.sherpaOnnxBinDir = "$ASSISTANT_HOME/sherpa/bin"

        let readiness = LocalVoiceModelScanner.inspectReadiness(
            assistantHome: home,
            voiceConfig: voiceCfg,
            integrations: integrations
        )
        XCTAssertTrue(readiness.senseVoice.exists)
        XCTAssertEqual(readiness.senseVoice.sizeBytes, 600)
        XCTAssertTrue(readiness.segmentation.exists)
        XCTAssertEqual(readiness.segmentation.sizeBytes, 250)
        XCTAssertFalse(readiness.speakerEmbedding.exists)
        XCTAssertEqual(readiness.speakerEmbedding.formattedSize, "缺失")
        XCTAssertFalse(readiness.whisperGgml.exists)
        XCTAssertTrue(readiness.sherpaBinary.exists)

        // 2. Pending voice files filtering ignores .tmp, hidden, non-audio, and symlinks
        let inbox = home.appendingPathComponent("voice_inbox", isDirectory: true)
        try FileManager.default.createDirectory(at: inbox, withIntermediateDirectories: true)
        let olderWav = inbox.appendingPathComponent("older.wav")
        let newerM4a = inbox.appendingPathComponent("newer.m4a")
        try Data(repeating: 1, count: 100).write(to: olderWav)
        try Data(repeating: 2, count: 200).write(to: newerM4a)
        try FileManager.default.setAttributes([.modificationDate: Date(timeIntervalSince1970: 1_700_000_000)], ofItemAtPath: olderWav.path)
        try FileManager.default.setAttributes([.modificationDate: Date(timeIntervalSince1970: 1_700_000_100)], ofItemAtPath: newerM4a.path)
        try Data("tmp".utf8).write(to: inbox.appendingPathComponent(".recording.tmp"))
        try Data("tmp".utf8).write(to: inbox.appendingPathComponent("partial.wav.tmp"))
        try Data("txt".utf8).write(to: inbox.appendingPathComponent("notes.txt"))
        try FileManager.default.createSymbolicLink(at: inbox.appendingPathComponent("link.wav"), withDestinationURL: olderWav)

        let pending = LocalVoiceModelScanner.listPendingAudioFiles(
            in: inbox,
            allowedExtensions: ["wav", "m4a", "mp3"]
        )
        XCTAssertEqual(pending.map(\.filename), ["newer.m4a", "older.wav"])
        XCTAssertEqual(pending.map(\.sizeBytes), [200, 100])
    }

    func testBatch1ConfigStoreMapDeletionVoiceValidationAndRollbackSnapshot() throws {
        let storeHome = tempDir.appendingPathComponent("batch1_store_home", isDirectory: true)
        let store = ConfigStore(assistantHome: storeHome)

        // 1. Deleted keys in hotword_aliases and persona.audience_overrides must not resurrect on save
        var cfg = MonitorConfig()
        cfg.channels.voice.hotwordAliases = ["Model-A": ["模A"], "Model-B": ["模B"]]
        cfg.persona.audienceOverrides = ["chat_1": "internal_team", "chat_2": "supplier"]
        try store.saveMonitorConfig(cfg)

        cfg.channels.voice.hotwordAliases.removeValue(forKey: "Model-A")
        cfg.persona.audienceOverrides.removeValue(forKey: "chat_1")
        try store.saveMonitorConfig(cfg)

        let reloaded = try store.loadMonitorConfig()
        XCTAssertEqual(reloaded.channels.voice.hotwordAliases, ["Model-B": ["模B"]])
        XCTAssertEqual(reloaded.persona.audienceOverrides, ["chat_2": "supplier"])

        // 2. Voice config validation matches Rust core/src/config.rs bounds
        var badEngine = reloaded
        badEngine.channels.voice.engine = "whisper"
        XCTAssertThrowsError(try ConfigStore.validate(badEngine))

        var badLang = reloaded
        badLang.channels.voice.language = "fr"
        XCTAssertThrowsError(try ConfigStore.validate(badLang))

        var badVp = reloaded
        badVp.channels.voice.voiceprintMatchThreshold = 0.25
        XCTAssertThrowsError(try ConfigStore.validate(badVp))

        var badRep = reloaded
        badRep.channels.voice.hotwordReplaceThreshold = 0.55
        XCTAssertThrowsError(try ConfigStore.validate(badRep))

        var badHint = reloaded
        badHint.channels.voice.hotwordHintThreshold = 0.35
        XCTAssertThrowsError(try ConfigStore.validate(badHint))

        var inverted = reloaded
        inverted.channels.voice.hotwordReplaceThreshold = 0.70
        inverted.channels.voice.hotwordHintThreshold = 0.75
        XCTAssertThrowsError(try ConfigStore.validate(inverted))

        var nanVal = reloaded
        nanVal.channels.voice.voiceprintMatchThreshold = .nan
        XCTAssertThrowsError(try ConfigStore.validate(nanVal))

        // 3. rollbackSnapshot captures current live config before overwriting
        let snapsBefore = store.listConfigSnapshots()
        let targetSnap = try XCTUnwrap(snapsBefore.last)
        var modified = reloaded
        modified.global.floodThresholdMsgs = 77
        try store.saveMonitorConfig(modified)
        let preRollbackCount = store.listConfigSnapshots().count

        _ = try store.rollbackSnapshot(targetSnap.filename)
        let postRollbackSnaps = store.listConfigSnapshots()
        XCTAssertGreaterThanOrEqual(postRollbackSnaps.count, preRollbackCount)
        let hasPreRollback77 = postRollbackSnaps.contains { snap in
            let snapURL = store.configSnapshotsDirURL.appendingPathComponent(snap.filename)
            guard let data = try? Data(contentsOf: snapURL),
                  let decoded = try? JSONDecoder().decode(MonitorConfig.self, from: data) else {
                return false
            }
            return decoded.global.floodThresholdMsgs == 77
        }
        XCTAssertTrue(hasPreRollback77, "rollbackSnapshot should snapshot current config before overwriting")
    }

    func testOptionCRedactForClipboardReadVoiceRunsAndVoiceSegmentIds() throws {
        // 1. redactForClipboard masks phone, ID card, tax ID, bank account, OTP/JSON code, and Bearer token
        let fakeToken = ["tok", "abcdefghijklmnop123456"].joined(separator: "-")
        let base64Token = ["abc+/=1234567890", "ABCD=="].joined()
        let raw = "Tel 13800138000 Alt 138-0013-8000 ID 11010119900101123X Tax 91310000123456789A Acct 6222 0212 3456 7890 123 {\"otp\":\"482910\",\"code\":\"998877\"} \"验证码\":\"123456\" Bearer \(fakeToken) Bearer \(base64Token) \"status_code\": 200 错误码 404"
        let redacted = RuntimeDisplayFormatter.redactForClipboard(raw)
        XCTAssertFalse(redacted.contains("13800138000"))
        XCTAssertFalse(redacted.contains("138-0013-8000"))
        XCTAssertFalse(redacted.contains("11010119900101123X"))
        XCTAssertFalse(redacted.contains("91310000123456789A"))
        XCTAssertFalse(redacted.contains("6222 0212 3456 7890 123"))
        XCTAssertFalse(redacted.contains("482910"))
        XCTAssertFalse(redacted.contains("998877"))
        XCTAssertFalse(redacted.contains("123456"))
        XCTAssertFalse(redacted.contains(fakeToken))
        XCTAssertFalse(redacted.contains(base64Token))
        XCTAssertTrue(redacted.contains("[PHONE]"))
        XCTAssertTrue(redacted.contains("[ID_CARD]"))
        XCTAssertTrue(redacted.contains("[TAX_ID]"))
        XCTAssertTrue(redacted.contains("[BANK_ACCT]"))
        XCTAssertTrue(redacted.contains("{\"otp\":\"[OTP]\",\"code\":\"[OTP]\"}"))
        XCTAssertTrue(redacted.contains("\"验证码\":\"[OTP]\""))
        XCTAssertTrue(redacted.contains("[TOKEN]"))
        XCTAssertTrue(redacted.contains("\"status_code\": 200"))
        XCTAssertTrue(redacted.contains("错误码 404"))

        // 2. readVoiceRuns returns unfiltered pipeline_voice runs + duplicate VoiceSegment timestamps get unique IDs
        let home = tempDir.appendingPathComponent("optionc_runs_home", isDirectory: true)
        try FileManager.default.createDirectory(at: home, withIntermediateDirectories: true)
        let reader = StoreReader(assistantHome: home)
        var db: OpaquePointer?
        XCTAssertEqual(sqlite3_open_v2(reader.databaseURL.path, &db, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, nil), SQLITE_OK)
        defer { if let db { sqlite3_close(db) } }
        let sql = """
        CREATE TABLE runs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            task_id TEXT NOT NULL,
            started_at TEXT NOT NULL DEFAULT '',
            finished_at TEXT NOT NULL DEFAULT '',
            duration_ms INTEGER NOT NULL DEFAULT 0,
            exit_code INTEGER NOT NULL DEFAULT 0,
            status TEXT NOT NULL DEFAULT 'ok',
            coverage_range TEXT NOT NULL DEFAULT '',
            fetched_count INTEGER NOT NULL DEFAULT 0,
            inserted_count INTEGER NOT NULL DEFAULT 0,
            skipped_count INTEGER NOT NULL DEFAULT 0,
            redacted_count INTEGER NOT NULL DEFAULT 0,
            llm_calls INTEGER NOT NULL DEFAULT 0,
            est_tokens INTEGER NOT NULL DEFAULT 0,
            error_summary TEXT NOT NULL DEFAULT ''
        );
        INSERT INTO runs (task_id, status) VALUES ('collect_feishu', 'ok'), ('pipeline_voice', 'ok'), ('pipeline_voice', 'fail');
        CREATE TABLE voice_records (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            audio_sha256 TEXT NOT NULL UNIQUE,
            filename TEXT NOT NULL,
            recorded_date TEXT NOT NULL DEFAULT '',
            duration_sec REAL NOT NULL DEFAULT 0,
            channels INTEGER NOT NULL DEFAULT 1,
            engine TEXT NOT NULL DEFAULT 'sense_voice',
            language TEXT NOT NULL DEFAULT 'auto',
            status TEXT NOT NULL DEFAULT 'ok',
            segments_json TEXT NOT NULL DEFAULT '[]',
            transcript_text TEXT NOT NULL DEFAULT '',
            corrected_terms_json TEXT NOT NULL DEFAULT '[]',
            summary_markdown TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        INSERT INTO voice_records (audio_sha256, filename, segments_json, created_at, updated_at)
        VALUES (
            'dupsegsha',
            'dup.wav',
            '[{"start_sec":1.0,"end_sec":2.0,"speaker_label":"speaker_1","text":"A","channel":"L"},{"start_sec":1.0,"end_sec":2.0,"speaker_label":"speaker_1","text":"B","channel":"L"}]',
            '2026-12-22T10:00:00+08:00',
            '2026-12-22T10:00:00+08:00'
        );
        """
        XCTAssertEqual(sqlite3_exec(db, sql, nil, nil, nil), SQLITE_OK)
        let voiceRuns = try reader.readVoiceRuns(limit: 30)
        XCTAssertEqual(voiceRuns.count, 2)
        XCTAssertTrue(voiceRuns.allSatisfy { $0.taskId == "pipeline_voice" })

        let snap = try reader.readDashboardSnapshot()
        XCTAssertEqual(snap.recentVoiceRuns.count, 2, "Snapshot should populate recentVoiceRuns on single connection")
        let firstRec = try XCTUnwrap(snap.voiceRecords.first)
        XCTAssertTrue(firstRec.segments.isEmpty)
        let detail = try XCTUnwrap(try reader.readVoiceRecordDetail(recordId: firstRec.id))
        let segs = detail.segments
        XCTAssertEqual(segs.count, 2)
        XCTAssertNotEqual(segs[0].id, segs[1].id)
    }

    func testFourRoleAuditValidationRedactionAndRemoteFailClosed() async throws {
        // 1. Extended ConfigStore.validate() constraints aligned with Rust
        var badCap = MonitorConfig()
        badCap.llm.dailyCallCap = 500
        badCap.llm.monthlyCallCap = 100
        XCTAssertThrowsError(try ConfigStore.validate(badCap))

        var badBytes = MonitorConfig()
        badBytes.llm.maxResponseBytes = 512
        XCTAssertThrowsError(try ConfigStore.validate(badBytes))
        badBytes.llm.maxResponseBytes = 0
        XCTAssertNoThrow(try ConfigStore.validate(badBytes))

        var badSeg = MonitorConfig()
        badSeg.channels.voice.segmentThresholdSec = 30
        XCTAssertThrowsError(try ConfigStore.validate(badSeg))

        var badShortSec = MonitorConfig()
        badShortSec.channels.voice.shortThresholdSec = 2
        XCTAssertThrowsError(try ConfigStore.validate(badShortSec))

        var badShortChars = MonitorConfig()
        badShortChars.channels.voice.shortThresholdChars = 0
        XCTAssertThrowsError(try ConfigStore.validate(badShortChars))

        XCTAssertFalse(ConfigStore.isValidInvoiceRootDir("$HOME/Library/Application Support/demo"))
        XCTAssertFalse(ConfigStore.isValidInvoiceRootDir("$ASSISTANT_HOME/../outside"))

        // 2. Extended redactForClipboard rules (API keys/credentials/URLs/E.164/landline) while preserving status_code & 错误码
        let fakeSk = ["s", "k-", "1234567890abcdef1234"].joined()
        let fakeGhp = ["ghp", "_", "ABCDEFGH1234567890abcdefgh"].joined()
        let fakeXox = ["xoxb", "-", "1234567890-abcdef123456"].joined()
        let fakeAkia = ["AK", "IA", "1234567890ABCDEF"].joined()
        let fakeE164 = ["+1415", "5552671"].joined()
        let raw = "Basic dXNlcjpwYXNzMTIzNDU= \(fakeSk) \(fakeGhp) \(fakeXox) \(fakeAkia) api_key=mysecretvalue12 nonsecret: something https://user:pass@example.com/api?token=abc999&x=1 \(fakeE164) 021-12345678 \"status_code\": 200 错误码 404"
        let redacted = RuntimeDisplayFormatter.redactForClipboard(raw)
        XCTAssertFalse(redacted.contains("dXNlcjpwYXNzMTIzNDU="))
        XCTAssertFalse(redacted.contains(fakeSk))
        XCTAssertFalse(redacted.contains(fakeGhp))
        XCTAssertFalse(redacted.contains(fakeXox))
        XCTAssertFalse(redacted.contains(fakeAkia))
        XCTAssertFalse(redacted.contains("mysecretvalue12"))
        XCTAssertTrue(redacted.contains("nonsecret: something"))
        XCTAssertFalse(redacted.contains("user:pass"))
        XCTAssertFalse(redacted.contains("abc999"))
        XCTAssertFalse(redacted.contains(fakeE164))
        XCTAssertFalse(redacted.contains("021-12345678"))
        XCTAssertTrue(redacted.contains("\"status_code\": 200"))
        XCTAssertTrue(redacted.contains("错误码 404"))

        // 3. Remote ConfigStore.testLlmConnectivity fails closed when assistant-core binary is unavailable
        let emptyHome = tempDir.appendingPathComponent("no_core_home", isDirectory: true)
        try FileManager.default.createDirectory(at: emptyHome, withIntermediateDirectories: true)
        let missingRunner = CLIRunner(assistantHome: emptyHome, binaryPath: emptyHome.appendingPathComponent("nonexistent-core").path)
        do {
            _ = try await ConfigStore.testLlmConnectivity(
                baseUrl: "https://api.example.com/v1",
                apiKey: nil,
                allowInsecureLocalTest: false,
                timeoutSec: 3,
                model: "gpt-4o-mini",
                cliRunner: missingRunner
            )
            XCTFail("Remote connectivity test must fail closed without assistant-core")
        } catch {
            // Expected fail-closed error
        }

        // 4. Sargable half-open ISO range queries in StoreReader.queryLlmCallTotals
        let rangeHome = tempDir.appendingPathComponent("sargable_range_home", isDirectory: true)
        try FileManager.default.createDirectory(at: rangeHome, withIntermediateDirectories: true)
        let rangeReader = StoreReader(assistantHome: rangeHome)
        var rdb: OpaquePointer?
        XCTAssertEqual(sqlite3_open_v2(rangeReader.databaseURL.path, &rdb, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, nil), SQLITE_OK)
        defer { if let rdb { sqlite3_close(rdb) } }
        let rangeSQL = """
        CREATE TABLE runs (id INTEGER PRIMARY KEY AUTOINCREMENT, task_id TEXT NOT NULL, started_at TEXT NOT NULL, llm_calls INTEGER NOT NULL DEFAULT 0, est_tokens INTEGER NOT NULL DEFAULT 0);
        INSERT INTO runs (task_id, started_at, llm_calls, est_tokens) VALUES
            ('collect_feishu', '2026-12-22T09:00:00+08:00', 2, 100),
            ('collect_feishu', '2026-12-21T23:59:59+08:00', 5, 500),
            ('collect_feishu', '2026-11-30T23:59:59+08:00', 9, 900);
        CREATE TABLE llm_call_ledger (id INTEGER PRIMARY KEY AUTOINCREMENT, called_at TEXT NOT NULL);
        INSERT INTO llm_call_ledger (called_at) VALUES ('2026-12-22T10:00:00+08:00'), ('2026-12-05T10:00:00+08:00'), ('2026-11-15T10:00:00+08:00');
        """
        XCTAssertEqual(sqlite3_exec(rdb, rangeSQL, nil, nil, nil), SQLITE_OK)
        let rangeSnap = try rangeReader.readDashboardSnapshot(todayPrefix: "2026-12-22", monthPrefix: "2026-12")
        XCTAssertEqual(rangeSnap.todayLlmCalls, 2)
        XCTAssertEqual(rangeSnap.monthLlmCalls, 7)
        XCTAssertEqual(rangeSnap.todayLlmTokens, 100)

        // 5. Non-array JSON string in segments_json must not fail list query; searchVoiceRecordIds matches heavy columns with LIKE escaping
        let jsonGuardHome = tempDir.appendingPathComponent("voice_json_guard_home", isDirectory: true)
        try FileManager.default.createDirectory(at: jsonGuardHome, withIntermediateDirectories: true)
        let jsonGuardReader = StoreReader(assistantHome: jsonGuardHome)
        var jdb: OpaquePointer?
        XCTAssertEqual(sqlite3_open_v2(jsonGuardReader.databaseURL.path, &jdb, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, nil), SQLITE_OK)
        defer { if let jdb { sqlite3_close(jdb) } }
        let jsonGuardSQL = """
        CREATE TABLE voice_records (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            audio_sha256 TEXT NOT NULL UNIQUE,
            filename TEXT NOT NULL,
            recorded_date TEXT NOT NULL DEFAULT '',
            duration_sec REAL NOT NULL DEFAULT 0,
            channels INTEGER NOT NULL DEFAULT 1,
            engine TEXT NOT NULL DEFAULT 'sense_voice',
            language TEXT NOT NULL DEFAULT 'auto',
            status TEXT NOT NULL DEFAULT 'ok',
            segments_json TEXT NOT NULL DEFAULT '[]',
            transcript_text TEXT NOT NULL DEFAULT '',
            corrected_terms_json TEXT NOT NULL DEFAULT '[]',
            summary_markdown TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        INSERT INTO voice_records (audio_sha256, filename, segments_json, transcript_text, summary_markdown, created_at, updated_at)
        VALUES
            ('s1', 'nonarray.wav', '"abc"', '100% alpha_beta target', 'summary one', '2026-12-22T10:00:00+08:00', '2026-12-22T10:00:00+08:00'),
            ('s2', 'other.wav', '[]', '1000 alphaXbeta noise', 'summary two', '2026-12-22T11:00:00+08:00', '2026-12-22T11:00:00+08:00');
        """
        XCTAssertEqual(sqlite3_exec(jdb, jsonGuardSQL, nil, nil, nil), SQLITE_OK)
        let jSnap = try jsonGuardReader.readDashboardSnapshot()
        XCTAssertEqual(jSnap.voiceRecords.count, 2)
        let nonArrayRec = try XCTUnwrap(jSnap.voiceRecords.first { $0.filename == "nonarray.wav" })
        XCTAssertEqual(nonArrayRec.speakerCount, 0)
        let matched = try jsonGuardReader.searchVoiceRecordIds(query: "100% alpha_beta")
        XCTAssertEqual(matched, [nonArrayRec.id])
    }

    // MARK: - Loopback TCP Helper

    private func bindLoopbackTCPServer() throws -> (Int32, UInt16) {
        let fd = Darwin.socket(AF_INET, SOCK_STREAM, 0)
        XCTAssertGreaterThanOrEqual(fd, 0)
        var reuse: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &reuse, socklen_t(MemoryLayout<Int32>.size))

        var addr = sockaddr_in()
        addr.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        addr.sin_family = sa_family_t(AF_INET)
        addr.sin_port = 0
        addr.sin_addr = in_addr(s_addr: inet_addr("127.0.0.1"))

        let bindRc = withUnsafePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                Darwin.bind(fd, sockPtr, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
        XCTAssertEqual(bindRc, 0)
        XCTAssertEqual(Darwin.listen(fd, 4), 0)

        var bound = sockaddr_in()
        var len = socklen_t(MemoryLayout<sockaddr_in>.size)
        let nameRc = withUnsafeMutablePointer(to: &bound) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                Darwin.getsockname(fd, sockPtr, &len)
            }
        }
        XCTAssertEqual(nameRc, 0)
        return (fd, UInt16(bigEndian: bound.sin_port))
    }

    func testTokenCountFormattingScalesAcrossUnitsAndCarryOver() {
        XCTAssertEqual(RuntimeDisplayFormatter.compactTokenCount(-5), "0")
        XCTAssertEqual(RuntimeDisplayFormatter.compactTokenCount(0), "0")
        XCTAssertEqual(RuntimeDisplayFormatter.compactTokenCount(850), "850")
        XCTAssertEqual(RuntimeDisplayFormatter.compactTokenCount(9_999), "9999")
        XCTAssertEqual(RuntimeDisplayFormatter.compactTokenCount(10_000), "1万")
        XCTAssertEqual(RuntimeDisplayFormatter.compactTokenCount(275_033), "27.5万")
        XCTAssertEqual(RuntimeDisplayFormatter.compactTokenCount(9_999_950), "1000万")
        XCTAssertEqual(RuntimeDisplayFormatter.compactTokenCount(12_500_000), "1250万")
        XCTAssertEqual(RuntimeDisplayFormatter.compactTokenCount(99_995_000), "1亿")
        XCTAssertEqual(RuntimeDisplayFormatter.compactTokenCount(100_000_000), "1亿")
        XCTAssertEqual(RuntimeDisplayFormatter.compactTokenCount(360_000_000), "3.6亿")
        XCTAssertEqual(RuntimeDisplayFormatter.compactTokenCount(1_234_567_890), "12.35亿")
        XCTAssertEqual(RuntimeDisplayFormatter.compactTokenCount(10_500_000_000), "105亿")

        XCTAssertEqual(RuntimeDisplayFormatter.humanTokenCount(850), "约 850 Token")
        XCTAssertEqual(RuntimeDisplayFormatter.humanTokenCount(275_033), "约 27.5 万 Token")
        XCTAssertEqual(RuntimeDisplayFormatter.humanTokenCount(99_995_000), "约 1 亿 Token")
        XCTAssertEqual(RuntimeDisplayFormatter.humanTokenCount(360_000_000), "约 3.6 亿 Token")
    }

    func testStoreReaderSumsTodayLlmTokensOnlyForCurrentDay() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("wb-today-tokens-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let dbURL = dir.appendingPathComponent("assistant.db")
        let reader = StoreReader(assistantHome: dir)
        var db: OpaquePointer?
        XCTAssertEqual(sqlite3_open(dbURL.path, &db), SQLITE_OK)
        defer { sqlite3_close(db) }
        let ddl = """
        CREATE TABLE runs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            task_id TEXT NOT NULL,
            started_at TEXT NOT NULL,
            finished_at TEXT NOT NULL,
            duration_ms INTEGER NOT NULL DEFAULT 0,
            exit_code INTEGER NOT NULL DEFAULT 0,
            status TEXT NOT NULL DEFAULT 'ok',
            coverage_range TEXT NOT NULL DEFAULT '',
            fetched_count INTEGER NOT NULL DEFAULT 0,
            inserted_count INTEGER NOT NULL DEFAULT 0,
            skipped_count INTEGER NOT NULL DEFAULT 0,
            redacted_count INTEGER NOT NULL DEFAULT 0,
            llm_calls INTEGER NOT NULL DEFAULT 0,
            est_tokens INTEGER NOT NULL DEFAULT 0,
            error_summary TEXT NOT NULL DEFAULT ''
        );
        INSERT INTO runs (task_id, started_at, finished_at, llm_calls, est_tokens) VALUES
            ('job_digest_and_health', '2026-12-21T09:00:00+08:00', '2026-12-21T09:01:00+08:00', 5, 100000),
            ('job_digest_and_health', '2026-12-22T09:00:00+08:00', '2026-12-22T09:02:00+08:00', 11, 166837),
            ('job_digest_and_health', '2026-12-22T18:00:00+08:00', '2026-12-22T18:01:00+08:00', 2, 27147);
        """
        XCTAssertEqual(sqlite3_exec(db, ddl, nil, nil, nil), SQLITE_OK)

        let snap = try reader.readDashboardSnapshot(todayPrefix: "2026-12-22", monthPrefix: "2026-12")
        XCTAssertEqual(snap.todayLlmCalls, 13)
        XCTAssertEqual(snap.todayLlmTokens, 193_984)
    }

    func testHumanizeSampleAndErrorCoverAllBackendTemplates() {
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeSample("hourly P0 radar triaged 5 candidate events (0 P0 alerts)"),
            "紧急雷达已筛查 5 条候选消息（无 P0 告警）"
        )
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeSample("persona weekly synthesis: 2 rule(s) upserted, 1 confirm card(s) sent"),
            "AI 分身周度提炼：更新 2 条规则，推送 1 张确认卡"
        )
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeError("lark_event_connected is false in live non-paused mode"),
            "飞书实时事件监听未连接（正式运行中）"
        )
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeError("daemon is paused"),
            "后台常驻服务已处于暂停状态"
        )
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeError("Low disk space: 3.5 GB free"),
            "磁盘空间不足（仅剩 3.5 GB）"
        )
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeError("recurring issue #12 not found"),
            "未找到对应的复发问题（#12）"
        )
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeSample("max_pk=2869, 1 messages inserted"),
            "新采集 1 条 WhatsApp 消息"
        )
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeSample("max_pk=2869, 0 messages inserted"),
            "暂无新增 WhatsApp 消息"
        )
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeSample("max_pk=3000, 12 messages inserted (2 pages, more pending)"),
            "已拉取 2 页，新采集 12 条 WhatsApp 消息（仍有待同步）"
        )
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeSample("hourly P0 radar triaged 5 candidate events (0 P0 alerts)"),
            "紧急雷达已筛查 5 条候选消息（无 P0 告警）"
        )
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeSample("hourly P0 radar triaged 8 candidate events (2 P0 alerts); persona pairing: 5 episode(s), 1 auto-closed; sent 2 persona reply draft card(s)"),
            "紧急雷达已筛查 8 条候选消息，触发 2 条 P0 告警；AI 分身学习：配对 5 条样本，自动闭环 1 条待办；已推送 2 张 AI 回复草稿卡"
        )
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeSample("hourly health check complete (1 warnings); daily digest already sent for 2026-12-22"),
            "每小时健康自检完成（1 项告警）；2026-12-22 晨报已发送"
        )
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeSample("retention: pruned 10 event(s), 2 backup(s), 3 log(s)"),
            "日常清理：事件 10 条、备份 2 份、日志 3 份"
        )
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeError(
                "chat oc_test123: subprocess error: lark-cli failed (exit=1, timed_out=false): Something went wrong. Please contact support",
                chatNames: ["oc_test123": "测试产品群"]
            ),
            "群「测试产品群」拉取失败（飞书接口临时异常）"
        )
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeError("task timed out after 180s"),
            "本轮巡检超时（超过 180 秒）"
        )
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeError("LLM error: LLM request failed: error sending request"),
            "大模型网关请求失败（请检查本机网关是否在线）"
        )
        // Adversarial counterexamples: structured coverage lines containing trigger words or "; " must stay intact.
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeSample("已巡检研发与 Git；新增：org/digest-webhook(1)"),
            "已巡检研发与 Git；新增：org/digest-webhook(1)"
        )
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeSample("巡检范围：whitelist-group; digest-ok"),
            "巡检范围：whitelist-group; digest-ok"
        )
        // Multiline stderr, semicolon-joined errors, and timed out after retry.
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeError("chat oc_test123: subprocess error: lark-cli failed (exit=1, timed_out=false): Something went wrong\nline2; repo org/demo gh api /x timed out after retry", chatNames: ["oc_test123": "测试群"]),
            "群「测试群」拉取失败（飞书接口临时异常）；仓库 org/demo 拉取超时"
        )
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeError("task already running (flock busy)"),
            "该任务正在运行中，请稍后再试"
        )
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeError("chat oc_test123: subprocess error: lark-cli failed (exit=-1, timed_out=true): {", chatNames: ["oc_test123": "测试群"]),
            "群「测试群」调用 lark-cli 超时"
        )
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeSample("hourly P0 radar partial (4 candidate events, llm_err=LLM request failed: timeout; retry skipped)"),
            "紧急雷达筛查部分失败（候选 4 条：大模型网关请求失败（请检查本机网关是否在线））"
        )
        XCTAssertEqual(
            RuntimeDisplayFormatter.humanizeSample("weekly review written to weekly/2026-W52-degraded-note.md"),
            "已生成周报 2026-W52-degraded-note.md"
        )
    }

    func testItemRecordIsPotentiallyMineMatchesAliasesAndMentions() {
        func makeItem(owner: String, title: String = "常规跟进", summary: String = "") -> ItemRecord {
            ItemRecord(id: 1, title: title, summary: summary, owner: owner)
        }
        let aliases = ["Alex", "小王"]
        XCTAssertFalse(makeItem(owner: "Amy/产品部").isPotentiallyMine(selfAliases: aliases))
        XCTAssertFalse(makeItem(owner: "Sam").isPotentiallyMine(selfAliases: aliases))
        XCTAssertFalse(makeItem(owner: "Bob/Lee").isPotentiallyMine(selfAliases: aliases))
        XCTAssertTrue(makeItem(owner: "Alex/Amy").isPotentiallyMine(selfAliases: aliases))
        XCTAssertTrue(makeItem(owner: "小王").isPotentiallyMine(selfAliases: aliases))
        XCTAssertTrue(makeItem(owner: "我").isPotentiallyMine(selfAliases: aliases))
        XCTAssertTrue(makeItem(owner: "").isPotentiallyMine(selfAliases: aliases))
        XCTAssertTrue(makeItem(owner: "待定").isPotentiallyMine(selfAliases: aliases))
        XCTAssertTrue(makeItem(owner: "Amy", title: "请 @Alex 拍板确认").isPotentiallyMine(selfAliases: aliases))
    }

    func testMyOpenItemsExcludesOthersUrgentItemsAndKeepsMineSorted() {
        let now = Date(timeIntervalSince1970: 1_800_000_000)
        let futureSnooze = ISO8601DateFormatter().string(from: now.addingTimeInterval(3600))
        let aliases = ["Alex", "小王"]
        let items: [ItemRecord] = [
            ItemRecord(id: 1, priority: "P0", title: "别人P0", status: "open", owner: "Amy/PeerB"),
            ItemRecord(id: 2, priority: "P1", title: "别人P1", status: "open", owner: "Bob"),
            ItemRecord(id: 3, priority: "P1", title: "我的暂缓P1", status: "open", owner: "Alex", snoozedUntil: futureSnooze),
            ItemRecord(id: 4, priority: "P0", title: "我的已完成P0", status: "done", owner: "Alex"),
            ItemRecord(id: 5, priority: "P1", title: "我的P1", status: "open", owner: "Amy/小王"),
            ItemRecord(id: 6, priority: "P2", title: "我的P2", status: "open", owner: "Alex"),
        ]

        let myP0 = ItemRecord.myOpenItems(from: items, selfAliases: aliases, priorities: ["P0"], at: now)
        XCTAssertTrue(myP0.isEmpty, "Others' P0 and done P0 must not count as my urgent P0 items")

        let myUrgent = ItemRecord.myOpenItems(from: items, selfAliases: aliases, priorities: ["P0", "P1"], at: now)
        XCTAssertEqual(myUrgent.map(\.id), [5, 3], "Only my open P0/P1 items should appear, with snoozed deprioritized")

        let myAll = ItemRecord.myOpenItems(from: items, selfAliases: aliases, at: now)
        XCTAssertEqual(myAll.map(\.id), [5, 3, 6])
    }

    func testPionAssistantCoreRealBinaryEndToEnd() async throws {
        guard let binPath = ProcessInfo.processInfo.environment["ASSISTANT_CORE_BIN"],
              !binPath.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
              FileManager.default.isExecutableFile(atPath: binPath) else {
            throw XCTSkip("Set ASSISTANT_CORE_BIN to a built Pion assistant-core binary to run real-binary integration")
        }

        let homeDir = URL(fileURLWithPath: "/tmp/wb-pe-\(getpid())-\(UInt32.random(in: 1000...999999))", isDirectory: true)
        try FileManager.default.createDirectory(at: homeDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: homeDir) }
        let cli = CLIRunner(assistantHome: homeDir, binaryPath: binPath)

        // 1. Verify we are strictly testing the Pion binary (R27: never silently fall back to Rust).
        let ver = try await cli.run(arguments: ["--version"], timeoutSec: 10)
        XCTAssertEqual(ver.exitCode, 0)
        XCTAssertTrue(ver.stdout.lowercased().contains("pion"), "Expected Pion assistant-core binary, got: \(ver.stdout)")

        // 2. Initialize via `init --demo` and verify ConfigStore + StoreReader decode cleanly.
        let initRes = try await cli.run(arguments: ["init", "--demo"], timeoutSec: 15)
        XCTAssertEqual(initRes.exitCode, 0, "init --demo failed: \(initRes.stderr)")

        let cfgStore = ConfigStore(assistantHome: homeDir)
        let cfg = try cfgStore.loadMonitorConfig()
        XCTAssertTrue(cfg.global.redactOutbound)

        let reader = StoreReader(assistantHome: homeDir)
        let health = try reader.readHealth()
        XCTAssertNotNil(health)
        let dash = try reader.readDashboardSnapshot(runLimit: 10, notificationLimit: 10)
        XCTAssertEqual(dash.items.count, 0)

        // 3. Verify CLIRunner.redactTest and advanceFromNow against real Pion CLI.
        let red = try await cli.redactTest(text: "联系 13800138000，验证码 482910")
        XCTAssertFalse(red.redacted.contains("13800138000"))
        XCTAssertFalse(red.redacted.contains("482910"))
        XCTAssertGreaterThanOrEqual(red.totalReplacements, 2)

        let adv = try await cli.advanceFromNow(taskId: "collect_whatsapp")
        XCTAssertEqual(adv.exitCode, 0)

        // 4. Verify SSRF fail-closed via real `llm-test` (loopback rejected without --allow-insecure-local-test).
        let ssrf = try await cli.run(
            arguments: ["llm-test", "--base-url", "http://127.0.0.1:9999/v1", "--model", "m", "--json"],
            timeoutSec: 10
        )
        XCTAssertNotEqual(ssrf.exitCode, 0, "llm-test must reject loopback without --allow-insecure-local-test")

        // 5. Launch real Pion daemon, talk via Swift IPCClient, verify DB mutations via StoreReader, then SIGTERM.
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: binPath)
        proc.arguments = ["--home", homeDir.path, "--dry-run", "daemon"]
        var env = ProcessInfo.processInfo.environment
        env["ASSISTANT_HOME"] = homeDir.path
        proc.environment = env
        proc.standardOutput = FileHandle.nullDevice
        proc.standardError = FileHandle.nullDevice
        try proc.run()
        defer {
            if proc.isRunning {
                proc.terminate()
                proc.waitUntilExit()
            }
        }

        let sockPath = homeDir.appendingPathComponent("run/ipc.sock", isDirectory: false).path
        var sockReady = false
        for _ in 0..<50 {
            if FileManager.default.fileExists(atPath: sockPath) {
                sockReady = true
                break
            }
            try await Task.sleep(nanoseconds: 100_000_000)
        }
        XCTAssertTrue(sockReady, "Pion daemon did not create run/ipc.sock within 5s")

        let ipc = IPCClient(assistantHome: homeDir, timeoutSeconds: 5)
        let stResp = try ipc.send(cmd: "status")
        XCTAssertTrue(stResp.ok, "IPC status failed: \(stResp.error ?? "")")

        let pauseResp = try ipc.send(cmd: "pause")
        XCTAssertTrue(pauseResp.ok, "IPC pause failed: \(pauseResp.error ?? "")")
        let resumeResp = try ipc.send(cmd: "resume")
        XCTAssertTrue(resumeResp.ok, "IPC resume failed: \(resumeResp.error ?? "")")

        let ruleResp = try ipc.upsertPersonaRule(
            audienceBucket: "internal_team",
            category: "style",
            ruleText: "结论先行，简明扼要",
            status: "confirmed",
            sourceNote: "swift-e2e"
        )
        XCTAssertTrue(ruleResp.ok, "IPC persona_rule_upsert failed: \(ruleResp.error ?? "")")

        let rules = try reader.readPersonaRules(limit: 20)
        XCTAssertTrue(rules.contains(where: { $0.ruleText == "结论先行，简明扼要" && $0.status == "confirmed" }))

        let unknownResp = try ipc.send(cmd: "nonexistent_cmd_xyz")
        XCTAssertFalse(unknownResp.ok)
        XCTAssertTrue((unknownResp.error ?? "").contains("unknown IPC command"))

        let flushResp = try ipc.flushPendingQueue(dryRun: true, force: true)
        XCTAssertTrue(flushResp.ok, "IPC queue-flush failed: \(flushResp.error ?? "")")

        proc.terminate()
        proc.waitUntilExit()
        XCTAssertFalse(FileManager.default.fileExists(atPath: sockPath), "Pion daemon must clean up run/ipc.sock on SIGTERM")
    }

    func testFeishuDualTransportModeStrictDecodingValidationAndStdinPipe() async throws {
        // 1. Absent transport_mode defaults to .larkCli
        let omitted = try JSONDecoder().decode(FeishuChannelConfig.self, from: Data("{\"bot_app_id\":\"cli_a\"}".utf8))
        XCTAssertEqual(omitted.transportMode, .larkCli)

        // 2. Explicit direct_api round-trips cleanly
        let direct = try JSONDecoder().decode(FeishuChannelConfig.self, from: Data("{\"transport_mode\":\"direct_api\",\"bot_app_id\":\"cli_a\"}".utf8))
        XCTAssertEqual(direct.transportMode, .directApi)

        // 3. Explicit null and invalid enum values MUST fail closed (F17)
        XCTAssertThrowsError(try JSONDecoder().decode(FeishuChannelConfig.self, from: Data("{\"transport_mode\":null}".utf8)))
        XCTAssertThrowsError(try JSONDecoder().decode(FeishuChannelConfig.self, from: Data("{\"transport_mode\":\"hybrid\"}".utf8)))

        // 4. ConfigStore.validate rejects direct_api with empty bot_app_id and accepts with bot_app_id
        var cfg = MonitorConfig()
        cfg.channels.feishu.transportMode = .directApi
        cfg.channels.feishu.botAppId = ""
        XCTAssertThrowsError(try ConfigStore.validate(cfg))
        cfg.channels.feishu.botAppId = "cli_demo_valid"
        XCTAssertNoThrow(try ConfigStore.validate(cfg))

        // 5. ChecksHealth backward compat + additive feishu_* fields
        let legacyChecks = try JSONDecoder().decode(ChecksHealth.self, from: Data("{\"lark_cli_ok\":true}".utf8))
        XCTAssertTrue(legacyChecks.larkCliOk)
        XCTAssertEqual(legacyChecks.feishuTransportMode, "")
        let directChecks = try JSONDecoder().decode(
            ChecksHealth.self,
            from: Data("{\"lark_cli_ok\":true,\"feishu_transport_mode\":\"direct_api\",\"feishu_bot_ok\":true,\"feishu_user_oauth_status\":\"ok\",\"feishu_user_oauth_expires_at\":\"2027-01-25T00:00:00+08:00\",\"feishu_user_oauth_error\":\"\"}".utf8)
        )
        XCTAssertEqual(directChecks.feishuTransportMode, "direct_api")
        XCTAssertTrue(directChecks.feishuBotOk)
        XCTAssertEqual(directChecks.feishuUserOAuthStatus, "ok")

        // 6. CLIRunner.execute pipes stdinData cleanly without argv exposure (F4)
        let pipeResult = try await CLIRunner.execute(
            executablePath: "/bin/cat",
            arguments: [],
            assistantHome: tempDir,
            timeoutSec: 5,
            stdinData: Data("secret_from_stdin\n".utf8)
        )
        XCTAssertEqual(pipeResult.exitCode, 0)
        XCTAssertEqual(pipeResult.stdout, "secret_from_stdin\n")

        // 7. B-F1: Large stdinData piped to an immediately-exiting child (/usr/bin/true) MUST NOT crash via SIGPIPE
        let largePayload = Data(repeating: 0x41, count: 65536)
        let earlyExitResult = try await CLIRunner.execute(
            executablePath: "/usr/bin/true",
            arguments: [],
            assistantHome: tempDir,
            timeoutSec: 5,
            stdinData: largePayload
        )
        XCTAssertEqual(earlyExitResult.exitCode, 0)

        // 8. B-F1: setFeishuAppSecret rejects >4096 byte secret before spawning
        let runner = CLIRunner(assistantHome: tempDir, binaryPath: "/usr/bin/true")
        do {
            try await runner.setFeishuAppSecret(String(repeating: "x", count: 4097))
            XCTFail("Expected >4096 byte App Secret to be rejected")
        } catch let err as CLIRunnerError {
            guard case .invalidOutput = err else {
                XCTFail("Expected invalidOutput for >4096 byte secret, got \(err)")
                return
            }
        }

        // 9. B-F2: trustedFeishuAuthURL strictly enforces HTTPS Feishu host allowlist and rejects userinfo
        XCTAssertNotNil(CLIRunner.trustedFeishuAuthURL(from: "https://accounts.feishu.cn/oauth/v1/device?code=1"))
        XCTAssertNotNil(CLIRunner.trustedFeishuAuthURL(from: "https://accounts.larksuite.com/oauth/v1/device"))
        XCTAssertNil(CLIRunner.trustedFeishuAuthURL(from: "http://accounts.feishu.cn/oauth/v1/device"))
        XCTAssertNil(CLIRunner.trustedFeishuAuthURL(from: "https://evil.example/phish"))
        XCTAssertNil(CLIRunner.trustedFeishuAuthURL(from: "https://accounts.feishu.cn@evil.example/phish"))

        // 10. B-F4: fetchFeishuChats enforces ok == true and expectedTransportMode match
        let mockChatsBin = tempDir.appendingPathComponent("mock-feishu-chats.sh")
        let mockChatsScript = """
        #!/bin/sh
        printf '{"ok":true,"transport_mode":"lark_cli","chats":[{"chat_id":"oc_demo_1","name":"Team","external":false}]}\\n'
        """
        try Data(mockChatsScript.utf8).write(to: mockChatsBin)
        XCTAssertEqual(chmod(mockChatsBin.path, 0o700), 0)
        let chatsRunner = CLIRunner(assistantHome: tempDir, binaryPath: mockChatsBin.path)
        let okChats = try await chatsRunner.fetchFeishuChats(asIdentity: "user", expectedTransportMode: .larkCli)
        XCTAssertEqual(okChats.count, 1)
        do {
            _ = try await chatsRunner.fetchFeishuChats(asIdentity: "user", expectedTransportMode: .directApi)
            XCTFail("Expected transport_mode mismatch to fail closed")
        } catch let err as CLIRunnerError {
            guard case .invalidOutput = err else {
                XCTFail("Expected invalidOutput on mode mismatch, got \(err)")
                return
            }
        }
    }

    func testStoreReaderSortsMixedUtcAndLocalOffsetRfc3339TimestampsChronologically() throws {
        let dbURL = tempDir.appendingPathComponent("assistant.db")
        var db: OpaquePointer?
        XCTAssertEqual(sqlite3_open(dbURL.path, &db), SQLITE_OK)
        defer { sqlite3_close(db) }
        let sql = """
        CREATE TABLE items (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            channel TEXT NOT NULL,
            chat_id TEXT NOT NULL DEFAULT '',
            priority TEXT NOT NULL,
            kind TEXT NOT NULL DEFAULT 'action',
            relation TEXT NOT NULL DEFAULT '',
            title TEXT NOT NULL,
            summary TEXT NOT NULL DEFAULT '',
            source_ref TEXT NOT NULL DEFAULT '',
            provenance TEXT NOT NULL DEFAULT 'external_untrusted',
            status TEXT NOT NULL DEFAULT 'open',
            occurred_at TEXT NOT NULL,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            entity TEXT NOT NULL DEFAULT '',
            action_needed TEXT NOT NULL DEFAULT '',
            owner TEXT NOT NULL DEFAULT '',
            due TEXT NOT NULL DEFAULT '',
            resolution_note TEXT NOT NULL DEFAULT '',
            snoozed_until TEXT NOT NULL DEFAULT ''
        );
        INSERT INTO items (channel, priority, title, occurred_at, created_at, updated_at)
        VALUES
            ('feishu', 'P2', 'Older Feishu 11:10+08', '2026-12-26T11:10:00+08:00', '2026-12-26T11:10:00+08:00', '2026-12-26T11:10:00+08:00'),
            ('wechat', 'P2', 'Newer WeChat 11:31+08 in UTC', '2026-12-26T03:31:20.000Z', '2026-12-26T03:31:20.000Z', '2026-12-26T03:31:20.000Z');
        CREATE TABLE behavior_episodes (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            item_id INTEGER,
            channel TEXT NOT NULL,
            chat_id TEXT NOT NULL DEFAULT '',
            audience_bucket TEXT NOT NULL DEFAULT 'internal_team',
            topic_bucket TEXT NOT NULL DEFAULT '',
            context_summary TEXT NOT NULL DEFAULT '',
            ai_draft TEXT NOT NULL DEFAULT '',
            user_action TEXT NOT NULL DEFAULT 'reply',
            user_reply TEXT NOT NULL DEFAULT '',
            delegate_to TEXT NOT NULL DEFAULT '',
            outcome TEXT NOT NULL DEFAULT 'resolved',
            edit_distance_ratio REAL,
            provenance TEXT NOT NULL DEFAULT 'user_direct',
            source_ref TEXT NOT NULL DEFAULT '',
            dedup_key TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        INSERT INTO behavior_episodes (channel, user_reply, created_at, updated_at)
        VALUES
            ('feishu', 'older-feishu', '2026-12-26T11:10:00+08:00', '2026-12-26T11:10:00+08:00'),
            ('wechat', 'newer-wechat-utc', '2026-12-26T03:31:20.000Z', '2026-12-26T03:31:20.000Z');
        """
        XCTAssertEqual(sqlite3_exec(db, sql, nil, nil, nil), SQLITE_OK)

        let reader = StoreReader(assistantHome: tempDir)
        let items = try reader.readItems(limit: 10)
        XCTAssertEqual(items.count, 2)
        XCTAssertEqual(items[0].title, "Newer WeChat 11:31+08 in UTC")
        XCTAssertEqual(items[1].title, "Older Feishu 11:10+08")

        let eps = try reader.readBehaviorEpisodes(limit: 10)
        XCTAssertEqual(eps.count, 2)
        XCTAssertEqual(eps[0].userReply, "newer-wechat-utc")
        XCTAssertEqual(eps[1].userReply, "older-feishu")
    }

    func testLlmOriginKeychainSlotParsingAndExplicitStdinProbeModels() async throws {
        // 1. Origin normalization keeps distinct ports separate and collapses default ports
        XCTAssertEqual(KeychainStore.originKey(forBaseUrl: "https://API.DEEPSEEK.COM:443/v1/"), "https://api.deepseek.com")
        XCTAssertEqual(KeychainStore.originKey(forBaseUrl: "https://api.deepseek.com/v1"), "https://api.deepseek.com")
        XCTAssertEqual(KeychainStore.originKey(forBaseUrl: "http://127.0.0.1:8000/v1"), "http://127.0.0.1:8000")
        XCTAssertEqual(KeychainStore.originKey(forBaseUrl: "http://127.0.0.1:11434/v1"), "http://127.0.0.1:11434")
        XCTAssertEqual(
            KeychainStore.originAccount(forBaseUrl: "https://api.deepseek.com/v1"),
            "llm_api_key:https://api.deepseek.com"
        )
        XCTAssertNil(KeychainStore.originKey(forBaseUrl: "ftp://example.com/v1"))
        XCTAssertNil(KeychainStore.originKey(forBaseUrl: "not-a-url"))
        // F3: Reject leading/trailing whitespace, userinfo, query, and fragment in LLM base URLs
        XCTAssertNil(KeychainStore.originKey(forBaseUrl: " https://api.deepseek.com/v1"))
        XCTAssertNil(KeychainStore.originKey(forBaseUrl: "https://api.deepseek.com/v1 "))
        XCTAssertNil(KeychainStore.originKey(forBaseUrl: "https://user:pass@api.deepseek.com/v1"))
        XCTAssertNil(KeychainStore.originKey(forBaseUrl: "https://api.deepseek.com/v1?k=1"))
        XCTAssertNil(KeychainStore.originKey(forBaseUrl: "https://api.deepseek.com/v1#frag"))

        // F12: Checked model-list parser distinguishes HTML/non-JSON vs missing list vs valid empty list
        let htmlParsed = ConfigStore.parseOpenAIModelIdsChecked(from: Data("<html>200 OK</html>".utf8))
        XCTAssertTrue(htmlParsed.models.isEmpty)
        XCTAssertNotNil(htmlParsed.error)
        let emptyValid = ConfigStore.parseOpenAIModelIdsChecked(from: Data("{\"data\":[]}".utf8))
        XCTAssertTrue(emptyValid.models.isEmpty)
        XCTAssertNil(emptyValid.error)

        // F10: Shared single-line API Key validator rejects control chars and >4096 bytes
        XCTAssertEqual(try KeychainStore.validateAPIKey("  sk-valid-key  "), "sk-valid-key")
        XCTAssertThrowsError(try KeychainStore.validateAPIKey("   "))
        XCTAssertThrowsError(try KeychainStore.validateAPIKey("sk-line1\nsk-line2"))
        XCTAssertThrowsError(try KeychainStore.validateAPIKey("sk-part1\rsk-part2"))
        XCTAssertThrowsError(try KeychainStore.validateAPIKey("sk-nul\u{0000}key"))
        XCTAssertEqual(try KeychainStore.validateAPIKey(String(repeating: "a", count: 4096)).utf8.count, 4096)
        XCTAssertThrowsError(try KeychainStore.validateAPIKey(String(repeating: "a", count: 4097)))

        // 2. OpenAI & fallback model list parsing deduplicates, rejects control chars, and strips echoed secret (F11)
        let openAiJson = Data("""
        {"data":[{"id":"deepseek-chat"},{"id":"sk-probe-echo"},{"id":"wrap-sk-probe-echo-end"},{"id":"deepseek-reasoner"},{"id":"deepseek-chat"},{"id":"bad\\u0000id"}]}
        """.utf8)
        XCTAssertEqual(
            ConfigStore.parseOpenAIModelIds(from: openAiJson, excludingSecret: "sk-probe-echo"),
            ["deepseek-chat", "deepseek-reasoner"]
        )

        let fallbackJson = Data("""
        {"models":[{"name":"Qwen3.5-9B-MLX-4bit"},{"id":"llama3.2"},{"name":"Qwen3.5-9B-MLX-4bit"}]}
        """.utf8)
        XCTAssertEqual(ConfigStore.parseOpenAIModelIds(from: fallbackJson), ["Qwen3.5-9B-MLX-4bit", "llama3.2"])

        // 3. CLIRunner.testLlmConnectivity passes --api-key-stdin over stdin, rejects control chars (F10), and parses models
        let mockBin = tempDir.appendingPathComponent("mock-assistant-core-models.sh")
        let capturedArgsFile = tempDir.appendingPathComponent("llm_test_args.txt")
        let capturedStdinFile = tempDir.appendingPathComponent("llm_test_stdin.txt")
        let script = """
        #!/bin/sh
        printf '%s\\n' "$@" > "\(capturedArgsFile.path)"
        cat > "\(capturedStdinFile.path)"
        printf '%s\\n' '{"ok":true,"reachable":true,"status_code":200,"base_url":"https://api.deepseek.com/v1","model":"deepseek-chat","models":["deepseek-chat","deepseek-reasoner"]}'
        """
        try Data(script.utf8).write(to: mockBin)
        XCTAssertEqual(chmod(mockBin.path, 0o755), 0)

        let runner = CLIRunner(assistantHome: tempDir, binaryPath: mockBin.path)
        do {
            _ = try await ConfigStore.testLlmConnectivity(
                baseUrl: "https://api.deepseek.com/v1",
                apiKey: "sk-bad\nline2",
                allowInsecureLocalTest: false,
                timeoutSec: 5,
                model: "deepseek-chat",
                cliRunner: runner,
                useExplicitApiKeyStdin: true
            )
            XCTFail("F10 multiline probe key must be rejected before spawning")
        } catch {
            // Expected KeychainError.invalidValue
        }
        let res = try await ConfigStore.testLlmConnectivity(
            baseUrl: "https://api.deepseek.com/v1",
            apiKey: "sk-unsaved-draft-key",
            allowInsecureLocalTest: false,
            timeoutSec: 5,
            model: "deepseek-chat",
            cliRunner: runner,
            useExplicitApiKeyStdin: true
        )
        XCTAssertEqual(res.statusCode, 200)
        XCTAssertEqual(res.models, ["deepseek-chat", "deepseek-reasoner"])

        let recordedArgs = try String(contentsOf: capturedArgsFile, encoding: .utf8)
        let recordedStdin = try String(contentsOf: capturedStdinFile, encoding: .utf8)
        XCTAssertTrue(recordedArgs.contains("--api-key-stdin"))
        XCTAssertFalse(recordedArgs.contains("sk-unsaved-draft-key"), "API key must never appear in CLI arguments")
        XCTAssertEqual(recordedStdin.trimmingCharacters(in: .whitespacesAndNewlines), "sk-unsaved-draft-key")
    }
}
