import Foundation
import WorkbenchBridge

@main
struct WorkbenchHelperCLI {
    static func main() async {
        let args = Array(CommandLine.arguments.dropFirst())
        guard let subcommand = args.first else {
            printUsageAndExit(code: 1)
        }

        let rest = Array(args.dropFirst())
        switch subcommand {
        case "whatsapp-read":
            handleWhatsAppRead(args: rest)
        case "vision-ocr":
            handleVisionOCR(args: rest)
        case "pdf-text":
            handlePDFText(args: rest)
        case "notify":
            await handleNotify(args: rest)
        case "-h", "--help", "help":
            printUsageAndExit(code: 0)
        default:
            writeStderr("Unknown subcommand: \(subcommand)\n")
            printUsageAndExit(code: 1)
        }
    }

    private static func handleWhatsAppRead(args: [String]) {
        var dbPath: String?
        var afterPk: Int64 = 0
        var jids: Set<String>?
        var dbMtimeNs: UInt64?
        var dbSize: UInt64?
        var walMtimeNs: UInt64?
        var walSize: UInt64?
        var sessionsOnly = false
        var batchLimit = 500

        var i = 0
        while i < args.count {
            let flag = args[i]
            switch flag {
            case "--db":
                i += 1
                guard i < args.count else { failArg("--db requires a value") }
                dbPath = args[i]
            case "--after-pk":
                i += 1
                guard i < args.count, let v = Int64(args[i]) else { failArg("--after-pk requires an integer") }
                afterPk = v
            case "--limit":
                i += 1
                guard i < args.count, let v = Int(args[i]), v > 0 else {
                    failArg("--limit requires a positive integer")
                }
                batchLimit = max(1, min(v, 2000))
            case "--jids":
                i += 1
                guard i < args.count else {
                    failJSONArg(errorCode: "invalid_jids", message: "--jids requires a comma-separated list")
                }
                let items = args[i]
                    .split(separator: ",")
                    .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
                    .filter { !$0.isEmpty }
                guard !items.isEmpty else {
                    failJSONArg(errorCode: "invalid_jids", message: "--jids must contain at least one non-empty JID")
                }
                jids = Set(items)
            case "--db-mtime-ns":
                i += 1
                guard i < args.count, let v = UInt64(args[i]) else { failArg("--db-mtime-ns requires u64") }
                dbMtimeNs = v
            case "--db-size":
                i += 1
                guard i < args.count, let v = UInt64(args[i]) else { failArg("--db-size requires u64") }
                dbSize = v
            case "--wal-mtime-ns":
                i += 1
                guard i < args.count, let v = UInt64(args[i]) else { failArg("--wal-mtime-ns requires u64") }
                walMtimeNs = v
            case "--wal-size":
                i += 1
                guard i < args.count, let v = UInt64(args[i]) else { failArg("--wal-size requires u64") }
                walSize = v
            case "--sessions-only":
                sessionsOnly = true
            default:
                failArg("Unknown flag for whatsapp-read: \(flag)")
            }
            i += 1
        }

        guard let dbPath, !dbPath.isEmpty else {
            failArg("whatsapp-read requires --db <path>")
        }

        let options = WhatsAppReadOptions(
            dbPath: dbPath,
            afterPk: afterPk,
            jids: jids,
            expectedDbMtimeNs: dbMtimeNs,
            expectedDbSize: dbSize,
            expectedWalMtimeNs: walMtimeNs,
            expectedWalSize: walSize,
            sessionsOnly: sessionsOnly,
            batchLimit: batchLimit
        )

        let response = WhatsAppReader.read(options: options)
        emitJSON(response)
    }

    private static func handleVisionOCR(args: [String]) {
        var dpi = VisionOCR.minimumDPI
        var files: [String] = []

        var i = 0
        while i < args.count {
            let flag = args[i]
            switch flag {
            case "--dpi":
                i += 1
                guard i < args.count, let v = Int(args[i]), v > 0 else { failArg("--dpi requires a positive integer") }
                dpi = v
            case "--file":
                i += 1
                guard i < args.count else { failArg("--file requires a path") }
                files.append(args[i])
            default:
                failArg("Unknown flag for vision-ocr: \(flag)")
            }
            i += 1
        }

        guard !files.isEmpty else {
            failArg("vision-ocr requires at least one --file <path>")
        }

        let response = VisionOCR.recognize(files: files, dpi: dpi)
        emitJSON(response)
        if !response.ok {
            Foundation.exit(2)
        }
    }

    private static func handlePDFText(args: [String]) {
        var files: [String] = []

        var i = 0
        while i < args.count {
            let flag = args[i]
            switch flag {
            case "--file":
                i += 1
                guard i < args.count else { failArg("--file requires a path") }
                files.append(args[i])
            default:
                failArg("Unknown flag for pdf-text: \(flag)")
            }
            i += 1
        }

        guard !files.isEmpty else {
            failArg("pdf-text requires at least one --file <path>")
        }

        let response = VisionOCR.extractPDFText(files: files)
        emitJSON(response)
        if !response.ok {
            Foundation.exit(2)
        }
    }

    private static func handleNotify(args: [String]) async {
        var title = ""
        var body = ""

        var i = 0
        while i < args.count {
            let flag = args[i]
            switch flag {
            case "--title":
                i += 1
                guard i < args.count else { failArg("--title requires a value") }
                title = args[i]
            case "--body":
                i += 1
                guard i < args.count else { failArg("--body requires a value") }
                body = args[i]
            default:
                failArg("Unknown flag for notify: \(flag)")
            }
            i += 1
        }

        guard !title.isEmpty || !body.isEmpty else {
            failArg("notify requires --title <t> and/or --body <b>")
        }

        let result = await LocalNotifier.send(title: title, body: body)
        var payload: [String: JSONValue] = [
            "ok": .bool(result.delivered),
            "delivered": .bool(result.delivered),
            "backend": .string(result.backend)
        ]
        if let err = result.error, !err.isEmpty {
            payload["error"] = .string(err)
        }
        emitJSON(payload)
        if !result.delivered {
            Foundation.exit(1)
        }
    }

    private static func emitJSON<T: Encodable>(_ value: T) {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys]
        do {
            let data = try encoder.encode(value)
            if let str = String(data: data, encoding: .utf8) {
                print(str)
            }
        } catch {
            writeStderr("JSON encoding failure: \(error.localizedDescription)\n")
            Foundation.exit(2)
        }
    }

    private static func failArg(_ message: String) -> Never {
        writeStderr("\(message)\n")
        Foundation.exit(1)
    }

    private static func failJSONArg(errorCode: String, message: String) -> Never {
        let payload: [String: JSONValue] = [
            "ok": .bool(false),
            "error_code": .string(errorCode),
            "error": .string(message)
        ]
        emitJSON(payload)
        writeStderr("\(message)\n")
        Foundation.exit(1)
    }

    private static func writeStderr(_ msg: String) {
        if let data = msg.data(using: .utf8) {
            FileHandle.standardError.write(data)
        }
    }

    private static func printUsageAndExit(code: Int32) -> Never {
        let usage = """
        Usage:
          workbench-helper whatsapp-read --db <path> --after-pk <i64> [--limit <1..2000>] [--jids <csv>] [--db-mtime-ns <u64> --db-size <u64> --wal-mtime-ns <u64> --wal-size <u64>] [--sessions-only]
          workbench-helper vision-ocr --dpi <int> --file <path1> [--file <path2> ...]
          workbench-helper pdf-text --file <path1> [--file <path2> ...]
          workbench-helper notify --title <t> --body <b>
        """
        writeStderr(usage + "\n")
        Foundation.exit(code)
    }
}
