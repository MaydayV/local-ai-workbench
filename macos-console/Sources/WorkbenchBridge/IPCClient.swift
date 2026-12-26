import Darwin
import Foundation

public enum IPCError: Error, LocalizedError, Sendable {
    case socketPathTooLong(String)
    case connectFailed(String, Int32)
    case writeFailed(Int32)
    case readFailed(String)
    case responseTooLarge
    case invalidResponse(String)

    public var errorDescription: String? {
        switch self {
        case .socketPathTooLong(let p): return "Unix socket path too long: \(p)"
        case .connectFailed(let p, let err): return "Failed to connect to \(p) (errno \(err))"
        case .writeFailed(let err): return "IPC write failed (errno \(err))"
        case .readFailed(let msg): return "IPC read failed: \(msg)"
        case .responseTooLarge: return "IPC response exceeded 4 MiB limit"
        case .invalidResponse(let msg): return "Invalid IPC JSON response: \(msg)"
        }
    }
}

public struct IPCClient: Sendable {
    public let socketPath: String
    public let timeoutSeconds: Int

    public init(socketPath: String? = nil, assistantHome: URL? = nil, timeoutSeconds: Int = 5) {
        if let socketPath, !socketPath.isEmpty {
            self.socketPath = (socketPath as NSString).expandingTildeInPath
        } else {
            let home = assistantHome ?? ConfigStore.resolveAssistantHome()
            self.socketPath = home.appendingPathComponent("run/ipc.sock", isDirectory: false).path
        }
        self.timeoutSeconds = max(1, timeoutSeconds)
    }

    public func send(cmd: String, args: [String: JSONValue] = [:]) throws -> IPCResponse {
        let request = IPCRequest(id: UUID().uuidString, cmd: cmd, args: args)
        return try send(request: request)
    }

    public func updateItem(
        id: Int64,
        status: String? = nil,
        resolutionNote: String? = nil,
        snoozedUntil: String? = nil
    ) throws -> IPCResponse {
        var args: [String: JSONValue] = ["id": .integer(id)]
        if let status { args["status"] = .string(status) }
        if let resolutionNote { args["resolution_note"] = .string(resolutionNote) }
        if let snoozedUntil { args["snoozed_until"] = .string(snoozedUntil) }
        return try send(cmd: "item_update", args: args)
    }

    public func updatePromise(
        id: Int64,
        status: String? = nil,
        resolutionNote: String? = nil
    ) throws -> IPCResponse {
        var args: [String: JSONValue] = ["id": .integer(id)]
        if let status { args["status"] = .string(status) }
        if let resolutionNote { args["resolution_note"] = .string(resolutionNote) }
        return try send(cmd: "promise_update", args: args)
    }

    public func updateRecurringIssue(
        id: Int64,
        rootCauseOrFix: String
    ) throws -> IPCResponse {
        let args: [String: JSONValue] = [
            "id": .integer(id),
            "root_cause_or_fix": .string(rootCauseOrFix)
        ]
        return try send(cmd: "issue_update", args: args)
    }

    public func deleteRecurringIssue(id: Int64) async throws -> JSONValue {
        let resp = try send(cmd: "issue_delete", args: ["id": .integer(id)])
        guard resp.ok else {
            throw IPCError.invalidResponse(resp.error ?? "IPC issue_delete failed")
        }
        return resp.data ?? .object(["deleted": .bool(true)])
    }

    public func runTask(
        taskId: String,
        dryRun: Bool,
        forceDigest: Bool = false
    ) throws -> IPCResponse {
        var args: [String: JSONValue] = [
            "task_id": .string(taskId),
            "dry_run": .bool(dryRun)
        ]
        if forceDigest {
            args["force_digest"] = .bool(true)
        }
        return try send(cmd: "run", args: args)
    }

    public func upsertPersonaRule(
        audienceBucket: String,
        category: String,
        ruleText: String,
        status: String,
        sourceNote: String = ""
    ) throws -> IPCResponse {
        let args: [String: JSONValue] = [
            "audience_bucket": .string(audienceBucket),
            "category": .string(category),
            "rule_text": .string(ruleText),
            "status": .string(status),
            "source_note": .string(sourceNote)
        ]
        return try send(cmd: "persona_rule_upsert", args: args)
    }

    public func updatePersonaRule(
        id: Int64,
        status: String? = nil,
        ruleText: String? = nil
    ) throws -> IPCResponse {
        var args: [String: JSONValue] = ["id": .integer(id)]
        if let status { args["status"] = .string(status) }
        if let ruleText { args["rule_text"] = .string(ruleText) }
        return try send(cmd: "persona_rule_update", args: args)
    }

    public func deletePersonaRule(id: Int64) async throws -> JSONValue {
        let resp = try send(cmd: "persona_rule_delete", args: ["id": .integer(id)])
        guard resp.ok else {
            throw IPCError.invalidResponse(resp.error ?? "IPC persona_rule_delete failed")
        }
        return resp.data ?? .object(["deleted": .bool(true)])
    }

    public func deleteBehaviorEpisode(id: Int64) async throws -> JSONValue {
        let resp = try send(cmd: "persona_episode_delete", args: ["id": .integer(id)])
        guard resp.ok else {
            throw IPCError.invalidResponse(resp.error ?? "IPC persona_episode_delete failed")
        }
        return resp.data ?? .object(["deleted": .bool(true)])
    }

    public func flushPendingQueue(
        dryRun: Bool,
        force: Bool = true,
        id: Int64? = nil
    ) throws -> IPCResponse {
        var args: [String: JSONValue] = [
            "dry_run": .bool(dryRun),
            "force": .bool(force)
        ]
        if let id {
            args["id"] = .integer(id)
        }
        return try send(cmd: "queue-flush", args: args)
    }

    public func renameVoiceprint(id: Int64, displayName: String) throws -> IPCResponse {
        return try send(
            cmd: "rename_voiceprint",
            args: ["id": .integer(id), "display_name": .string(displayName)]
        )
    }

    public func deleteVoiceprint(id: Int64) async throws -> JSONValue {
        let resp = try send(cmd: "delete_voiceprint", args: ["id": .integer(id)])
        guard resp.ok else {
            throw IPCError.invalidResponse(resp.error ?? "IPC delete_voiceprint failed")
        }
        return resp.data ?? .object(["deleted": .bool(true)])
    }

    public func bindVoiceSpeaker(
        recordId: Int64,
        speakerLabel: String,
        displayName: String,
        saveVoiceprint: Bool
    ) throws -> IPCResponse {
        return try send(
            cmd: "bind_voice_speaker",
            args: [
                "record_id": .integer(recordId),
                "speaker_label": .string(speakerLabel),
                "display_name": .string(displayName),
                "save_voiceprint": .bool(saveVoiceprint)
            ]
        )
    }

    public func send(request: IPCRequest) throws -> IPCResponse {
        let encoder = JSONEncoder()
        var payload = try encoder.encode(request)
        payload.append(0x0A) // newline-delimited JSON

        let fd = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else {
            throw IPCError.connectFailed(socketPath, errno)
        }
        defer { Darwin.close(fd) }

        var noSigPipe: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &noSigPipe, socklen_t(MemoryLayout<Int32>.size))

        var tv = timeval(tv_sec: timeoutSeconds, tv_usec: 0)
        setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))
        setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))

        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let pathBytes = socketPath.utf8CString
        let maxSunPath = MemoryLayout.size(ofValue: addr.sun_path)
        guard pathBytes.count <= maxSunPath else {
            throw IPCError.socketPathTooLong(socketPath)
        }

        withUnsafeMutableBytes(of: &addr.sun_path) { sunPathPtr in
            pathBytes.withUnsafeBytes { srcPtr in
                sunPathPtr.copyMemory(from: srcPtr)
            }
        }

        let addrLen = socklen_t(MemoryLayout<sockaddr_un>.offset(of: \.sun_path)! + pathBytes.count)
        let connectResult = withUnsafePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                Darwin.connect(fd, sockPtr, addrLen)
            }
        }
        guard connectResult == 0 else {
            throw IPCError.connectFailed(socketPath, errno)
        }

        // Write NDJSON line
        let writeOk = payload.withUnsafeBytes { buf -> Bool in
            guard let base = buf.baseAddress else { return true }
            var sent = 0
            while sent < buf.count {
                let n = Darwin.write(fd, base.advanced(by: sent), buf.count - sent)
                if n < 0 {
                    if errno == EINTR { continue }
                    return false
                }
                sent += n
            }
            return true
        }
        guard writeOk else {
            throw IPCError.writeFailed(errno)
        }

        // Read single NDJSON response line up to 4 MiB
        let maxBytes = 4 * 1024 * 1024
        var responseData = Data()
        var chunk = [UInt8](repeating: 0, count: 4096)

        while true {
            let n = chunk.withUnsafeMutableBytes { buf -> Int in
                Darwin.read(fd, buf.baseAddress, buf.count)
            }
            if n < 0 {
                if errno == EINTR { continue }
                throw IPCError.readFailed("errno \(errno)")
            }
            if n == 0 {
                break
            }
            if responseData.count + n > maxBytes {
                throw IPCError.responseTooLarge
            }
            if let newlineIdx = chunk[0..<n].firstIndex(of: 0x0A) {
                responseData.append(contentsOf: chunk[0..<newlineIdx])
                break
            }
            responseData.append(contentsOf: chunk[0..<n])
        }

        guard !responseData.isEmpty else {
            throw IPCError.invalidResponse("empty response")
        }

        do {
            return try JSONDecoder().decode(IPCResponse.self, from: responseData)
        } catch {
            throw IPCError.invalidResponse(error.localizedDescription)
        }
    }
}
