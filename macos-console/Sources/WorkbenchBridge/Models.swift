import Foundation

// MARK: - Generic JSON Value for IPC & Flexible Payloads

public enum JSONValue: Codable, Sendable, Equatable {
    case string(String), number(Double), integer(Int64), bool(Bool)
    case object([String: JSONValue]), array([JSONValue]), null

    public init(from decoder: Decoder) throws {
        let c = try decoder.singleValueContainer()
        if c.decodeNil() { self = .null }
        else if let b = try? c.decode(Bool.self) { self = .bool(b) }
        else if let i = try? c.decode(Int64.self) { self = .integer(i) }
        else if let d = try? c.decode(Double.self) { self = .number(d) }
        else if let s = try? c.decode(String.self) { self = .string(s) }
        else if let a = try? c.decode([JSONValue].self) { self = .array(a) }
        else if let o = try? c.decode([String: JSONValue].self) { self = .object(o) }
        else { throw DecodingError.dataCorruptedError(in: c, debugDescription: "Unsupported JSON value") }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        switch self {
        case .string(let s): try c.encode(s)
        case .number(let d): try c.encode(d)
        case .integer(let i): try c.encode(i)
        case .bool(let b): try c.encode(b)
        case .object(let o): try c.encode(o)
        case .array(let a): try c.encode(a)
        case .null: try c.encodeNil()
        }
    }

    public var stringValue: String? { if case .string(let s) = self { return s }; return nil }
    public var intValue: Int64? {
        if case .integer(let i) = self { return i }
        if case .number(let d) = self { return Int64(d) }
        return nil
    }
    public var boolValue: Bool? { if case .bool(let b) = self { return b }; return nil }
    public var objectValue: [String: JSONValue]? { if case .object(let o) = self { return o }; return nil }
    public var arrayValue: [JSONValue]? { if case .array(let a) = self { return a }; return nil }
}

private struct DynamicCodingKey: CodingKey {
    var stringValue: String
    var intValue: Int?
    init?(stringValue: String) { self.stringValue = stringValue; self.intValue = nil }
    init?(intValue: Int) { self.stringValue = String(intValue); self.intValue = intValue }
}

private extension KeyedEncodingContainer {
    mutating func encodeExplicitNullable<T: Encodable>(_ value: T?, forKey key: Key) throws {
        if let value { try encode(value, forKey: key) } else { try encodeNil(forKey: key) }
    }
}

// MARK: - Compact Tolerant Codable Defaulting (@Defaulted)

public protocol DefaultInitializable {
    static func makeDefault() -> Self
}

public protocol DefaultValueProvider: Sendable {
    associatedtype Value: Codable & Sendable & Equatable
    static var defaultValue: Value { get }
}

@propertyWrapper
public struct Defaulted<Provider: DefaultValueProvider>: Codable, Sendable, Equatable {
    public var wrappedValue: Provider.Value

    public init(wrappedValue: Provider.Value = Provider.defaultValue) {
        self.wrappedValue = wrappedValue
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.singleValueContainer()
        self.wrappedValue = c.decodeNil() ? Provider.defaultValue : try c.decode(Provider.Value.self)
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        try c.encode(wrappedValue)
    }
}

public extension KeyedDecodingContainer {
    func decode<P: DefaultValueProvider>(_ type: Defaulted<P>.Type, forKey key: Key) throws -> Defaulted<P> {
        try decodeIfPresent(type, forKey: key) ?? Defaulted(wrappedValue: P.defaultValue)
    }
}

public enum CodableDefault {
    public enum False: DefaultValueProvider { public static let defaultValue = false }
    public enum True: DefaultValueProvider { public static let defaultValue = true }
    public enum EmptyString: DefaultValueProvider { public static let defaultValue = "" }
    public enum ZeroInt: DefaultValueProvider { public static let defaultValue = 0 }
    public enum ZeroDouble: DefaultValueProvider { public static let defaultValue = 0.0 }
    public enum OneInt: DefaultValueProvider { public static let defaultValue = 1 }
    public enum EmptyArray<T: Codable & Sendable & Equatable>: DefaultValueProvider { public static var defaultValue: [T] { [] } }
    public enum EmptyDict<K: Hashable & Codable & Sendable, V: Codable & Sendable & Equatable>: DefaultValueProvider {
        public static var defaultValue: [K: V] { [:] }
    }
    public enum DefaultInit<T: DefaultInitializable & Codable & Sendable & Equatable>: DefaultValueProvider {
        public static var defaultValue: T { T.makeDefault() }
    }

    // Domain defaults aligned with core/src/config.rs & health.json
    public enum NotifyWindow: DefaultValueProvider { public static let defaultValue = "09:00-23:00" }
    public enum FloodMsgs: DefaultValueProvider { public static let defaultValue: UInt32 = 50 }
    public enum FloodHours: DefaultValueProvider { public static let defaultValue: UInt32 = 6 }
    public enum MaxConcurrent: DefaultValueProvider { public static let defaultValue: UInt32 = 2 }
    public enum DailyCallCap: DefaultValueProvider { public static let defaultValue: UInt32 = 120 }
    public enum MonthlyCallCap: DefaultValueProvider { public static let defaultValue: UInt32 = 2500 }
    public enum MaxResponseBytes: DefaultValueProvider { public static let defaultValue = 8_388_608 }
    public enum LlmMaxOutputTokens: DefaultValueProvider { public static let defaultValue: UInt32 = 65_536 }
    public enum TriagePromptMaxBytes: DefaultValueProvider { public static let defaultValue = 400_000 }
    public enum TriageHistLimitPerChat: DefaultValueProvider { public static let defaultValue = 50 }
    public enum TriageNewEventsPerGroup: DefaultValueProvider { public static let defaultValue = 100 }
    public enum LlmTimeoutSec: DefaultValueProvider { public static let defaultValue: UInt64 = 180 }
    public enum TaskIntervalSec: DefaultValueProvider { public static let defaultValue: UInt64 = 900 }
    public enum TaskTimeoutSec: DefaultValueProvider { public static let defaultValue: UInt64 = 120 }
    public enum Batch500: DefaultValueProvider { public static let defaultValue = 500 }
    public enum ArchiveDepth: DefaultValueProvider { public static let defaultValue = 2 }
    public enum LocalGitMaxDepth: DefaultValueProvider { public static let defaultValue = 4 }
    public enum ExtractBytes: DefaultValueProvider { public static let defaultValue = 31_457_280 }
    public enum SegmentThreshold: DefaultValueProvider { public static let defaultValue = 1800 }
    public enum ShortSec: DefaultValueProvider { public static let defaultValue = 60 }
    public enum ShortChars: DefaultValueProvider { public static let defaultValue = 150 }
    public enum EvidenceThreshold: DefaultValueProvider { public static let defaultValue: UInt32 = 3 }
    public enum VoiceEngine: DefaultValueProvider { public static let defaultValue = "sense_voice" }
    public enum VoiceLanguage: DefaultValueProvider { public static let defaultValue = "auto" }
    public enum SenseVoiceModelDir: DefaultValueProvider {
        public static let defaultValue = "$ASSISTANT_HOME/models/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2025-09-09"
    }
    public enum SegmentationModelPath: DefaultValueProvider {
        public static let defaultValue = "$ASSISTANT_HOME/models/sherpa-onnx-pyannote-segmentation-3-0/model.int8.onnx"
    }
    public enum SpeakerEmbeddingModelPath: DefaultValueProvider {
        public static let defaultValue = "$ASSISTANT_HOME/models/3dspeaker_speech_campplus_sv_zh_en_16k-common_advanced.onnx"
    }
    public enum VoiceprintMatchThreshold: DefaultValueProvider { public static let defaultValue = 0.62 }
    public enum HotwordReplaceThreshold: DefaultValueProvider { public static let defaultValue = 0.85 }
    public enum HotwordHintThreshold: DefaultValueProvider { public static let defaultValue = 0.60 }
    public enum SherpaOnnxBinDir: DefaultValueProvider { public static let defaultValue = "$ASSISTANT_HOME/sherpa-onnx/bin" }
    public enum UnknownStatus: DefaultValueProvider { public static let defaultValue = "unknown" }
    public enum SwiftHelperBin: DefaultValueProvider { public static let defaultValue = "workbench-helper" }
    public enum PythonBin: DefaultValueProvider { public static let defaultValue = "python3" }
    public enum LarkCliBin: DefaultValueProvider { public static let defaultValue = "lark-cli" }
    public enum GhBin: DefaultValueProvider { public static let defaultValue = "gh" }
    public enum FfmpegBin: DefaultValueProvider { public static let defaultValue = "ffmpeg" }
    public enum WhisperCliBin: DefaultValueProvider { public static let defaultValue = "whisper-cli" }
}

// MARK: - Canonical 7 Task IDs

public enum WorkbenchTaskID: String, CaseIterable, Identifiable, Codable, Sendable {
    case collectWechat = "collect_wechat"
    case collectWhatsapp = "collect_whatsapp"
    case collectFeishu = "collect_feishu"
    case collectDev = "collect_dev"
    case pipelineInvoice = "pipeline_invoice"
    case pipelineVoice = "pipeline_voice"
    case jobDigestAndHealth = "job_digest_and_health"

    public var id: String { rawValue }

    public var shortName: String {
        switch self {
        case .collectWechat: return "微信采集"
        case .collectWhatsapp: return "WhatsApp 采集"
        case .collectFeishu: return "飞书与邮箱"
        case .collectDev: return "研发与 Git"
        case .pipelineInvoice: return "发票流水线"
        case .pipelineVoice: return "录音与纪要"
        case .jobDigestAndHealth: return "晨报与自检"
        }
    }

    public var displayName: String {
        switch self {
        case .collectWechat: return "微信采集 (collect_wechat)"
        case .collectWhatsapp: return "WhatsApp 采集 (collect_whatsapp)"
        case .collectFeishu: return "飞书与邮箱 (collect_feishu)"
        case .collectDev: return "研发与 Git (collect_dev)"
        case .pipelineInvoice: return "发票流水线 (pipeline_invoice)"
        case .pipelineVoice: return "录音与纪要 (pipeline_voice)"
        case .jobDigestAndHealth: return "晨报与自检 (job_digest_and_health)"
        }
    }
}

// MARK: - monitor_config.json (§4.1, aligned with core/src/config.rs)

public struct MonitorConfig: Codable, Sendable, Equatable {
    public var schemaVersion: UInt32
    public var global: GlobalConfig
    public var llm: LlmConfig
    @Defaulted<CodableDefault.EmptyDict<String, TaskConfig>> public var tasks: [String: TaskConfig]
    @Defaulted<CodableDefault.DefaultInit<ChannelsConfig>> public var channels: ChannelsConfig
    @Defaulted<CodableDefault.DefaultInit<GroupsConfig>> public var groups: GroupsConfig
    @Defaulted<CodableDefault.DefaultInit<PersonaConfig>> public var persona: PersonaConfig

    enum CodingKeys: String, CodingKey {
        case schemaVersion = "schema_version"
        case global, llm, tasks, channels, groups, persona
    }

    public init(
        schemaVersion: UInt32 = 1, global: GlobalConfig = GlobalConfig(), llm: LlmConfig = LlmConfig(),
        tasks: [String: TaskConfig] = MonitorConfig.defaultTasks(),
        channels: ChannelsConfig = ChannelsConfig(), groups: GroupsConfig = GroupsConfig(),
        persona: PersonaConfig = PersonaConfig()
    ) {
        self.schemaVersion = schemaVersion; self.global = global; self.llm = llm
        self._tasks = .init(wrappedValue: tasks); self._channels = .init(wrappedValue: channels)
        self._groups = .init(wrappedValue: groups); self._persona = .init(wrappedValue: persona)
    }

    public static func defaultTasks() -> [String: TaskConfig] {
        Dictionary(uniqueKeysWithValues: WorkbenchTaskID.allCases.map { ($0.rawValue, TaskConfig()) })
    }
}

public struct GlobalConfig: Codable, Sendable, Equatable {
    @Defaulted<CodableDefault.False> public var paused: Bool
    @Defaulted<CodableDefault.NotifyWindow> public var notifyWindow: String
    @Defaulted<CodableDefault.True> public var allowHardP0Night: Bool
    @Defaulted<CodableDefault.FloodMsgs> public var floodThresholdMsgs: UInt32
    @Defaulted<CodableDefault.FloodHours> public var floodThresholdHours: UInt32
    @Defaulted<CodableDefault.MaxConcurrent> public var maxConcurrentTasks: UInt32
    @Defaulted<CodableDefault.True> public var redactOutbound: Bool
    @Defaulted<CodableDefault.False> public var dryRun: Bool
    @Defaulted<CodableDefault.EmptyString> public var workspaceDir: String
    public var ipcSocketPath: String?

    enum CodingKeys: String, CodingKey {
        case paused
        case notifyWindow = "notify_window", allowHardP0Night = "allow_hard_p0_night"
        case floodThresholdMsgs = "flood_threshold_msgs", floodThresholdHours = "flood_threshold_hours"
        case maxConcurrentTasks = "max_concurrent_tasks", redactOutbound = "redact_outbound"
        case dryRun = "dry_run", workspaceDir = "workspace_dir", ipcSocketPath = "ipc_socket_path"
    }

    public init(
        paused: Bool = false, notifyWindow: String = "09:00-23:00", allowHardP0Night: Bool = true,
        floodThresholdMsgs: UInt32 = 50, floodThresholdHours: UInt32 = 6, maxConcurrentTasks: UInt32 = 2,
        redactOutbound: Bool = true, dryRun: Bool = false, workspaceDir: String = "", ipcSocketPath: String? = nil
    ) {
        self._paused = .init(wrappedValue: paused); self._notifyWindow = .init(wrappedValue: notifyWindow)
        self._allowHardP0Night = .init(wrappedValue: allowHardP0Night)
        self._floodThresholdMsgs = .init(wrappedValue: floodThresholdMsgs)
        self._floodThresholdHours = .init(wrappedValue: floodThresholdHours)
        self._maxConcurrentTasks = .init(wrappedValue: maxConcurrentTasks)
        self._redactOutbound = .init(wrappedValue: redactOutbound)
        self._dryRun = .init(wrappedValue: dryRun); self._workspaceDir = .init(wrappedValue: workspaceDir)
        self.ipcSocketPath = ipcSocketPath
    }
}

public struct LlmConfig: Codable, Sendable, Equatable {
    public var baseUrl: String
    public var defaultModel: String
    @Defaulted<CodableDefault.EmptyDict<String, String>> public var taskModels: [String: String]
    @Defaulted<CodableDefault.DailyCallCap> public var dailyCallCap: UInt32
    @Defaulted<CodableDefault.MonthlyCallCap> public var monthlyCallCap: UInt32
    @Defaulted<CodableDefault.MaxResponseBytes> public var maxResponseBytes: Int
    @Defaulted<CodableDefault.LlmMaxOutputTokens> public var maxOutputTokens: UInt32
    @Defaulted<CodableDefault.TriagePromptMaxBytes> public var triagePromptMaxBytes: Int
    @Defaulted<CodableDefault.TriageHistLimitPerChat> public var triageHistLimitPerChat: Int
    @Defaulted<CodableDefault.TriageNewEventsPerGroup> public var triageNewEventsPerGroup: Int
    @Defaulted<CodableDefault.LlmTimeoutSec> public var timeoutSec: UInt64
    @Defaulted<CodableDefault.False> public var allowInsecureLocalTest: Bool

    enum CodingKeys: String, CodingKey {
        case baseUrl = "base_url", defaultModel = "default_model", taskModels = "task_models"
        case dailyCallCap = "daily_call_cap", monthlyCallCap = "monthly_call_cap"
        case maxResponseBytes = "max_response_bytes"
        case maxOutputTokens = "max_output_tokens"
        case triagePromptMaxBytes = "triage_prompt_max_bytes"
        case triageHistLimitPerChat = "triage_hist_limit_per_chat"
        case triageNewEventsPerGroup = "triage_new_events_per_group"
        case timeoutSec = "timeout_sec"
        case allowInsecureLocalTest = "allow_insecure_local_test"
    }

    public init(
        baseUrl: String = "https://api.example.com/v1", defaultModel: String = "gpt-4o-mini",
        taskModels: [String: String] = [:], dailyCallCap: UInt32 = 120, monthlyCallCap: UInt32 = 2500,
        maxResponseBytes: Int = 8_388_608, maxOutputTokens: UInt32 = 65_536,
        triagePromptMaxBytes: Int = 400_000, triageHistLimitPerChat: Int = 50,
        triageNewEventsPerGroup: Int = 100, timeoutSec: UInt64 = 180,
        allowInsecureLocalTest: Bool = false
    ) {
        self.baseUrl = baseUrl; self.defaultModel = defaultModel
        self._taskModels = .init(wrappedValue: taskModels); self._dailyCallCap = .init(wrappedValue: dailyCallCap)
        self._monthlyCallCap = .init(wrappedValue: monthlyCallCap)
        self._maxResponseBytes = .init(wrappedValue: maxResponseBytes)
        self._maxOutputTokens = .init(wrappedValue: maxOutputTokens)
        self._triagePromptMaxBytes = .init(wrappedValue: triagePromptMaxBytes)
        self._triageHistLimitPerChat = .init(wrappedValue: triageHistLimitPerChat)
        self._triageNewEventsPerGroup = .init(wrappedValue: triageNewEventsPerGroup)
        self._timeoutSec = .init(wrappedValue: timeoutSec)
        self._allowInsecureLocalTest = .init(wrappedValue: allowInsecureLocalTest)
    }
}

public struct TaskConfig: Codable, Sendable, Equatable {
    @Defaulted<CodableDefault.False> public var enabled: Bool
    @Defaulted<CodableDefault.TaskIntervalSec> public var intervalSec: UInt64
    @Defaulted<CodableDefault.TaskTimeoutSec> public var timeoutSec: UInt64
    @Defaulted<CodableDefault.True> public var dryRun: Bool

    enum CodingKeys: String, CodingKey {
        case enabled, intervalSec = "interval_sec", timeoutSec = "timeout_sec", dryRun = "dry_run"
    }

    public init(enabled: Bool = false, intervalSec: UInt64 = 900, timeoutSec: UInt64 = 120, dryRun: Bool = true) {
        self._enabled = .init(wrappedValue: enabled); self._intervalSec = .init(wrappedValue: intervalSec)
        self._timeoutSec = .init(wrappedValue: timeoutSec); self._dryRun = .init(wrappedValue: dryRun)
    }
}

public struct ChannelsConfig: Codable, Sendable, Equatable, DefaultInitializable {
    @Defaulted<CodableDefault.DefaultInit<WechatChannelConfig>> public var wechat: WechatChannelConfig
    @Defaulted<CodableDefault.DefaultInit<WhatsappChannelConfig>> public var whatsapp: WhatsappChannelConfig
    @Defaulted<CodableDefault.DefaultInit<FeishuChannelConfig>> public var feishu: FeishuChannelConfig
    @Defaulted<CodableDefault.DefaultInit<DevChannelConfig>> public var dev: DevChannelConfig
    @Defaulted<CodableDefault.DefaultInit<InvoiceChannelConfig>> public var invoice: InvoiceChannelConfig
    @Defaulted<CodableDefault.DefaultInit<VoiceChannelConfig>> public var voice: VoiceChannelConfig
    @Defaulted<CodableDefault.DefaultInit<IntegrationsConfig>> public var integrations: IntegrationsConfig

    public static func makeDefault() -> Self { Self() }

    public init(
        wechat: WechatChannelConfig = WechatChannelConfig(), whatsapp: WhatsappChannelConfig = WhatsappChannelConfig(),
        feishu: FeishuChannelConfig = FeishuChannelConfig(), dev: DevChannelConfig = DevChannelConfig(),
        invoice: InvoiceChannelConfig = InvoiceChannelConfig(), voice: VoiceChannelConfig = VoiceChannelConfig(),
        integrations: IntegrationsConfig = IntegrationsConfig()
    ) {
        self._wechat = .init(wrappedValue: wechat); self._whatsapp = .init(wrappedValue: whatsapp)
        self._feishu = .init(wrappedValue: feishu); self._dev = .init(wrappedValue: dev)
        self._invoice = .init(wrappedValue: invoice); self._voice = .init(wrappedValue: voice)
        self._integrations = .init(wrappedValue: integrations)
    }
}

public struct WechatChannelConfig: Codable, Sendable, Equatable, DefaultInitializable {
    @Defaulted<CodableDefault.EmptyString> public var mcpUrl: String
    @Defaulted<CodableDefault.EmptyArray<String>> public var wave1ChatIds: [String]
    @Defaulted<CodableDefault.EmptyArray<String>> public var wave2ChatIds: [String]
    @Defaulted<CodableDefault.EmptyArray<String>> public var wave3ChatIds: [String]
    @Defaulted<CodableDefault.EmptyArray<String>> public var excludedChatIds: [String]
    @Defaulted<CodableDefault.EmptyArray<String>> public var excludedNames: [String]
    @Defaulted<CodableDefault.EmptyArray<String>> public var whitelistDmIds: [String]
    @Defaulted<CodableDefault.EmptyArray<String>> public var excludedTags: [String]
    @Defaulted<CodableDefault.EmptyArray<String>> public var p0Keywords: [String]
    @Defaulted<CodableDefault.EmptyArray<String>> public var p1Keywords: [String]
    @Defaulted<CodableDefault.EmptyArray<String>> public var attachmentKeywords: [String]

    enum CodingKeys: String, CodingKey {
        case mcpUrl = "mcp_url", wave1ChatIds = "wave1_chat_ids", wave2ChatIds = "wave2_chat_ids"
        case wave3ChatIds = "wave3_chat_ids", excludedChatIds = "excluded_chat_ids", excludedNames = "excluded_names"
        case whitelistDmIds = "whitelist_dm_ids", excludedTags = "excluded_tags"
        case p0Keywords = "p0_keywords", p1Keywords = "p1_keywords", attachmentKeywords = "attachment_keywords"
    }

    public static func makeDefault() -> Self { Self() }

    public init(
        mcpUrl: String = "", wave1ChatIds: [String] = [], wave2ChatIds: [String] = [], wave3ChatIds: [String] = [],
        excludedChatIds: [String] = [], excludedNames: [String] = [], whitelistDmIds: [String] = [],
        excludedTags: [String] = [], p0Keywords: [String] = [], p1Keywords: [String] = [], attachmentKeywords: [String] = []
    ) {
        self._mcpUrl = .init(wrappedValue: mcpUrl); self._wave1ChatIds = .init(wrappedValue: wave1ChatIds)
        self._wave2ChatIds = .init(wrappedValue: wave2ChatIds); self._wave3ChatIds = .init(wrappedValue: wave3ChatIds)
        self._excludedChatIds = .init(wrappedValue: excludedChatIds); self._excludedNames = .init(wrappedValue: excludedNames)
        self._whitelistDmIds = .init(wrappedValue: whitelistDmIds); self._excludedTags = .init(wrappedValue: excludedTags)
        self._p0Keywords = .init(wrappedValue: p0Keywords); self._p1Keywords = .init(wrappedValue: p1Keywords)
        self._attachmentKeywords = .init(wrappedValue: attachmentKeywords)
    }
}

public struct WhatsappChannelConfig: Codable, Sendable, Equatable, DefaultInitializable {
    @Defaulted<CodableDefault.EmptyString> public var dbPath: String
    @Defaulted<CodableDefault.EmptyArray<String>> public var whitelistJids: [String]
    @Defaulted<CodableDefault.Batch500> public var maxBatchRows: Int

    enum CodingKeys: String, CodingKey {
        case dbPath = "db_path", whitelistJids = "whitelist_jids", maxBatchRows = "max_batch_rows"
    }

    public static func makeDefault() -> Self { Self() }

    public init(dbPath: String = "", whitelistJids: [String] = [], maxBatchRows: Int = 500) {
        self._dbPath = .init(wrappedValue: dbPath); self._whitelistJids = .init(wrappedValue: whitelistJids)
        self._maxBatchRows = .init(wrappedValue: maxBatchRows)
    }
}

public enum FeishuTransportMode: String, Codable, Sendable, Equatable, CaseIterable, Identifiable {
    case larkCli = "lark_cli"
    case directApi = "direct_api"

    public var id: String { rawValue }

    public var displayName: String {
        switch self {
        case .larkCli: return "lark-cli 模式"
        case .directApi: return "原生直连模式"
        }
    }
}

public struct FeishuOAuthStatusSummary: Codable, Sendable, Equatable {
    @Defaulted<CodableDefault.False> public var hasAppSecret: Bool
    @Defaulted<CodableDefault.False> public var authorized: Bool
    @Defaulted<CodableDefault.EmptyString> public var status: String
    @Defaulted<CodableDefault.EmptyString> public var userOpenId: String
    @Defaulted<CodableDefault.EmptyString> public var scope: String
    @Defaulted<CodableDefault.EmptyString> public var accessExpiresAt: String
    @Defaulted<CodableDefault.EmptyString> public var refreshExpiresAt: String
    @Defaulted<CodableDefault.ZeroInt> public var refreshDaysLeft: Int
    @Defaulted<CodableDefault.EmptyString> public var error: String

    enum CodingKeys: String, CodingKey {
        case hasAppSecret = "has_app_secret"
        case authorized
        case status
        case userOpenId = "user_open_id"
        case scope
        case accessExpiresAt = "access_expires_at"
        case refreshExpiresAt = "refresh_expires_at"
        case refreshDaysLeft = "refresh_days_left"
        case error
    }

    public init(
        hasAppSecret: Bool = false, authorized: Bool = false, status: String = "",
        userOpenId: String = "", scope: String = "", accessExpiresAt: String = "",
        refreshExpiresAt: String = "", refreshDaysLeft: Int = 0, error: String = ""
    ) {
        self._hasAppSecret = .init(wrappedValue: hasAppSecret)
        self._authorized = .init(wrappedValue: authorized)
        self._status = .init(wrappedValue: status)
        self._userOpenId = .init(wrappedValue: userOpenId)
        self._scope = .init(wrappedValue: scope)
        self._accessExpiresAt = .init(wrappedValue: accessExpiresAt)
        self._refreshExpiresAt = .init(wrappedValue: refreshExpiresAt)
        self._refreshDaysLeft = .init(wrappedValue: refreshDaysLeft)
        self._error = .init(wrappedValue: error)
    }
}

public struct FeishuAuthStatusResponse: Codable, Sendable, Equatable {
    @Defaulted<CodableDefault.EmptyString> public var transportMode: String
    @Defaulted<CodableDefault.EmptyString> public var botAppId: String
    @Defaulted<CodableDefault.False> public var authInFlight: Bool
    public var oauth: FeishuOAuthStatusSummary

    enum CodingKeys: String, CodingKey {
        case transportMode = "transport_mode"
        case botAppId = "bot_app_id"
        case authInFlight = "auth_in_flight"
        case oauth
    }

    public init(
        transportMode: String = "lark_cli", botAppId: String = "",
        authInFlight: Bool = false, oauth: FeishuOAuthStatusSummary = FeishuOAuthStatusSummary()
    ) {
        self._transportMode = .init(wrappedValue: transportMode)
        self._botAppId = .init(wrappedValue: botAppId)
        self._authInFlight = .init(wrappedValue: authInFlight)
        self.oauth = oauth
    }
}

public struct FeishuDeviceAuthStartResponse: Codable, Sendable, Equatable {
    @Defaulted<CodableDefault.EmptyString> public var userCode: String
    @Defaulted<CodableDefault.EmptyString> public var verificationUri: String
    @Defaulted<CodableDefault.EmptyString> public var verificationUriComplete: String
    @Defaulted<CodableDefault.ZeroInt> public var expiresIn: Int
    @Defaulted<CodableDefault.ZeroInt> public var interval: Int

    enum CodingKeys: String, CodingKey {
        case userCode = "user_code"
        case verificationUri = "verification_uri"
        case verificationUriComplete = "verification_uri_complete"
        case expiresIn = "expires_in"
        case interval
    }

    public init(
        userCode: String = "", verificationUri: String = "",
        verificationUriComplete: String = "", expiresIn: Int = 240, interval: Int = 5
    ) {
        self._userCode = .init(wrappedValue: userCode)
        self._verificationUri = .init(wrappedValue: verificationUri)
        self._verificationUriComplete = .init(wrappedValue: verificationUriComplete)
        self._expiresIn = .init(wrappedValue: expiresIn)
        self._interval = .init(wrappedValue: interval)
    }
}

public struct FeishuChatListEntry: Codable, Sendable, Equatable {
    @Defaulted<CodableDefault.EmptyString> public var chatId: String
    @Defaulted<CodableDefault.EmptyString> public var name: String
    @Defaulted<CodableDefault.EmptyString> public var chatMode: String
    @Defaulted<CodableDefault.EmptyString> public var chatType: String
    @Defaulted<CodableDefault.False> public var external: Bool

    enum CodingKeys: String, CodingKey {
        case chatId = "chat_id", name, chatMode = "chat_mode", chatType = "chat_type", external
    }

    public init(chatId: String = "", name: String = "", chatMode: String = "", chatType: String = "", external: Bool = false) {
        self._chatId = .init(wrappedValue: chatId)
        self._name = .init(wrappedValue: name)
        self._chatMode = .init(wrappedValue: chatMode)
        self._chatType = .init(wrappedValue: chatType)
        self._external = .init(wrappedValue: external)
    }
}

public struct FeishuChannelConfig: Codable, Sendable, Equatable, DefaultInitializable {
    public var transportMode: FeishuTransportMode
    @Defaulted<CodableDefault.EmptyString> public var botAppId: String
    @Defaulted<CodableDefault.EmptyString> public var userOpenId: String
    @Defaulted<CodableDefault.EmptyArray<String>> public var internalMailDomains: [String]
    @Defaulted<CodableDefault.EmptyArray<String>> public var publicMailboxes: [String]
    @Defaulted<CodableDefault.EmptyString> public var selfEmail: String
    @Defaulted<CodableDefault.EmptyArray<String>> public var externalChatIds: [String]
    @Defaulted<CodableDefault.EmptyArray<String>> public var monitoredChatIds: [String]
    @Defaulted<CodableDefault.EmptyString> public var mdmChatId: String
    @Defaulted<CodableDefault.EmptyArray<String>> public var p0Keywords: [String]
    @Defaulted<CodableDefault.EmptyArray<String>> public var p1Keywords: [String]

    enum CodingKeys: String, CodingKey {
        case transportMode = "transport_mode"
        case botAppId = "bot_app_id", userOpenId = "user_open_id", internalMailDomains = "internal_mail_domains"
        case publicMailboxes = "public_mailboxes", selfEmail = "self_email"
        case externalChatIds = "external_chat_ids", monitoredChatIds = "monitored_chat_ids", mdmChatId = "mdm_chat_id"
        case p0Keywords = "p0_keywords", p1Keywords = "p1_keywords"
    }

    public static func makeDefault() -> Self { Self() }

    public init(
        transportMode: FeishuTransportMode = .larkCli,
        botAppId: String = "", userOpenId: String = "", internalMailDomains: [String] = [],
        publicMailboxes: [String] = [], selfEmail: String = "",
        externalChatIds: [String] = [], monitoredChatIds: [String] = [], mdmChatId: String = "",
        p0Keywords: [String] = [], p1Keywords: [String] = []
    ) {
        self.transportMode = transportMode
        self._botAppId = .init(wrappedValue: botAppId); self._userOpenId = .init(wrappedValue: userOpenId)
        self._internalMailDomains = .init(wrappedValue: internalMailDomains)
        self._publicMailboxes = .init(wrappedValue: publicMailboxes)
        self._selfEmail = .init(wrappedValue: selfEmail)
        self._externalChatIds = .init(wrappedValue: externalChatIds)
        self._monitoredChatIds = .init(wrappedValue: monitoredChatIds); self._mdmChatId = .init(wrappedValue: mdmChatId)
        self._p0Keywords = .init(wrappedValue: p0Keywords); self._p1Keywords = .init(wrappedValue: p1Keywords)
    }

    /// Strict decoder (F17): absent `transport_mode` defaults to `.larkCli`; explicit `null` or invalid string fails closed.
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        if c.contains(.transportMode) {
            if try c.decodeNil(forKey: .transportMode) {
                throw DecodingError.valueNotFound(
                    FeishuTransportMode.self,
                    DecodingError.Context(codingPath: c.codingPath + [CodingKeys.transportMode], debugDescription: "channels.feishu.transport_mode must not be null")
                )
            }
            self.transportMode = try c.decode(FeishuTransportMode.self, forKey: .transportMode)
        } else {
            self.transportMode = .larkCli
        }
        self._botAppId = try c.decodeIfPresent(Defaulted<CodableDefault.EmptyString>.self, forKey: .botAppId) ?? .init(wrappedValue: "")
        self._userOpenId = try c.decodeIfPresent(Defaulted<CodableDefault.EmptyString>.self, forKey: .userOpenId) ?? .init(wrappedValue: "")
        self._internalMailDomains = try c.decodeIfPresent(Defaulted<CodableDefault.EmptyArray<String>>.self, forKey: .internalMailDomains) ?? .init(wrappedValue: [])
        self._publicMailboxes = try c.decodeIfPresent(Defaulted<CodableDefault.EmptyArray<String>>.self, forKey: .publicMailboxes) ?? .init(wrappedValue: [])
        self._selfEmail = try c.decodeIfPresent(Defaulted<CodableDefault.EmptyString>.self, forKey: .selfEmail) ?? .init(wrappedValue: "")
        self._externalChatIds = try c.decodeIfPresent(Defaulted<CodableDefault.EmptyArray<String>>.self, forKey: .externalChatIds) ?? .init(wrappedValue: [])
        self._monitoredChatIds = try c.decodeIfPresent(Defaulted<CodableDefault.EmptyArray<String>>.self, forKey: .monitoredChatIds) ?? .init(wrappedValue: [])
        self._mdmChatId = try c.decodeIfPresent(Defaulted<CodableDefault.EmptyString>.self, forKey: .mdmChatId) ?? .init(wrappedValue: "")
        self._p0Keywords = try c.decodeIfPresent(Defaulted<CodableDefault.EmptyArray<String>>.self, forKey: .p0Keywords) ?? .init(wrappedValue: [])
        self._p1Keywords = try c.decodeIfPresent(Defaulted<CodableDefault.EmptyArray<String>>.self, forKey: .p1Keywords) ?? .init(wrappedValue: [])
    }
}

public struct DevChannelConfig: Codable, Sendable, Equatable, DefaultInitializable {
    @Defaulted<CodableDefault.EmptyArray<String>> public var githubOrgs: [String]
    @Defaulted<CodableDefault.EmptyArray<String>> public var githubUsers: [String]
    @Defaulted<CodableDefault.EmptyArray<String>> public var githubRepos: [String]
    @Defaulted<CodableDefault.False> public var includeParticipating: Bool
    @Defaulted<CodableDefault.EmptyArray<String>> public var localGitRoots: [String]
    @Defaulted<CodableDefault.LocalGitMaxDepth> public var localGitMaxDepth: Int
    @Defaulted<CodableDefault.EmptyArray<String>> public var localGitExcludeDirs: [String]
    @Defaulted<CodableDefault.EmptyString> public var projectsDocPath: String
    @Defaulted<CodableDefault.False> public var ignoreCiActivity: Bool

    enum CodingKeys: String, CodingKey {
        case githubOrgs = "github_orgs", githubUsers = "github_users", githubRepos = "github_repos"
        case includeParticipating = "include_participating"
        case localGitRoots = "local_git_roots", localGitMaxDepth = "local_git_max_depth"
        case localGitExcludeDirs = "local_git_exclude_dirs"
        case projectsDocPath = "projects_doc_path", ignoreCiActivity = "ignore_ci_activity"
    }

    public static func makeDefault() -> Self { Self() }

    public init(
        githubOrgs: [String] = [], githubUsers: [String] = [], githubRepos: [String] = [], includeParticipating: Bool = false,
        localGitRoots: [String] = [], localGitMaxDepth: Int = 4, localGitExcludeDirs: [String] = [],
        projectsDocPath: String = "", ignoreCiActivity: Bool = false
    ) {
        self._githubOrgs = .init(wrappedValue: githubOrgs); self._githubUsers = .init(wrappedValue: githubUsers)
        self._githubRepos = .init(wrappedValue: githubRepos)
        self._includeParticipating = .init(wrappedValue: includeParticipating)
        self._localGitRoots = .init(wrappedValue: localGitRoots)
        self._localGitMaxDepth = .init(wrappedValue: localGitMaxDepth)
        self._localGitExcludeDirs = .init(wrappedValue: localGitExcludeDirs)
        self._projectsDocPath = .init(wrappedValue: projectsDocPath)
        self._ignoreCiActivity = .init(wrappedValue: ignoreCiActivity)
    }
}

public struct InvoiceWidgetsConfig: Codable, Sendable, Equatable, DefaultInitializable {
    @Defaulted<CodableDefault.EmptyString> public var expenseType: String
    @Defaulted<CodableDefault.EmptyString> public var expenseContent: String
    @Defaulted<CodableDefault.EmptyString> public var summary: String
    @Defaulted<CodableDefault.EmptyString> public var details: String
    @Defaulted<CodableDefault.EmptyString> public var attachment: String

    enum CodingKeys: String, CodingKey {
        case expenseType = "expense_type", expenseContent = "expense_content", summary, details, attachment
    }

    public static func makeDefault() -> Self { Self() }

    public init(
        expenseType: String = "", expenseContent: String = "", summary: String = "",
        details: String = "", attachment: String = ""
    ) {
        self._expenseType = .init(wrappedValue: expenseType); self._expenseContent = .init(wrappedValue: expenseContent)
        self._summary = .init(wrappedValue: summary); self._details = .init(wrappedValue: details)
        self._attachment = .init(wrappedValue: attachment)
    }
}

public struct InvoiceChannelConfig: Codable, Sendable, Equatable, DefaultInitializable {
    @Defaulted<CodableDefault.EmptyString> public var chatId: String
    @Defaulted<CodableDefault.EmptyString> public var rootDir: String
    @Defaulted<CodableDefault.EmptyString> public var ledgerFilename: String
    @Defaulted<CodableDefault.EmptyString> public var expectedBuyerName: String
    @Defaulted<CodableDefault.EmptyString> public var expectedBuyerTaxId: String
    @Defaulted<CodableDefault.EmptyString> public var approvalCode: String
    @Defaulted<CodableDefault.DefaultInit<InvoiceWidgetsConfig>> public var widgets: InvoiceWidgetsConfig
    @Defaulted<CodableDefault.ArchiveDepth> public var maxArchiveDepth: Int
    @Defaulted<CodableDefault.ExtractBytes> public var maxExtractBytes: Int
    @Defaulted<CodableDefault.Batch500> public var maxArchiveEntries: Int
    @Defaulted<CodableDefault.EmptyArray<String>> public var expenseTypeOptions: [String]
    @Defaulted<CodableDefault.EmptyArray<String>> public var expenseContentOptions: [String]
    @Defaulted<CodableDefault.EmptyArray<String>> public var paymentMethodOptions: [String]
    @Defaulted<CodableDefault.EmptyArray<String>> public var offsetFolderOptions: [String]
    @Defaulted<CodableDefault.False> public var allowWechatDownload: Bool

    enum CodingKeys: String, CodingKey {
        case chatId = "chat_id", rootDir = "root_dir", ledgerFilename = "ledger_filename"
        case expectedBuyerName = "expected_buyer_name", expectedBuyerTaxId = "expected_buyer_tax_id"
        case approvalCode = "approval_code", widgets
        case maxArchiveDepth = "max_archive_depth", maxExtractBytes = "max_extract_bytes"
        case maxArchiveEntries = "max_archive_entries"
        case expenseTypeOptions = "expense_type_options"
        case expenseContentOptions = "expense_content_options"
        case paymentMethodOptions = "payment_method_options"
        case offsetFolderOptions = "offset_folder_options"
        case allowWechatDownload = "allow_wechat_download"
    }

    public static func makeDefault() -> Self { Self() }

    public init(
        chatId: String = "", rootDir: String = "", ledgerFilename: String = "", expectedBuyerName: String = "",
        expectedBuyerTaxId: String = "", approvalCode: String = "", widgets: InvoiceWidgetsConfig = InvoiceWidgetsConfig(),
        maxArchiveDepth: Int = 2, maxExtractBytes: Int = 31_457_280, maxArchiveEntries: Int = 500,
        expenseTypeOptions: [String] = [], expenseContentOptions: [String] = [],
        paymentMethodOptions: [String] = [], offsetFolderOptions: [String] = [],
        allowWechatDownload: Bool = false
    ) {
        self._chatId = .init(wrappedValue: chatId); self._rootDir = .init(wrappedValue: rootDir)
        self._ledgerFilename = .init(wrappedValue: ledgerFilename)
        self._expectedBuyerName = .init(wrappedValue: expectedBuyerName)
        self._expectedBuyerTaxId = .init(wrappedValue: expectedBuyerTaxId)
        self._approvalCode = .init(wrappedValue: approvalCode); self._widgets = .init(wrappedValue: widgets)
        self._maxArchiveDepth = .init(wrappedValue: maxArchiveDepth)
        self._maxExtractBytes = .init(wrappedValue: maxExtractBytes)
        self._maxArchiveEntries = .init(wrappedValue: maxArchiveEntries)
        self._expenseTypeOptions = .init(wrappedValue: expenseTypeOptions)
        self._expenseContentOptions = .init(wrappedValue: expenseContentOptions)
        self._paymentMethodOptions = .init(wrappedValue: paymentMethodOptions)
        self._offsetFolderOptions = .init(wrappedValue: offsetFolderOptions)
        self._allowWechatDownload = .init(wrappedValue: allowWechatDownload)
    }
}

public struct VoiceChannelConfig: Codable, Sendable, Equatable, DefaultInitializable {
    @Defaulted<CodableDefault.VoiceEngine> public var engine: String
    @Defaulted<CodableDefault.VoiceLanguage> public var language: String
    @Defaulted<CodableDefault.True> public var priorityFeishuMinutes: Bool
    @Defaulted<CodableDefault.SenseVoiceModelDir> public var senseVoiceModelDir: String
    @Defaulted<CodableDefault.EmptyString> public var whisperModelPath: String
    @Defaulted<CodableDefault.True> public var diarizationEnabled: Bool
    @Defaulted<CodableDefault.SegmentationModelPath> public var segmentationModelPath: String
    @Defaulted<CodableDefault.SpeakerEmbeddingModelPath> public var speakerEmbeddingModelPath: String
    @Defaulted<CodableDefault.VoiceprintMatchThreshold> public var voiceprintMatchThreshold: Double
    @Defaulted<CodableDefault.HotwordReplaceThreshold> public var hotwordReplaceThreshold: Double
    @Defaulted<CodableDefault.HotwordHintThreshold> public var hotwordHintThreshold: Double
    @Defaulted<CodableDefault.EmptyArray<String>> public var hotwordBlacklist: [String]
    @Defaulted<CodableDefault.EmptyDict<String, [String]>> public var hotwordAliases: [String: [String]]
    @Defaulted<CodableDefault.EmptyString> public var hotwordsPrompt: String
    @Defaulted<CodableDefault.SegmentThreshold> public var segmentThresholdSec: Int
    @Defaulted<CodableDefault.ShortSec> public var shortThresholdSec: Int
    @Defaulted<CodableDefault.ShortChars> public var shortThresholdChars: Int
    @Defaulted<CodableDefault.EmptyArray<String>> public var sensitiveKeywords: [String]
    @Defaulted<CodableDefault.EmptyArray<String>> public var excludedTopics: [String]

    enum CodingKeys: String, CodingKey {
        case engine, language
        case priorityFeishuMinutes = "priority_feishu_minutes"
        case senseVoiceModelDir = "sense_voice_model_dir"
        case whisperModelPath = "whisper_model_path"
        case diarizationEnabled = "diarization_enabled"
        case segmentationModelPath = "segmentation_model_path"
        case speakerEmbeddingModelPath = "speaker_embedding_model_path"
        case voiceprintMatchThreshold = "voiceprint_match_threshold"
        case hotwordReplaceThreshold = "hotword_replace_threshold"
        case hotwordHintThreshold = "hotword_hint_threshold"
        case hotwordBlacklist = "hotword_blacklist"
        case hotwordAliases = "hotword_aliases"
        case hotwordsPrompt = "hotwords_prompt"
        case segmentThresholdSec = "segment_threshold_sec", shortThresholdSec = "short_threshold_sec"
        case shortThresholdChars = "short_threshold_chars", sensitiveKeywords = "sensitive_keywords"
        case excludedTopics = "excluded_topics"
    }

    public static func makeDefault() -> Self { Self() }

    public init(
        engine: String = "sense_voice",
        language: String = "auto",
        priorityFeishuMinutes: Bool = true,
        senseVoiceModelDir: String = "$ASSISTANT_HOME/models/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2025-09-09",
        whisperModelPath: String = "",
        diarizationEnabled: Bool = true,
        segmentationModelPath: String = "$ASSISTANT_HOME/models/sherpa-onnx-pyannote-segmentation-3-0/model.int8.onnx",
        speakerEmbeddingModelPath: String = "$ASSISTANT_HOME/models/3dspeaker_speech_campplus_sv_zh_en_16k-common_advanced.onnx",
        voiceprintMatchThreshold: Double = 0.62,
        hotwordReplaceThreshold: Double = 0.85,
        hotwordHintThreshold: Double = 0.60,
        hotwordBlacklist: [String] = [],
        hotwordAliases: [String: [String]] = [:],
        hotwordsPrompt: String = "", segmentThresholdSec: Int = 1800,
        shortThresholdSec: Int = 60, shortThresholdChars: Int = 150,
        sensitiveKeywords: [String] = [], excludedTopics: [String] = []
    ) {
        self._engine = .init(wrappedValue: engine)
        self._language = .init(wrappedValue: language)
        self._priorityFeishuMinutes = .init(wrappedValue: priorityFeishuMinutes)
        self._senseVoiceModelDir = .init(wrappedValue: senseVoiceModelDir)
        self._whisperModelPath = .init(wrappedValue: whisperModelPath)
        self._diarizationEnabled = .init(wrappedValue: diarizationEnabled)
        self._segmentationModelPath = .init(wrappedValue: segmentationModelPath)
        self._speakerEmbeddingModelPath = .init(wrappedValue: speakerEmbeddingModelPath)
        self._voiceprintMatchThreshold = .init(wrappedValue: voiceprintMatchThreshold)
        self._hotwordReplaceThreshold = .init(wrappedValue: hotwordReplaceThreshold)
        self._hotwordHintThreshold = .init(wrappedValue: hotwordHintThreshold)
        self._hotwordBlacklist = .init(wrappedValue: hotwordBlacklist)
        self._hotwordAliases = .init(wrappedValue: hotwordAliases)
        self._hotwordsPrompt = .init(wrappedValue: hotwordsPrompt)
        self._segmentThresholdSec = .init(wrappedValue: segmentThresholdSec)
        self._shortThresholdSec = .init(wrappedValue: shortThresholdSec)
        self._shortThresholdChars = .init(wrappedValue: shortThresholdChars)
        self._sensitiveKeywords = .init(wrappedValue: sensitiveKeywords)
        self._excludedTopics = .init(wrappedValue: excludedTopics)
    }
}

public struct IntegrationsConfig: Codable, Sendable, Equatable, DefaultInitializable {
    @Defaulted<CodableDefault.SwiftHelperBin> public var swiftHelperBin: String
    @Defaulted<CodableDefault.PythonBin> public var pythonBin: String
    @Defaulted<CodableDefault.LarkCliBin> public var larkCliBin: String
    @Defaulted<CodableDefault.GhBin> public var ghBin: String
    @Defaulted<CodableDefault.FfmpegBin> public var ffmpegBin: String
    @Defaulted<CodableDefault.WhisperCliBin> public var whisperCliBin: String
    @Defaulted<CodableDefault.SherpaOnnxBinDir> public var sherpaOnnxBinDir: String

    enum CodingKeys: String, CodingKey {
        case swiftHelperBin = "swift_helper_bin", pythonBin = "python_bin", larkCliBin = "lark_cli_bin"
        case ghBin = "gh_bin", ffmpegBin = "ffmpeg_bin", whisperCliBin = "whisper_cli_bin"
        case sherpaOnnxBinDir = "sherpa_onnx_bin_dir"
    }

    public static func makeDefault() -> Self { Self() }

    public init(
        swiftHelperBin: String = "workbench-helper", pythonBin: String = "python3", larkCliBin: String = "lark-cli",
        ghBin: String = "gh", ffmpegBin: String = "ffmpeg", whisperCliBin: String = "whisper-cli",
        sherpaOnnxBinDir: String = "$ASSISTANT_HOME/sherpa-onnx/bin"
    ) {
        self._swiftHelperBin = .init(wrappedValue: swiftHelperBin); self._pythonBin = .init(wrappedValue: pythonBin)
        self._larkCliBin = .init(wrappedValue: larkCliBin); self._ghBin = .init(wrappedValue: ghBin)
        self._ffmpegBin = .init(wrappedValue: ffmpegBin); self._whisperCliBin = .init(wrappedValue: whisperCliBin)
        self._sherpaOnnxBinDir = .init(wrappedValue: sherpaOnnxBinDir)
    }
}

public struct GroupsConfig: Codable, Sendable, Equatable, DefaultInitializable {
    @Defaulted<CodableDefault.EmptyDict<String, [String]>> public var g1Products: [String: [String]]
    @Defaulted<CodableDefault.EmptyArray<String>> public var g2Supply: [String]
    @Defaulted<CodableDefault.EmptyArray<String>> public var g3Customers: [String]
    @Defaulted<CodableDefault.EmptyArray<String>> public var g4Mgmt: [String]
    @Defaulted<CodableDefault.EmptyArray<String>> public var g5Invoice: [String]

    enum CodingKeys: String, CodingKey {
        case g1Products = "g1_products", g2Supply = "g2_supply", g3Customers = "g3_customers"
        case g4Mgmt = "g4_mgmt", g5Invoice = "g5_invoice"
    }

    public static func makeDefault() -> Self { Self() }

    public init(
        g1Products: [String: [String]] = [:], g2Supply: [String] = [], g3Customers: [String] = [],
        g4Mgmt: [String] = [], g5Invoice: [String] = []
    ) {
        self._g1Products = .init(wrappedValue: g1Products); self._g2Supply = .init(wrappedValue: g2Supply)
        self._g3Customers = .init(wrappedValue: g3Customers); self._g4Mgmt = .init(wrappedValue: g4Mgmt)
        self._g5Invoice = .init(wrappedValue: g5Invoice)
    }
}

public struct PersonaConfig: Codable, Sendable, Equatable, DefaultInitializable {
    @Defaulted<CodableDefault.True> public var enabled: Bool
    @Defaulted<CodableDefault.EvidenceThreshold> public var evidenceThreshold: UInt32
    @Defaulted<CodableDefault.EmptyDict<String, String>> public var audienceOverrides: [String: String]
    @Defaulted<CodableDefault.EmptyArray<String>> public var selfAliases: [String]

    enum CodingKeys: String, CodingKey {
        case enabled
        case evidenceThreshold = "evidence_threshold"
        case audienceOverrides = "audience_overrides"
        case selfAliases = "self_aliases"
    }

    public static func makeDefault() -> Self { Self() }

    public init(
        enabled: Bool = true,
        evidenceThreshold: UInt32 = 3,
        audienceOverrides: [String: String] = [:],
        selfAliases: [String] = []
    ) {
        self._enabled = .init(wrappedValue: enabled)
        self._evidenceThreshold = .init(wrappedValue: evidenceThreshold)
        self._audienceOverrides = .init(wrappedValue: audienceOverrides)
        self._selfAliases = .init(wrappedValue: selfAliases)
    }
}

public enum AudienceBucket: String, CaseIterable, Identifiable, Codable, Sendable {
    case internalTeam = "internal_team"
    case management = "management"
    case supplier = "supplier"
    case overseasClient = "overseas_client"
    case domesticClientSales = "domestic_client_sales"
    case all = "all"

    public var id: String { rawValue }

    public static let concreteCases: [AudienceBucket] = [
        .internalTeam, .management, .supplier, .overseasClient, .domesticClientSales
    ]

    public static let validOverrideBuckets: Set<String> = Set(concreteCases.map(\.rawValue))

    public var label: String {
        switch self {
        case .internalTeam: return "内部研发团队"
        case .management: return "管理层"
        case .supplier: return "供应商"
        case .overseasClient: return "海外客户"
        case .domesticClientSales: return "国内客户与商务"
        case .all: return "通用全部"
        }
    }

    public static func label(for raw: String) -> String {
        AudienceBucket(rawValue: raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased())?.label
            ?? (raw.isEmpty ? "通用全部" : raw)
    }
}

public enum ReportKind: String, CaseIterable, Identifiable, Sendable {
    case daily = "日报"
    case weekly = "周报"
    case monthly = "月报"

    public var id: String { rawValue }

    public var subdir: String {
        switch self {
        case .daily: return "daily"
        case .weekly: return "weekly"
        case .monthly: return "monthly"
        }
    }

    public var title: String {
        switch self {
        case .daily: return "今日晨报"
        case .weekly: return "本周周报"
        case .monthly: return "本月月报"
        }
    }
}

// MARK: - entities.json (aligned with examples/entities.example.json)

private func encodeDynamicFields(_ extra: [String: JSONValue], into c: inout KeyedEncodingContainer<DynamicCodingKey>) throws {
    for (kStr, val) in extra {
        if let k = DynamicCodingKey(stringValue: kStr) { try c.encode(val, forKey: k) }
    }
}

public struct ProductEntity: Codable, Sendable, Equatable, Identifiable {
    public var id: String { model }
    public var model: String
    public var aliases: [String]
    public var extraFields: [String: JSONValue]

    public init(model: String, aliases: [String] = [], extraFields: [String: JSONValue] = [:]) {
        self.model = model; self.aliases = aliases; self.extraFields = extraFields
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: DynamicCodingKey.self)
        var modelVal = "", aliasesVal: [String] = [], extra: [String: JSONValue] = [:]
        for key in c.allKeys {
            switch key.stringValue {
            case "model": modelVal = (try? c.decode(String.self, forKey: key)) ?? ""
            case "aliases": aliasesVal = (try? c.decode([String].self, forKey: key)) ?? []
            default: if let v = try? c.decode(JSONValue.self, forKey: key) { extra[key.stringValue] = v }
            }
        }
        self.model = modelVal; self.aliases = aliasesVal; self.extraFields = extra
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: DynamicCodingKey.self)
        if let k = DynamicCodingKey(stringValue: "model") { try c.encode(model, forKey: k) }
        if let k = DynamicCodingKey(stringValue: "aliases") { try c.encode(aliases, forKey: k) }
        try encodeDynamicFields(extraFields, into: &c)
    }
}

public struct ExcludedWorkScope: Codable, Sendable, Equatable, Identifiable {
    public var id: String { "\(scope)\u{0}\(owner)" }
    @Defaulted<CodableDefault.EmptyString> public var scope: String
    @Defaulted<CodableDefault.EmptyString> public var owner: String
    @Defaulted<CodableDefault.EmptyString> public var note: String

    public init(scope: String = "", owner: String = "", note: String = "") {
        self._scope = .init(wrappedValue: scope)
        self._owner = .init(wrappedValue: owner)
        self._note = .init(wrappedValue: note)
    }
}

public struct EntitiesConfig: Codable, Sendable, Equatable {
    public var company: String
    public var products: [ProductEntity]
    public var contacts: [[String: JSONValue]]
    public var excludedWorkScopes: [ExcludedWorkScope]
    public var extraFields: [String: JSONValue]

    public init(
        company: String = "", products: [ProductEntity] = [],
        contacts: [[String: JSONValue]] = [],
        excludedWorkScopes: [ExcludedWorkScope] = [],
        extraFields: [String: JSONValue] = [:]
    ) {
        self.company = company
        self.products = products
        self.contacts = contacts
        self.excludedWorkScopes = excludedWorkScopes
        self.extraFields = extraFields
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: DynamicCodingKey.self)
        var companyVal = "", productsVal: [ProductEntity] = [], contactsVal: [[String: JSONValue]] = []
        var excludedScopesVal: [ExcludedWorkScope] = []
        var extra: [String: JSONValue] = [:]
        for key in c.allKeys {
            switch key.stringValue {
            case "company": companyVal = (try? c.decode(String.self, forKey: key)) ?? ""
            case "products": productsVal = (try? c.decode([ProductEntity].self, forKey: key)) ?? []
            case "contacts": contactsVal = (try? c.decode([[String: JSONValue]].self, forKey: key)) ?? []
            case "excluded_work_scopes": excludedScopesVal = (try? c.decode([ExcludedWorkScope].self, forKey: key)) ?? []
            default: if let v = try? c.decode(JSONValue.self, forKey: key) { extra[key.stringValue] = v }
            }
        }
        self.company = companyVal
        self.products = productsVal
        self.contacts = contactsVal
        self.excludedWorkScopes = excludedScopesVal
        self.extraFields = extra
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: DynamicCodingKey.self)
        if let k = DynamicCodingKey(stringValue: "company") { try c.encode(company, forKey: k) }
        if let k = DynamicCodingKey(stringValue: "products") { try c.encode(products, forKey: k) }
        if let k = DynamicCodingKey(stringValue: "contacts") { try c.encode(contacts, forKey: k) }
        if let k = DynamicCodingKey(stringValue: "excluded_work_scopes") { try c.encode(excludedWorkScopes, forKey: k) }
        try encodeDynamicFields(extraFields, into: &c)
    }
}

// MARK: - health.json (§4.5)

public struct HealthSnapshot: Codable, Sendable, Equatable {
    @Defaulted<CodableDefault.OneInt> public var schemaVersion: Int
    @Defaulted<CodableDefault.EmptyString> public var updatedAt: String
    @Defaulted<CodableDefault.False> public var globalPaused: Bool
    @Defaulted<CodableDefault.True> public var networkOnline: Bool
    @Defaulted<CodableDefault.EmptyString> public var offlineSince: String
    @Defaulted<CodableDefault.EmptyDict<String, SourceHealth>> public var sources: [String: SourceHealth]
    @Defaulted<CodableDefault.DefaultInit<DaemonHealth>> public var daemon: DaemonHealth
    @Defaulted<CodableDefault.DefaultInit<ChecksHealth>> public var checks: ChecksHealth

    enum CodingKeys: String, CodingKey {
        case schemaVersion = "schema_version", updatedAt = "updated_at", globalPaused = "global_paused"
        case networkOnline = "network_online", offlineSince = "offline_since"
        case sources, daemon, checks
    }

    public init(
        schemaVersion: Int = 1, updatedAt: String = "", globalPaused: Bool = false,
        networkOnline: Bool = true, offlineSince: String = "",
        sources: [String: SourceHealth] = [:], daemon: DaemonHealth = DaemonHealth(),
        checks: ChecksHealth = ChecksHealth()
    ) {
        self._schemaVersion = .init(wrappedValue: schemaVersion); self._updatedAt = .init(wrappedValue: updatedAt)
        self._globalPaused = .init(wrappedValue: globalPaused)
        self._networkOnline = .init(wrappedValue: networkOnline); self._offlineSince = .init(wrappedValue: offlineSince)
        self._sources = .init(wrappedValue: sources)
        self._daemon = .init(wrappedValue: daemon); self._checks = .init(wrappedValue: checks)
    }
}

public struct SourceHealth: Codable, Sendable, Equatable {
    @Defaulted<CodableDefault.UnknownStatus> public var status: String
    @Defaulted<CodableDefault.EmptyString> public var latestEventAt: String
    @Defaulted<CodableDefault.EmptyString> public var sourceUpdatedAt: String
    @Defaulted<CodableDefault.EmptyString> public var lastOkFetchedAt: String
    @Defaulted<CodableDefault.EmptyString> public var lastErr: String
    @Defaulted<CodableDefault.ZeroInt> public var consecutiveFails: Int
    @Defaulted<CodableDefault.EmptyString> public var lastSample: String

    enum CodingKeys: String, CodingKey {
        case status, latestEventAt = "latest_event_at", sourceUpdatedAt = "source_updated_at"
        case lastOkFetchedAt = "last_ok_fetched_at", lastErr = "last_err"
        case consecutiveFails = "consecutive_fails", lastSample = "last_sample"
    }

    public init(
        status: String = "unknown", latestEventAt: String = "", sourceUpdatedAt: String = "",
        lastOkFetchedAt: String = "", lastErr: String = "", consecutiveFails: Int = 0, lastSample: String = ""
    ) {
        self._status = .init(wrappedValue: status); self._latestEventAt = .init(wrappedValue: latestEventAt)
        self._sourceUpdatedAt = .init(wrappedValue: sourceUpdatedAt)
        self._lastOkFetchedAt = .init(wrappedValue: lastOkFetchedAt); self._lastErr = .init(wrappedValue: lastErr)
        self._consecutiveFails = .init(wrappedValue: consecutiveFails); self._lastSample = .init(wrappedValue: lastSample)
    }
}

public struct DaemonHealth: Codable, Sendable, Equatable, DefaultInitializable {
    public var pid: Int?
    @Defaulted<CodableDefault.EmptyString> public var startedAt: String
    public var larkEventPid: Int?
    @Defaulted<CodableDefault.False> public var larkEventConnected: Bool
    @Defaulted<CodableDefault.EmptyDict<String, Bool>> public var larkEventSubscribers: [String: Bool]
    @Defaulted<CodableDefault.ZeroInt> public var larkEventUptimeSec: Int
    @Defaulted<CodableDefault.EmptyString> public var lastReconnectAt: String
    @Defaulted<CodableDefault.EmptyString> public var lastHeartbeatAt: String
    @Defaulted<CodableDefault.ZeroDouble> public var rssMb: Double
    @Defaulted<CodableDefault.ZeroInt> public var fdCount: Int

    enum CodingKeys: String, CodingKey {
        case pid, startedAt = "started_at", larkEventPid = "lark_event_pid"
        case larkEventConnected = "lark_event_connected"
        case larkEventSubscribers = "lark_event_subscribers"
        case larkEventUptimeSec = "lark_event_uptime_sec"
        case lastReconnectAt = "last_reconnect_at", lastHeartbeatAt = "last_heartbeat_at"
        case rssMb = "rss_mb", fdCount = "fd_count"
    }

    public static func makeDefault() -> Self { Self() }

    public init(
        pid: Int? = nil, startedAt: String = "", larkEventPid: Int? = nil,
        larkEventConnected: Bool = false, larkEventSubscribers: [String: Bool] = [:],
        larkEventUptimeSec: Int = 0,
        lastReconnectAt: String = "", lastHeartbeatAt: String = "",
        rssMb: Double = 0, fdCount: Int = 0
    ) {
        self.pid = pid; self._startedAt = .init(wrappedValue: startedAt); self.larkEventPid = larkEventPid
        self._larkEventConnected = .init(wrappedValue: larkEventConnected)
        self._larkEventSubscribers = .init(wrappedValue: larkEventSubscribers)
        self._larkEventUptimeSec = .init(wrappedValue: larkEventUptimeSec)
        self._lastReconnectAt = .init(wrappedValue: lastReconnectAt)
        self._lastHeartbeatAt = .init(wrappedValue: lastHeartbeatAt)
        self._rssMb = .init(wrappedValue: rssMb); self._fdCount = .init(wrappedValue: fdCount)
    }
}

public struct ChecksHealth: Codable, Sendable, Equatable, DefaultInitializable {
    @Defaulted<CodableDefault.False> public var tccWhatsappOk: Bool
    @Defaulted<CodableDefault.False> public var wechatMcpOk: Bool
    @Defaulted<CodableDefault.False> public var larkCliOk: Bool
    @Defaulted<CodableDefault.False> public var ghOk: Bool
    @Defaulted<CodableDefault.False> public var whisperModelOk: Bool
    @Defaulted<CodableDefault.EmptyString> public var scysLastUsedAt: String
    @Defaulted<CodableDefault.ZeroDouble> public var diskFreeGb: Double
    @Defaulted<CodableDefault.True> public var dbIntegrityOk: Bool
    @Defaulted<CodableDefault.EmptyString> public var feishuTransportMode: String
    @Defaulted<CodableDefault.False> public var feishuBotOk: Bool
    @Defaulted<CodableDefault.EmptyString> public var feishuUserOAuthStatus: String
    @Defaulted<CodableDefault.EmptyString> public var feishuUserOAuthExpiresAt: String
    @Defaulted<CodableDefault.EmptyString> public var feishuUserOAuthError: String

    enum CodingKeys: String, CodingKey {
        case tccWhatsappOk = "tcc_whatsapp_ok", wechatMcpOk = "wechat_mcp_ok", larkCliOk = "lark_cli_ok"
        case ghOk = "gh_ok", whisperModelOk = "whisper_model_ok", scysLastUsedAt = "scys_last_used_at"
        case diskFreeGb = "disk_free_gb", dbIntegrityOk = "db_integrity_ok"
        case feishuTransportMode = "feishu_transport_mode"
        case feishuBotOk = "feishu_bot_ok"
        case feishuUserOAuthStatus = "feishu_user_oauth_status"
        case feishuUserOAuthExpiresAt = "feishu_user_oauth_expires_at"
        case feishuUserOAuthError = "feishu_user_oauth_error"
    }

    public static func makeDefault() -> Self { Self() }

    public init(
        tccWhatsappOk: Bool = false, wechatMcpOk: Bool = false, larkCliOk: Bool = false, ghOk: Bool = false,
        whisperModelOk: Bool = false, scysLastUsedAt: String = "", diskFreeGb: Double = 0, dbIntegrityOk: Bool = true,
        feishuTransportMode: String = "", feishuBotOk: Bool = false,
        feishuUserOAuthStatus: String = "", feishuUserOAuthExpiresAt: String = "", feishuUserOAuthError: String = ""
    ) {
        self._tccWhatsappOk = .init(wrappedValue: tccWhatsappOk); self._wechatMcpOk = .init(wrappedValue: wechatMcpOk)
        self._larkCliOk = .init(wrappedValue: larkCliOk); self._ghOk = .init(wrappedValue: ghOk)
        self._whisperModelOk = .init(wrappedValue: whisperModelOk); self._scysLastUsedAt = .init(wrappedValue: scysLastUsedAt)
        self._diskFreeGb = .init(wrappedValue: diskFreeGb); self._dbIntegrityOk = .init(wrappedValue: dbIntegrityOk)
        self._feishuTransportMode = .init(wrappedValue: feishuTransportMode)
        self._feishuBotOk = .init(wrappedValue: feishuBotOk)
        self._feishuUserOAuthStatus = .init(wrappedValue: feishuUserOAuthStatus)
        self._feishuUserOAuthExpiresAt = .init(wrappedValue: feishuUserOAuthExpiresAt)
        self._feishuUserOAuthError = .init(wrappedValue: feishuUserOAuthError)
    }
}

// MARK: - SQLite assistant.db Records (§4.6)

public struct AssistantRun: Identifiable, Sendable, Equatable {
    public let id: Int64, taskId: String, startedAt: String, finishedAt: String
    public let durationMs: Int64, exitCode: Int, status: String, coverageRange: String
    public let fetchedCount: Int, insertedCount: Int, skippedCount: Int, redactedCount: Int
    public let llmCalls: Int, estTokens: Int, errorSummary: String

    public init(
        id: Int64, taskId: String, startedAt: String, finishedAt: String,
        durationMs: Int64, exitCode: Int, status: String, coverageRange: String,
        fetchedCount: Int, insertedCount: Int, skippedCount: Int, redactedCount: Int,
        llmCalls: Int, estTokens: Int, errorSummary: String
    ) {
        self.id = id; self.taskId = taskId; self.startedAt = startedAt; self.finishedAt = finishedAt
        self.durationMs = durationMs; self.exitCode = exitCode; self.status = status
        self.coverageRange = coverageRange; self.fetchedCount = fetchedCount; self.insertedCount = insertedCount
        self.skippedCount = skippedCount; self.redactedCount = redactedCount
        self.llmCalls = llmCalls; self.estTokens = estTokens; self.errorSummary = errorSummary
    }
}

public struct NotificationRecord: Identifiable, Sendable, Equatable {
    public let id: Int64, dedupKey: String, channel: String, priority: String, title: String
    public let bodySummary: String, openMessageId: String, status: String, createdAt: String, updatedAt: String

    public init(
        id: Int64, dedupKey: String, channel: String, priority: String, title: String,
        bodySummary: String, openMessageId: String, status: String, createdAt: String, updatedAt: String
    ) {
        self.id = id; self.dedupKey = dedupKey; self.channel = channel; self.priority = priority
        self.title = title; self.bodySummary = bodySummary; self.openMessageId = openMessageId
        self.status = status; self.createdAt = createdAt; self.updatedAt = updatedAt
    }
}

public struct PendingQueueItem: Identifiable, Sendable, Equatable {
    public let id: Int64, dedupKey: String, priority: String, title: String, payloadJson: String
    public let availableAfter: String, status: String, createdAt: String, updatedAt: String

    public init(
        id: Int64, dedupKey: String, priority: String, title: String, payloadJson: String,
        availableAfter: String, status: String, createdAt: String, updatedAt: String
    ) {
        self.id = id; self.dedupKey = dedupKey; self.priority = priority; self.title = title
        self.payloadJson = payloadJson; self.availableAfter = availableAfter; self.status = status
        self.createdAt = createdAt; self.updatedAt = updatedAt
    }
}

public struct InvoiceJobRecord: Identifiable, Sendable, Equatable {
    public let id: Int64, sourceSha256: String, itemIndex: Int, invoiceCode: String, invoiceNumber: String
    public let invoiceDate: String, docKind: String, reimburseMode: String?, expenseType: String, expenseContent: String
    public let buyerName: String, sellerName: String, amountCents: Int64?, currency: String, status: String
    public let approvalInstanceCode: String, errorMsg: String, createdAt: String, updatedAt: String

    public init(
        id: Int64, sourceSha256: String, itemIndex: Int, invoiceCode: String, invoiceNumber: String,
        invoiceDate: String, docKind: String, reimburseMode: String?, expenseType: String,
        expenseContent: String, buyerName: String, sellerName: String, amountCents: Int64?,
        currency: String, status: String, approvalInstanceCode: String, errorMsg: String,
        createdAt: String, updatedAt: String
    ) {
        self.id = id; self.sourceSha256 = sourceSha256; self.itemIndex = itemIndex
        self.invoiceCode = invoiceCode; self.invoiceNumber = invoiceNumber; self.invoiceDate = invoiceDate
        self.docKind = docKind; self.reimburseMode = reimburseMode; self.expenseType = expenseType
        self.expenseContent = expenseContent; self.buyerName = buyerName; self.sellerName = sellerName
        self.amountCents = amountCents; self.currency = currency; self.status = status
        self.approvalInstanceCode = approvalInstanceCode; self.errorMsg = errorMsg
        self.createdAt = createdAt; self.updatedAt = updatedAt
    }
}

public struct InvoiceSummaryCounts: Sendable, Equatable {
    public var totalActive: Int, pendingSubmit: Int, classifiedPending: Int, cardSent: Int, deferredLocked: Int

    public init(
        totalActive: Int = 0, pendingSubmit: Int = 0, classifiedPending: Int = 0,
        cardSent: Int = 0, deferredLocked: Int = 0
    ) {
        self.totalActive = totalActive; self.pendingSubmit = pendingSubmit
        self.classifiedPending = classifiedPending; self.cardSent = cardSent; self.deferredLocked = deferredLocked
    }
}

public struct CursorRecord: Sendable, Equatable {
    public let sourceKey: String, latestEventAt: String, sourceUpdatedAt: String, lastOkFetchedAt: String
    public let lastOkCursor: String, processedCursor: String, writebackStatus: String
    public let lastErr: String, consecutiveFails: Int

    public init(
        sourceKey: String, latestEventAt: String, sourceUpdatedAt: String, lastOkFetchedAt: String,
        lastOkCursor: String, processedCursor: String, writebackStatus: String, lastErr: String, consecutiveFails: Int
    ) {
        self.sourceKey = sourceKey; self.latestEventAt = latestEventAt
        self.sourceUpdatedAt = sourceUpdatedAt; self.lastOkFetchedAt = lastOkFetchedAt
        self.lastOkCursor = lastOkCursor; self.processedCursor = processedCursor
        self.writebackStatus = writebackStatus; self.lastErr = lastErr; self.consecutiveFails = consecutiveFails
    }
}

// MARK: - WhatsApp & Vision OCR Contracts (§4.9)

public struct FileStatInfo: Codable, Sendable, Equatable {
    public var mtimeNs: UInt64, size: UInt64
    enum CodingKeys: String, CodingKey { case mtimeNs = "mtime_ns", size }
    public init(mtimeNs: UInt64 = 0, size: UInt64 = 0) { self.mtimeNs = mtimeNs; self.size = size }
}

public struct WhatsAppSession: Codable, Sendable, Equatable, Identifiable {
    public var id: Int64 { pk }
    public var pk: Int64, jid: String, partnerName: String, sessionType: Int, lastMessageDate: Double
    enum CodingKeys: String, CodingKey {
        case pk, jid, partnerName = "partner_name", sessionType = "session_type", lastMessageDate = "last_message_date"
    }
    public init(pk: Int64, jid: String, partnerName: String, sessionType: Int, lastMessageDate: Double) {
        self.pk = pk; self.jid = jid; self.partnerName = partnerName
        self.sessionType = sessionType; self.lastMessageDate = lastMessageDate
    }
}

public struct WhatsAppMessage: Codable, Sendable, Equatable, Identifiable {
    public var id: Int64 { pk }
    public var pk: Int64, chatSession: Int64, jid: String, isFromMe: Bool, messageDateUnix: Int64
    public var sender: String, text: String, mediaPath: String?, mediaMissing: Bool
    public var chatName: String

    enum CodingKeys: String, CodingKey {
        case pk, jid, sender, text, chatSession = "chat_session", isFromMe = "is_from_me"
        case messageDateUnix = "message_date_unix", mediaPath = "media_path", mediaMissing = "media_missing"
        case chatName = "chat_name"
    }

    public init(
        pk: Int64, chatSession: Int64, jid: String, isFromMe: Bool, messageDateUnix: Int64,
        sender: String, text: String, mediaPath: String?, mediaMissing: Bool, chatName: String = ""
    ) {
        self.pk = pk; self.chatSession = chatSession; self.jid = jid; self.isFromMe = isFromMe
        self.messageDateUnix = messageDateUnix; self.sender = sender; self.text = text
        self.mediaPath = mediaPath; self.mediaMissing = mediaMissing; self.chatName = chatName
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.pk = try c.decode(Int64.self, forKey: .pk)
        self.chatSession = try c.decode(Int64.self, forKey: .chatSession)
        self.jid = try c.decode(String.self, forKey: .jid)
        self.isFromMe = try c.decode(Bool.self, forKey: .isFromMe)
        self.messageDateUnix = try c.decode(Int64.self, forKey: .messageDateUnix)
        self.sender = try c.decode(String.self, forKey: .sender)
        self.text = try c.decode(String.self, forKey: .text)
        self.mediaPath = try c.decodeIfPresent(String.self, forKey: .mediaPath)
        self.mediaMissing = try c.decode(Bool.self, forKey: .mediaMissing)
        self.chatName = try c.decodeIfPresent(String.self, forKey: .chatName) ?? ""
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(pk, forKey: .pk); try c.encode(chatSession, forKey: .chatSession)
        try c.encode(jid, forKey: .jid); try c.encode(isFromMe, forKey: .isFromMe)
        try c.encode(messageDateUnix, forKey: .messageDateUnix); try c.encode(sender, forKey: .sender)
        try c.encode(text, forKey: .text); try c.encodeExplicitNullable(mediaPath, forKey: .mediaPath)
        try c.encode(mediaMissing, forKey: .mediaMissing); try c.encode(chatName, forKey: .chatName)
    }
}

public struct WhatsAppReadResponse: Codable, Sendable, Equatable {
    public var ok: Bool, errorCode: String?, unchanged: Bool, whatsappRunning: Bool
    public var dbStat: FileStatInfo, walStat: FileStatInfo, maxPk: Int64
    @Defaulted<CodableDefault.False> public var hasMore: Bool
    @Defaulted<CodableDefault.ZeroInt> public var scannedCount: Int
    @Defaulted<CodableDefault.EmptyArray<WhatsAppSession>> public var sessions: [WhatsAppSession]
    public var messages: [WhatsAppMessage]?

    enum CodingKeys: String, CodingKey {
        case ok, unchanged, sessions, messages, errorCode = "error_code", whatsappRunning = "whatsapp_running"
        case dbStat = "db_stat", walStat = "wal_stat", maxPk = "max_pk"
        case hasMore = "has_more", scannedCount = "scanned_count"
    }

    public init(
        ok: Bool, errorCode: String?, unchanged: Bool, whatsappRunning: Bool,
        dbStat: FileStatInfo, walStat: FileStatInfo, maxPk: Int64,
        sessions: [WhatsAppSession], messages: [WhatsAppMessage]?,
        hasMore: Bool = false, scannedCount: Int = 0
    ) {
        self.ok = ok; self.errorCode = errorCode; self.unchanged = unchanged
        self.whatsappRunning = whatsappRunning; self.dbStat = dbStat; self.walStat = walStat
        self.maxPk = maxPk; self._hasMore = .init(wrappedValue: hasMore)
        self._scannedCount = .init(wrappedValue: scannedCount)
        self._sessions = .init(wrappedValue: sessions); self.messages = messages
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(ok, forKey: .ok); try c.encodeExplicitNullable(errorCode, forKey: .errorCode)
        try c.encode(unchanged, forKey: .unchanged); try c.encode(whatsappRunning, forKey: .whatsappRunning)
        try c.encode(dbStat, forKey: .dbStat); try c.encode(walStat, forKey: .walStat)
        try c.encode(maxPk, forKey: .maxPk); try c.encode(hasMore, forKey: .hasMore)
        try c.encode(scannedCount, forKey: .scannedCount); try c.encode(sessions, forKey: .sessions)
        if let messages { try c.encode(messages, forKey: .messages) }
    }
}

public struct VisionOCRPageResult: Codable, Sendable, Equatable {
    public var page: Int, text: String, confidence: Double
    public init(page: Int, text: String, confidence: Double) {
        self.page = page; self.text = text; self.confidence = confidence
    }
}

public struct VisionOCRFileResult: Codable, Sendable, Equatable {
    public var file: String, ok: Bool, error: String?, pages: [VisionOCRPageResult]
    enum CodingKeys: String, CodingKey { case file, ok, error, pages }
    public init(file: String, ok: Bool = true, error: String? = nil, pages: [VisionOCRPageResult]) {
        self.file = file; self.ok = ok; self.error = error; self.pages = pages
    }
    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(file, forKey: .file); try c.encode(ok, forKey: .ok)
        try c.encodeExplicitNullable(error, forKey: .error); try c.encode(pages, forKey: .pages)
    }
}

public struct VisionOCRResponse: Codable, Sendable, Equatable {
    public var ok: Bool, languages: [String], usesLanguageCorrection: Bool, results: [VisionOCRFileResult]
    enum CodingKeys: String, CodingKey {
        case ok, languages, results, usesLanguageCorrection = "uses_language_correction"
    }
    public init(ok: Bool, languages: [String], usesLanguageCorrection: Bool, results: [VisionOCRFileResult]) {
        self.ok = ok; self.languages = languages
        self.usesLanguageCorrection = usesLanguageCorrection; self.results = results
    }
}

// MARK: - IPC & CLI Contracts (§4.10)

public struct IPCRequest: Codable, Sendable, Equatable {
    public var id: String, cmd: String, args: [String: JSONValue]
    public init(id: String = UUID().uuidString, cmd: String, args: [String: JSONValue] = [:]) {
        self.id = id; self.cmd = cmd; self.args = args
    }
}

public struct IPCResponse: Codable, Sendable, Equatable {
    public var id: String, ok: Bool, data: JSONValue?, error: String?
    public init(id: String, ok: Bool, data: JSONValue? = nil, error: String? = nil) {
        self.id = id; self.ok = ok; self.data = data; self.error = error
    }
}

public struct RedactCounts: Codable, Sendable, Equatable {
    @Defaulted<CodableDefault.ZeroInt> public var phone: Int
    @Defaulted<CodableDefault.ZeroInt> public var taxId: Int
    @Defaulted<CodableDefault.ZeroInt> public var bankAcct: Int
    @Defaulted<CodableDefault.ZeroInt> public var otp: Int
    @Defaulted<CodableDefault.ZeroInt> public var idCard: Int
    @Defaulted<CodableDefault.ZeroInt> public var address: Int

    enum CodingKeys: String, CodingKey {
        case phone, otp, address, taxId = "tax_id", bankAcct = "bank_acct", idCard = "id_card"
    }

    public init(phone: Int = 0, taxId: Int = 0, bankAcct: Int = 0, otp: Int = 0, idCard: Int = 0, address: Int = 0) {
        self._phone = .init(wrappedValue: phone); self._taxId = .init(wrappedValue: taxId)
        self._bankAcct = .init(wrappedValue: bankAcct); self._otp = .init(wrappedValue: otp)
        self._idCard = .init(wrappedValue: idCard); self._address = .init(wrappedValue: address)
    }
}

public struct RedactTestResponse: Codable, Sendable, Equatable {
    public var redacted: String, totalReplacements: Int, counts: RedactCounts
    enum CodingKeys: String, CodingKey { case redacted, counts, totalReplacements = "total_replacements" }
    public init(redacted: String, totalReplacements: Int, counts: RedactCounts) {
        self.redacted = redacted; self.totalReplacements = totalReplacements; self.counts = counts
    }
}

// MARK: - Workspace Domain Records (items, promises, recurring_issues, daily digest)

public struct ItemRecord: Codable, Sendable, Equatable, Identifiable {
    public let id: Int64
    public var channel: String
    public var chatId: String
    public var priority: String
    public var kind: String
    public var relation: String
    public var title: String
    public var summary: String
    public var sourceRef: String
    public var status: String
    public var occurredAt: String
    public var createdAt: String
    public var updatedAt: String
    public var entity: String
    public var actionNeeded: String
    public var owner: String
    public var due: String
    public var resolutionNote: String
    public var snoozedUntil: String

    enum CodingKeys: String, CodingKey {
        case id, channel, priority, kind, relation, title, summary, status, entity, owner, due
        case chatId = "chat_id"
        case sourceRef = "source_ref"
        case occurredAt = "occurred_at"
        case createdAt = "created_at"
        case updatedAt = "updated_at"
        case actionNeeded = "action_needed"
        case resolutionNote = "resolution_note"
        case snoozedUntil = "snoozed_until"
    }

    public init(
        id: Int64,
        channel: String = "",
        chatId: String = "",
        priority: String = "P2",
        kind: String = "action",
        relation: String = "",
        title: String = "",
        summary: String = "",
        sourceRef: String = "",
        status: String = "open",
        occurredAt: String = "",
        createdAt: String = "",
        updatedAt: String = "",
        entity: String = "",
        actionNeeded: String = "",
        owner: String = "",
        due: String = "",
        resolutionNote: String = "",
        snoozedUntil: String = ""
    ) {
        self.id = id
        self.channel = channel
        self.chatId = chatId
        self.priority = priority
        self.kind = kind
        self.relation = relation
        self.title = title
        self.summary = summary
        self.sourceRef = sourceRef
        self.status = status
        self.occurredAt = occurredAt
        self.createdAt = createdAt
        self.updatedAt = updatedAt
        self.entity = entity
        self.actionNeeded = actionNeeded
        self.owner = owner
        self.due = due
        self.resolutionNote = resolutionNote
        self.snoozedUntil = snoozedUntil
    }

    public var isOpen: Bool { status == "open" }

    public var priorityRank: Int {
        switch priority.uppercased() {
        case "P0": return 0
        case "P1": return 1
        case "P2": return 2
        case "P3": return 3
        default: return 4
        }
    }

    public func snoozedUntilDate() -> Date? {
        let trimmed = snoozedUntil.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        let frac = ISO8601DateFormatter()
        frac.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        if let d = frac.date(from: trimmed) { return d }
        let plain = ISO8601DateFormatter()
        plain.formatOptions = [.withInternetDateTime]
        return plain.date(from: trimmed)
    }

    public func isActivelySnoozed(at now: Date = Date()) -> Bool {
        guard isOpen, let until = snoozedUntilDate() else { return false }
        return until > now
    }

    public func snoozeTimeText(at now: Date = Date()) -> String? {
        guard isActivelySnoozed(at: now), let until = snoozedUntilDate() else { return nil }
        let fmt = DateFormatter()
        fmt.locale = Locale(identifier: "en_US_POSIX")
        fmt.timeZone = TimeZone.current
        fmt.dateFormat = Calendar.current.isDate(until, inSameDayAs: now) ? "HH:mm" : "MM-dd HH:mm"
        return fmt.string(from: until)
    }

    public func snoozeLabel(at now: Date = Date()) -> String? {
        guard let timeText = snoozeTimeText(at: now) else { return nil }
        return "已暂缓至 \(timeText)"
    }

    public func compactSnoozeLabel(at now: Date = Date()) -> String? {
        guard let timeText = snoozeTimeText(at: now) else { return nil }
        return "⏰ \(timeText)"
    }

    /// Returns true when the item belongs to the user, is unassigned, or explicitly tags the user
    /// for reply/approval/decision. Mirrors Rust `job_digest_and_health::item_needs_user_reply` rules.
    public func isPotentiallyMine(selfAliases: [String]) -> Bool {
        let genericSelf: Set<String> = ["me", "self", "我", "本人"]
        let unassignedMarkers: Set<String> = [
            "待定", "未指定", "tbd", "n/a", "none", "unknown", "无", "-", "待确认"
        ]
        let normalizedAliases = selfAliases
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() }
            .filter { !$0.isEmpty }

        let separators = CharacterSet(charactersIn: "/,、;； \t\u{3000}")
        let ownerTokens = owner
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .components(separatedBy: separators)
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() }
            .filter { !$0.isEmpty }

        if !ownerTokens.isEmpty {
            let matchesSelf = ownerTokens.contains { tok in
                genericSelf.contains(tok) || normalizedAliases.contains(tok)
            }
            if matchesSelf { return true }
            let allUnassigned = ownerTokens.allSatisfy { unassignedMarkers.contains($0) }
            if !allUnassigned {
                let textLower = "\(title) \(summary) \(actionNeeded)".lowercased()
                if normalizedAliases.contains(where: { textLower.contains("@\($0)") }) {
                    return true
                }
                if textLower.contains("需我") || textLower.contains("待我") || textLower.contains("需要我") {
                    return true
                }
                return false
            }
        }
        return true
    }

    /// Deprioritizes actively snoozed items below unsnoozed items of the same priority
    /// using a strictly transitive key `(priorityRank, isSnoozed, originalIndex)`.
    public static func sortedDeprioritizingSnoozed(_ items: [ItemRecord], at now: Date = Date()) -> [ItemRecord] {
        items.enumerated().sorted { lhs, rhs in
            let lp = lhs.element.priorityRank
            let rp = rhs.element.priorityRank
            if lp != rp { return lp < rp }
            let ls = lhs.element.isActivelySnoozed(at: now) ? 1 : 0
            let rs = rhs.element.isActivelySnoozed(at: now) ? 1 : 0
            if ls != rs { return ls < rs }
            return lhs.offset < rhs.offset
        }.map(\.element)
    }

    /// Returns open items potentially belonging to the user, optionally filtered by priority
    /// (e.g. `["P0"]` or `["P0", "P1"]`), ordered via `sortedDeprioritizingSnoozed`.
    public static func myOpenItems(
        from items: [ItemRecord],
        selfAliases: [String],
        priorities: Set<String>? = nil,
        at now: Date = Date()
    ) -> [ItemRecord] {
        let filtered = items.filter { item in
            guard item.status == "open" else { return false }
            guard item.isPotentiallyMine(selfAliases: selfAliases) else { return false }
            if let priorities {
                return priorities.contains(item.priority.uppercased())
            }
            return true
        }
        return sortedDeprioritizingSnoozed(filtered, at: now)
    }
}

public struct PromiseRecord: Codable, Sendable, Equatable, Identifiable {
    public let id: Int64
    public var direction: String
    public var status: String
    public var text: String
    public var counterpart: String
    public var owner: String
    public var due: String
    public var sourceRef: String
    public var createdAt: String
    public var updatedAt: String
    public var resolutionNote: String

    enum CodingKeys: String, CodingKey {
        case id, direction, status, text, counterpart, owner, due
        case sourceRef = "source_ref"
        case createdAt = "created_at"
        case updatedAt = "updated_at"
        case resolutionNote = "resolution_note"
    }

    public init(
        id: Int64,
        direction: String = "i_owe",
        status: String = "todo",
        text: String = "",
        counterpart: String = "",
        owner: String = "",
        due: String = "",
        sourceRef: String = "",
        createdAt: String = "",
        updatedAt: String = "",
        resolutionNote: String = ""
    ) {
        self.id = id
        self.direction = direction
        self.status = status
        self.text = text
        self.counterpart = counterpart
        self.owner = owner
        self.due = due
        self.sourceRef = sourceRef
        self.createdAt = createdAt
        self.updatedAt = updatedAt
        self.resolutionNote = resolutionNote
    }

    public var isIOwe: Bool { direction == "i_owe" || direction == "outbound" }
    public var isTheyOwe: Bool { direction == "they_owe" || direction == "inbound" }
    public var isOpen: Bool { status != "done" && status != "cancelled" }
}

public struct RecurringIssueRecord: Codable, Sendable, Equatable, Identifiable {
    public let id: Int64
    public var bucket: String
    public var modelOrVendor: String
    public var symptom: String
    public var rootCauseOrFix: String
    public var occurrenceCount: Int
    public var lastSeenAt: String
    public var sourceRef: String

    enum CodingKeys: String, CodingKey {
        case id, bucket, symptom
        case modelOrVendor = "model_or_vendor"
        case rootCauseOrFix = "root_cause_or_fix"
        case occurrenceCount = "occurrence_count"
        case lastSeenAt = "last_seen_at"
        case sourceRef = "source_ref"
    }

    public init(
        id: Int64,
        bucket: String = "",
        modelOrVendor: String = "",
        symptom: String = "",
        rootCauseOrFix: String = "",
        occurrenceCount: Int = 1,
        lastSeenAt: String = "",
        sourceRef: String = ""
    ) {
        self.id = id
        self.bucket = bucket
        self.modelOrVendor = modelOrVendor
        self.symptom = symptom
        self.rootCauseOrFix = rootCauseOrFix
        self.occurrenceCount = occurrenceCount
        self.lastSeenAt = lastSeenAt
        self.sourceRef = sourceRef
    }
}

public struct LatestDigestDocument: Codable, Sendable, Equatable, Identifiable {
    public var id: String { filename }
    public var filename: String
    public var path: String
    public var markdown: String
    public var modifiedAt: Date?
    public var truncated: Bool

    enum CodingKeys: String, CodingKey {
        case filename, path, markdown, truncated
        case modifiedAt = "modified_at"
    }

    public init(
        filename: String,
        path: String,
        markdown: String,
        modifiedAt: Date? = nil,
        truncated: Bool = false
    ) {
        self.filename = filename
        self.path = path
        self.markdown = markdown
        self.modifiedAt = modifiedAt
        self.truncated = truncated
    }
}

public struct BehaviorEpisodeRecord: Codable, Sendable, Equatable, Identifiable {
    public let id: Int64
    public var itemId: Int64?
    public var channel: String
    public var chatId: String
    public var audienceBucket: String
    public var topicBucket: String
    public var contextSummary: String
    public var aiDraft: String
    public var userAction: String
    public var userReply: String
    public var delegateTo: String
    public var outcome: String
    public var editDistanceRatio: Double?
    public var provenance: String
    public var sourceRef: String
    public var dedupKey: String
    public var createdAt: String
    public var updatedAt: String

    enum CodingKeys: String, CodingKey {
        case id, channel, outcome, provenance
        case itemId = "item_id"
        case chatId = "chat_id"
        case audienceBucket = "audience_bucket"
        case topicBucket = "topic_bucket"
        case contextSummary = "context_summary"
        case aiDraft = "ai_draft"
        case userAction = "user_action"
        case userReply = "user_reply"
        case delegateTo = "delegate_to"
        case editDistanceRatio = "edit_distance_ratio"
        case sourceRef = "source_ref"
        case dedupKey = "dedup_key"
        case createdAt = "created_at"
        case updatedAt = "updated_at"
    }

    public init(
        id: Int64,
        itemId: Int64? = nil,
        channel: String = "",
        chatId: String = "",
        audienceBucket: String = "",
        topicBucket: String = "",
        contextSummary: String = "",
        aiDraft: String = "",
        userAction: String = "",
        userReply: String = "",
        delegateTo: String = "",
        outcome: String = "",
        editDistanceRatio: Double? = nil,
        provenance: String = "",
        sourceRef: String = "",
        dedupKey: String = "",
        createdAt: String = "",
        updatedAt: String = ""
    ) {
        self.id = id
        self.itemId = itemId
        self.channel = channel
        self.chatId = chatId
        self.audienceBucket = audienceBucket
        self.topicBucket = topicBucket
        self.contextSummary = contextSummary
        self.aiDraft = aiDraft
        self.userAction = userAction
        self.userReply = userReply
        self.delegateTo = delegateTo
        self.outcome = outcome
        self.editDistanceRatio = editDistanceRatio
        self.provenance = provenance
        self.sourceRef = sourceRef
        self.dedupKey = dedupKey
        self.createdAt = createdAt
        self.updatedAt = updatedAt
    }
}

public struct PersonaRuleRecord: Codable, Sendable, Equatable, Identifiable {
    public let id: Int64
    public var audienceBucket: String
    public var category: String
    public var ruleText: String
    public var evidenceCount: Int
    public var status: String
    public var sourceNote: String
    public var createdAt: String
    public var updatedAt: String

    enum CodingKeys: String, CodingKey {
        case id, category, status
        case audienceBucket = "audience_bucket"
        case ruleText = "rule_text"
        case evidenceCount = "evidence_count"
        case sourceNote = "source_note"
        case createdAt = "created_at"
        case updatedAt = "updated_at"
    }

    public init(
        id: Int64,
        audienceBucket: String = "all",
        category: String = "decision",
        ruleText: String = "",
        evidenceCount: Int = 0,
        status: String = "candidate",
        sourceNote: String = "",
        createdAt: String = "",
        updatedAt: String = ""
    ) {
        self.id = id
        self.audienceBucket = audienceBucket
        self.category = category
        self.ruleText = ruleText
        self.evidenceCount = evidenceCount
        self.status = status
        self.sourceNote = sourceNote
        self.createdAt = createdAt
        self.updatedAt = updatedAt
    }
}

// MARK: - Voice Transcripts & Voiceprints (SQLite v7)

public struct VoiceprintRecord: Codable, Identifiable, Sendable, Equatable {
    public let id: Int64
    public var displayName: String
    public var sampleCount: Int
    public var createdAt: String
    public var updatedAt: String

    enum CodingKeys: String, CodingKey {
        case id
        case displayName = "display_name"
        case sampleCount = "sample_count"
        case createdAt = "created_at"
        case updatedAt = "updated_at"
    }

    public init(
        id: Int64,
        displayName: String = "",
        sampleCount: Int = 1,
        createdAt: String = "",
        updatedAt: String = ""
    ) {
        self.id = id
        self.displayName = displayName
        self.sampleCount = sampleCount
        self.createdAt = createdAt
        self.updatedAt = updatedAt
    }
}

public struct VoiceSegment: Codable, Identifiable, Sendable, Equatable {
    public var segmentIndex: Int
    public var startSec: Double
    public var endSec: Double
    public var speakerLabel: String
    public var displayName: String
    public var text: String
    public var channel: String

    public var id: String { "\(segmentIndex)-\(startSec)-\(endSec)-\(speakerLabel)-\(channel)" }

    enum CodingKeys: String, CodingKey {
        case text, channel
        case startSec = "start_sec"
        case endSec = "end_sec"
        case speakerLabel = "speaker_label"
        case speakerName = "speaker_name"
        case displayName = "display_name"
    }

    public init(
        segmentIndex: Int = 0,
        startSec: Double = 0,
        endSec: Double = 0,
        speakerLabel: String = "",
        displayName: String = "",
        text: String = "",
        channel: String = ""
    ) {
        self.segmentIndex = segmentIndex
        self.startSec = startSec
        self.endSec = endSec
        self.speakerLabel = speakerLabel
        self.displayName = displayName
        self.text = text
        self.channel = channel
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.segmentIndex = 0
        self.startSec = (try? c.decode(Double.self, forKey: .startSec)) ?? 0
        self.endSec = (try? c.decode(Double.self, forKey: .endSec)) ?? 0
        self.speakerLabel = (try? c.decode(String.self, forKey: .speakerLabel)) ?? ""
        let speakerName = ((try? c.decode(String.self, forKey: .speakerName)) ?? "")
            .trimmingCharacters(in: .whitespacesAndNewlines)
        let fallbackDisplay = ((try? c.decode(String.self, forKey: .displayName)) ?? "")
            .trimmingCharacters(in: .whitespacesAndNewlines)
        self.displayName = speakerName.isEmpty ? fallbackDisplay : speakerName
        self.text = (try? c.decode(String.self, forKey: .text)) ?? ""
        self.channel = (try? c.decode(String.self, forKey: .channel)) ?? ""
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(startSec, forKey: .startSec)
        try c.encode(endSec, forKey: .endSec)
        try c.encode(speakerLabel, forKey: .speakerLabel)
        try c.encode(displayName, forKey: .displayName)
        try c.encode(text, forKey: .text)
        try c.encode(channel, forKey: .channel)
    }

    public var formattedTimestamp: String {
        let total = max(0, Int(startSec.rounded(.down)))
        let h = total / 3600
        let m = (total % 3600) / 60
        let s = total % 60
        return h > 0 ? String(format: "%d:%02d:%02d", h, m, s) : String(format: "%02d:%02d", m, s)
    }

    public var effectiveSpeakerName: String {
        let name = displayName.trimmingCharacters(in: .whitespacesAndNewlines)
        if !name.isEmpty { return name }
        let label = speakerLabel.trimmingCharacters(in: .whitespacesAndNewlines)
        return label.isEmpty ? "说话人" : label
    }
}

public struct VoiceCorrectedTerm: Codable, Identifiable, Sendable, Equatable {
    public var raw: String
    public var corrected: String
    public var score: Double
    public var mode: String

    public var id: String { "\(raw)->\(corrected)-\(mode)" }

    public init(raw: String = "", corrected: String = "", score: Double = 0, mode: String = "replace") {
        self.raw = raw
        self.corrected = corrected
        self.score = score
        self.mode = mode
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.raw = (try? c.decode(String.self, forKey: .raw)) ?? ""
        self.corrected = (try? c.decode(String.self, forKey: .corrected)) ?? ""
        self.score = (try? c.decode(Double.self, forKey: .score)) ?? 0
        if let decodedMode = try? c.decode(String.self, forKey: .mode),
           !decodedMode.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            self.mode = decodedMode
        } else {
            enum KindKey: String, CodingKey { case kind }
            let kc = try decoder.container(keyedBy: KindKey.self)
            let rawKind = ((try? kc.decode(String.self, forKey: .kind)) ?? "").lowercased()
            self.mode = rawKind == "hint" ? "hint" : "replace"
        }
    }
}

public struct VoiceTranscriptRecord: Codable, Identifiable, Sendable, Equatable {
    public let id: Int64
    public var audioPath: String
    public var filename: String
    public var source: String
    public var engine: String
    public var language: String
    public var channels: Int
    public var durationSec: Double
    public var speakerCount: Int
    public var status: String
    public var segments: [VoiceSegment]
    public var rawTranscript: String
    public var correctedTranscript: String
    public var correctedTerms: [VoiceCorrectedTerm]
    public var hintTerms: [String]
    public var summaryMd: String
    public var createdAt: String
    public var updatedAt: String

    enum CodingKeys: String, CodingKey {
        case id, filename, source, engine, language, channels, status, segments
        case audioPath = "audio_path"
        case durationSec = "duration_sec"
        case speakerCount = "speaker_count"
        case rawTranscript = "raw_transcript"
        case correctedTranscript = "corrected_transcript"
        case correctedTerms = "corrected_terms"
        case hintTerms = "hint_terms"
        case summaryMd = "summary_md"
        case createdAt = "created_at"
        case updatedAt = "updated_at"
    }

    public init(
        id: Int64,
        audioPath: String = "",
        filename: String = "",
        source: String = "inbox",
        engine: String = "sense_voice",
        language: String = "auto",
        channels: Int = 1,
        durationSec: Double = 0,
        speakerCount: Int = 1,
        status: String = "ok",
        segments: [VoiceSegment] = [],
        rawTranscript: String = "",
        correctedTranscript: String = "",
        correctedTerms: [VoiceCorrectedTerm] = [],
        hintTerms: [String] = [],
        summaryMd: String = "",
        createdAt: String = "",
        updatedAt: String = ""
    ) {
        self.id = id
        self.audioPath = audioPath
        self.filename = filename
        self.source = source
        self.engine = engine
        self.language = language
        self.channels = channels
        self.durationSec = durationSec
        self.speakerCount = speakerCount
        self.status = status
        self.segments = segments
        self.rawTranscript = rawTranscript
        self.correctedTranscript = correctedTranscript
        self.correctedTerms = correctedTerms
        self.hintTerms = hintTerms
        self.summaryMd = summaryMd
        self.createdAt = createdAt
        self.updatedAt = updatedAt
    }

    public var displayFilename: String {
        let trimmed = filename.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmed.isEmpty { return trimmed }
        let derived = (audioPath as NSString).lastPathComponent
        return derived.isEmpty ? "录音 #\(id)" : derived
    }

    public var formattedDuration: String {
        let total = max(0, Int(durationSec.rounded()))
        let h = total / 3600
        let m = (total % 3600) / 60
        let s = total % 60
        if h > 0 { return String(format: "%d:%02d:%02d", h, m, s) }
        return String(format: "%02d:%02d", m, s)
    }
}

public struct VoiceModelReadinessItem: Identifiable, Sendable, Equatable {
    public let id: String
    public var label: String
    public var path: String
    public var exists: Bool
    public var sizeBytes: Int64

    public init(id: String, label: String, path: String, exists: Bool, sizeBytes: Int64) {
        self.id = id
        self.label = label
        self.path = path
        self.exists = exists
        self.sizeBytes = sizeBytes
    }

    public var formattedSize: String {
        guard exists else { return "缺失" }
        guard sizeBytes > 0 else { return "0 B" }
        let fmt = ByteCountFormatter()
        fmt.countStyle = .file
        fmt.allowedUnits = [.useBytes, .useKB, .useMB, .useGB]
        return fmt.string(fromByteCount: sizeBytes)
    }
}

public struct VoiceModelReadiness: Sendable, Equatable {
    public var senseVoice: VoiceModelReadinessItem
    public var segmentation: VoiceModelReadinessItem
    public var speakerEmbedding: VoiceModelReadinessItem
    public var whisperGgml: VoiceModelReadinessItem
    public var sherpaBinary: VoiceModelReadinessItem

    public var all: [VoiceModelReadinessItem] {
        [senseVoice, segmentation, speakerEmbedding, whisperGgml, sherpaBinary]
    }
}

public struct PendingVoiceFile: Identifiable, Sendable, Equatable {
    public var url: URL
    public var filename: String
    public var sizeBytes: Int64
    public var modifiedAt: Date

    public var id: String { url.path }

    public init(url: URL, filename: String, sizeBytes: Int64, modifiedAt: Date) {
        self.url = url
        self.filename = filename
        self.sizeBytes = sizeBytes
        self.modifiedAt = modifiedAt
    }

    public var formattedSize: String {
        guard sizeBytes > 0 else { return "0 B" }
        let fmt = ByteCountFormatter()
        fmt.countStyle = .file
        fmt.allowedUnits = [.useBytes, .useKB, .useMB, .useGB]
        return fmt.string(fromByteCount: sizeBytes)
    }
}

public struct LocalVoiceModelInventory: Sendable, Equatable {
    public var ggmlModels: [String]
    public var senseVoiceDirs: [String]
    public var sherpaOfflineOk: Bool

    public init(ggmlModels: [String] = [], senseVoiceDirs: [String] = [], sherpaOfflineOk: Bool = false) {
        self.ggmlModels = ggmlModels
        self.senseVoiceDirs = senseVoiceDirs
        self.sherpaOfflineOk = sherpaOfflineOk
    }
}

public enum LocalVoiceModelScanner {
    public static func resolveTemplatePath(_ raw: String, assistantHome: URL) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return "" }
        let home = ProcessInfo.processInfo.environment["HOME"]
            ?? FileManager.default.homeDirectoryForCurrentUser.path
        let ah = assistantHome.path.hasSuffix("/") && assistantHome.path.count > 1
            ? String(assistantHome.path.dropLast())
            : assistantHome.path
        var expanded = trimmed
            .replacingOccurrences(of: "${ASSISTANT_HOME}", with: ah)
            .replacingOccurrences(of: "$ASSISTANT_HOME", with: ah)
            .replacingOccurrences(of: "${HOME}", with: home)
            .replacingOccurrences(of: "$HOME", with: home)
        if expanded == "~" {
            expanded = home
        } else if expanded.hasPrefix("~/") {
            expanded = home + "/" + expanded.dropFirst(2)
        }
        return expanded
    }

    public static func scan(
        assistantHome: URL,
        sherpaOnnxBinDir: String = "$ASSISTANT_HOME/sherpa-onnx/bin"
    ) -> LocalVoiceModelInventory {
        let fm = FileManager.default
        let modelsDir = assistantHome.appendingPathComponent("models", isDirectory: true)
        var ggml: [String] = []
        var senseDirs: [String] = []

        if let entries = try? fm.contentsOfDirectory(
            at: modelsDir,
            includingPropertiesForKeys: [.isRegularFileKey, .isDirectoryKey, .isSymbolicLinkKey],
            options: [.skipsHiddenFiles]
        ) {
            for entry in entries {
                let name = entry.lastPathComponent
                let lower = name.lowercased()
                guard let vals = try? entry.resourceValues(forKeys: [.isRegularFileKey, .isDirectoryKey, .isSymbolicLinkKey]),
                      vals.isSymbolicLink != true else {
                    continue
                }
                if vals.isRegularFile == true && lower.hasPrefix("ggml-") && lower.hasSuffix(".bin") {
                    ggml.append(entry.path)
                } else if vals.isDirectory == true && lower.contains("sense-voice") {
                    let tokensURL = entry.appendingPathComponent("tokens.txt")
                    let int8URL = entry.appendingPathComponent("model.int8.onnx")
                    let fp32URL = entry.appendingPathComponent("model.onnx")
                    if fm.fileExists(atPath: tokensURL.path)
                        && (fm.fileExists(atPath: int8URL.path) || fm.fileExists(atPath: fp32URL.path)) {
                        senseDirs.append(entry.path)
                    }
                }
            }
        }

        let resolvedBinDir = resolveTemplatePath(sherpaOnnxBinDir, assistantHome: assistantHome)
        let sherpaBin = URL(fileURLWithPath: resolvedBinDir, isDirectory: true)
            .appendingPathComponent("sherpa-onnx-offline", isDirectory: false)
        var isDir: ObjCBool = false
        let sherpaOk = !resolvedBinDir.isEmpty
            && fm.fileExists(atPath: sherpaBin.path, isDirectory: &isDir)
            && !isDir.boolValue
            && (Darwin.access(sherpaBin.path, X_OK) == 0 || fm.isExecutableFile(atPath: sherpaBin.path))

        return LocalVoiceModelInventory(
            ggmlModels: ggml.sorted(),
            senseVoiceDirs: senseDirs.sorted(),
            sherpaOfflineOk: sherpaOk
        )
    }

    public static func inspectReadiness(
        assistantHome: URL,
        voiceConfig: VoiceChannelConfig,
        integrations: IntegrationsConfig
    ) -> VoiceModelReadiness {
        let fm = FileManager.default

        func regularFileSize(at url: URL) -> Int64? {
            guard let vals = try? url.resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey, .fileSizeKey]),
                  vals.isSymbolicLink != true,
                  vals.isRegularFile == true else {
                return nil
            }
            return Int64(max(0, vals.fileSize ?? 0))
        }

        func inspectFile(id: String, label: String, rawPath: String, requireExecutable: Bool = false) -> VoiceModelReadinessItem {
            let resolved = resolveTemplatePath(rawPath, assistantHome: assistantHome)
            guard !resolved.isEmpty else {
                return VoiceModelReadinessItem(id: id, label: label, path: "", exists: false, sizeBytes: 0)
            }
            let url = URL(fileURLWithPath: resolved, isDirectory: false)
            if requireExecutable {
                var isDir: ObjCBool = false
                guard fm.fileExists(atPath: url.path, isDirectory: &isDir),
                      !isDir.boolValue,
                      (Darwin.access(url.path, X_OK) == 0 || fm.isExecutableFile(atPath: url.path)) else {
                    return VoiceModelReadinessItem(id: id, label: label, path: resolved, exists: false, sizeBytes: 0)
                }
                let resolvedSize = (try? url.resolvingSymlinksInPath().resourceValues(forKeys: [.fileSizeKey]).fileSize) ?? 0
                let size = Int64(max(0, resolvedSize))
                return VoiceModelReadinessItem(id: id, label: label, path: resolved, exists: size > 0, sizeBytes: size)
            }
            guard let size = regularFileSize(at: url) else {
                return VoiceModelReadinessItem(id: id, label: label, path: resolved, exists: false, sizeBytes: 0)
            }
            return VoiceModelReadinessItem(id: id, label: label, path: resolved, exists: size > 0, sizeBytes: size)
        }

        func inspectSenseVoiceDir(_ rawPath: String) -> VoiceModelReadinessItem {
            let resolved = resolveTemplatePath(rawPath, assistantHome: assistantHome)
            guard !resolved.isEmpty else {
                return VoiceModelReadinessItem(id: "sense_voice", label: "SenseVoiceSmall 语音模型", path: "", exists: false, sizeBytes: 0)
            }
            let dirURL = URL(fileURLWithPath: resolved, isDirectory: true)
            guard let vals = try? dirURL.resourceValues(forKeys: [.isDirectoryKey, .isSymbolicLinkKey]),
                  vals.isSymbolicLink != true,
                  vals.isDirectory == true else {
                return VoiceModelReadinessItem(id: "sense_voice", label: "SenseVoiceSmall 语音模型", path: resolved, exists: false, sizeBytes: 0)
            }
            let tokensURL = dirURL.appendingPathComponent("tokens.txt")
            let int8URL = dirURL.appendingPathComponent("model.int8.onnx")
            let fp32URL = dirURL.appendingPathComponent("model.onnx")
            let tokensBytes = regularFileSize(at: tokensURL) ?? 0
            let modelBytes = max(regularFileSize(at: int8URL) ?? 0, regularFileSize(at: fp32URL) ?? 0)
            guard tokensBytes > 0 && modelBytes > 0 else {
                return VoiceModelReadinessItem(id: "sense_voice", label: "SenseVoiceSmall 语音模型", path: resolved, exists: false, sizeBytes: 0)
            }
            var totalBytes: Int64 = 0
            if let children = try? fm.contentsOfDirectory(
                at: dirURL,
                includingPropertiesForKeys: [.isRegularFileKey, .isSymbolicLinkKey, .fileSizeKey],
                options: [.skipsHiddenFiles]
            ) {
                for child in children {
                    if let sz = regularFileSize(at: child) {
                        totalBytes += sz
                    }
                }
            }
            return VoiceModelReadinessItem(
                id: "sense_voice",
                label: "SenseVoiceSmall 语音模型",
                path: resolved,
                exists: totalBytes > 0,
                sizeBytes: totalBytes
            )
        }

        let binDirResolved = resolveTemplatePath(integrations.sherpaOnnxBinDir, assistantHome: assistantHome)
        let sherpaBinPath = binDirResolved.isEmpty
            ? ""
            : URL(fileURLWithPath: binDirResolved, isDirectory: true)
                .appendingPathComponent("sherpa-onnx-offline", isDirectory: false)
                .path

        return VoiceModelReadiness(
            senseVoice: inspectSenseVoiceDir(voiceConfig.senseVoiceModelDir),
            segmentation: inspectFile(id: "segmentation", label: "pyannote 说话人分段模型", rawPath: voiceConfig.segmentationModelPath),
            speakerEmbedding: inspectFile(id: "speaker_embedding", label: "CAM++ 声纹特征模型", rawPath: voiceConfig.speakerEmbeddingModelPath),
            whisperGgml: inspectFile(id: "whisper_ggml", label: "ggml Whisper 备选模型", rawPath: voiceConfig.whisperModelPath),
            sherpaBinary: inspectFile(id: "sherpa_binary", label: "sherpa-onnx 离线引擎", rawPath: sherpaBinPath, requireExecutable: true)
        )
    }

    public static func listPendingAudioFiles(
        in inboxDir: URL,
        allowedExtensions: Set<String>
    ) -> [PendingVoiceFile] {
        let fm = FileManager.default
        guard let entries = try? fm.contentsOfDirectory(
            at: inboxDir,
            includingPropertiesForKeys: [.isRegularFileKey, .isSymbolicLinkKey, .fileSizeKey, .contentModificationDateKey],
            options: [.skipsHiddenFiles]
        ) else {
            return []
        }

        var files: [PendingVoiceFile] = []
        for url in entries {
            let name = url.lastPathComponent
            let lower = name.lowercased()
            if name.hasPrefix(".") || lower.hasSuffix(".tmp") || lower == ".recording.tmp" {
                continue
            }
            let ext = url.pathExtension.lowercased()
            guard allowedExtensions.contains(ext) else { continue }
            guard let vals = try? url.resourceValues(
                forKeys: [.isRegularFileKey, .isSymbolicLinkKey, .fileSizeKey, .contentModificationDateKey]
            ),
                  vals.isSymbolicLink != true,
                  vals.isRegularFile == true else {
                continue
            }
            files.append(
                PendingVoiceFile(
                    url: url,
                    filename: name,
                    sizeBytes: Int64(max(0, vals.fileSize ?? 0)),
                    modifiedAt: vals.contentModificationDate ?? .distantPast
                )
            )
        }
        return files.sorted { lhs, rhs in
            if lhs.modifiedAt != rhs.modifiedAt {
                return lhs.modifiedAt > rhs.modifiedAt
            }
            return lhs.filename.localizedStandardCompare(rhs.filename) == .orderedAscending
        }
    }
}

public struct PersonaMetricsSnapshot: Sendable, Equatable {
    public var totalEpisodes: Int
    public var draftReplyCount: Int
    public var directAdoptCount: Int
    public var directAdoptRate: Double
    public var avgEditDistanceRatio: Double
    public var editDistanceSampleCount: Int
    public var confirmedRulesCount: Int
    public var candidateRulesCount: Int
    public var episodesByBucket: [String: Int]

    public init(
        totalEpisodes: Int = 0,
        draftReplyCount: Int = 0,
        directAdoptCount: Int = 0,
        directAdoptRate: Double = 0,
        avgEditDistanceRatio: Double = 0,
        editDistanceSampleCount: Int = 0,
        confirmedRulesCount: Int = 0,
        candidateRulesCount: Int = 0,
        episodesByBucket: [String: Int] = [:]
    ) {
        self.totalEpisodes = totalEpisodes
        self.draftReplyCount = draftReplyCount
        self.directAdoptCount = directAdoptCount
        self.directAdoptRate = directAdoptRate
        self.avgEditDistanceRatio = avgEditDistanceRatio
        self.editDistanceSampleCount = editDistanceSampleCount
        self.confirmedRulesCount = confirmedRulesCount
        self.candidateRulesCount = candidateRulesCount
        self.episodesByBucket = episodesByBucket
    }

    public static func compute(
        episodes: [BehaviorEpisodeRecord],
        rules: [PersonaRuleRecord]
    ) -> PersonaMetricsSnapshot {
        var byBucket: [String: Int] = [:]
        var draftReplies = 0
        var directAdopts = 0
        var editSum = 0.0
        var editCount = 0

        for ep in episodes {
            let bucket = ep.audienceBucket.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            if !bucket.isEmpty {
                byBucket[bucket, default: 0] += 1
            }
            let hasDraft = !ep.aiDraft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            if hasDraft && ep.userAction.lowercased() == "reply" {
                draftReplies += 1
                if let ratio = ep.editDistanceRatio {
                    let clamped = min(max(ratio, 0.0), 1.0)
                    editSum += clamped
                    editCount += 1
                    if clamped <= 0.15 {
                        directAdopts += 1
                    }
                }
            }
        }

        let confirmed = rules.filter { $0.status == "confirmed" }.count
        let candidate = rules.filter { $0.status == "candidate" }.count
        let adoptRate = draftReplies > 0 ? Double(directAdopts) / Double(draftReplies) : 0.0
        let avgEdit = editCount > 0 ? editSum / Double(editCount) : 0.0

        return PersonaMetricsSnapshot(
            totalEpisodes: episodes.count,
            draftReplyCount: draftReplies,
            directAdoptCount: directAdopts,
            directAdoptRate: adoptRate,
            avgEditDistanceRatio: avgEdit,
            editDistanceSampleCount: editCount,
            confirmedRulesCount: confirmed,
            candidateRulesCount: candidate,
            episodesByBucket: byBucket
        )
    }
}

// MARK: - Human-Readable Source Display Formatter

public enum SourceDisplayFormatter {
    public static func extractChatNames(from entities: EntitiesConfig) -> [String: String] {
        var result: [String: String] = [:]
        if let catalog = entities.extraFields["chat_catalog"]?.objectValue {
            for (cid, val) in catalog {
                if let name = val.objectValue?["name"]?.stringValue?.trimmingCharacters(in: .whitespacesAndNewlines),
                   !name.isEmpty {
                    result[cid] = name
                }
            }
        }
        if let wechatChats = entities.extraFields["wechat_chats"]?.objectValue {
            for (cid, val) in wechatChats {
                let raw = val.stringValue ?? val.objectValue?["name"]?.stringValue
                if let name = raw?.trimmingCharacters(in: .whitespacesAndNewlines), !name.isEmpty {
                    result[cid] = name
                }
            }
        }
        if let chatNames = entities.extraFields["chat_names"]?.objectValue {
            for (cid, val) in chatNames {
                if let name = val.stringValue?.trimmingCharacters(in: .whitespacesAndNewlines), !name.isEmpty {
                    result[cid] = name
                }
            }
        }
        for contact in entities.contacts {
            guard let name = contact["name"]?.stringValue?.trimmingCharacters(in: .whitespacesAndNewlines),
                  !name.isEmpty else { continue }
            for key in ["chat_id", "wechat_id", "whatsapp_jid", "feishu_open_id"] {
                if let cid = contact[key]?.stringValue?.trimmingCharacters(in: .whitespacesAndNewlines), !cid.isEmpty {
                    result[cid] = name
                }
            }
        }
        return result
    }

    public static func displayName(
        channel: String,
        chatId: String,
        sourceRef: String,
        chatNames: [String: String]
    ) -> String {
        let ch = channel.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let rawChatId = chatId.trimmingCharacters(in: .whitespacesAndNewlines)
        let rawRef = sourceRef.trimmingCharacters(in: .whitespacesAndNewlines)

        let refTokens = rawRef.split(separator: ":", omittingEmptySubsequences: false).map(String.init)
        let refFirst = refTokens.first?.lowercased() ?? ""
        let refSecond = refTokens.count >= 2 ? refTokens[1].lowercased() : ""

        let inferredChannel: String
        if !ch.isEmpty {
            inferredChannel = ch
        } else if (refFirst == "feishu" || refFirst == "lark") && refSecond == "task" {
            inferredChannel = "feishu_task"
        } else if (refFirst == "feishu" || refFirst == "lark") && refSecond == "mail" {
            inferredChannel = "feishu_mail"
        } else if (refFirst == "feishu" || refFirst == "lark") && refSecond == "calendar" {
            inferredChannel = "feishu_calendar"
        } else if ["feishu", "feishu_task", "feishu_mail", "feishu_calendar", "lark", "wechat", "whatsapp", "dev", "github", "git", "voice", "invoice", "mail", "email", "calendar"].contains(refFirst) {
            inferredChannel = refFirst
        } else if rawChatId.hasPrefix("oc_") || rawRef.contains("oc_") {
            inferredChannel = "feishu"
        } else if rawChatId.hasSuffix("@chatroom") || rawChatId.hasPrefix("wxid_") {
            inferredChannel = "wechat"
        } else if rawChatId.hasSuffix("@g.us") || rawChatId.hasSuffix("@s.whatsapp.net") {
            inferredChannel = "whatsapp"
        } else {
            inferredChannel = ""
        }

        let isMailRef = inferredChannel == "mail" || inferredChannel == "email" || inferredChannel == "feishu_mail"
            || ((refFirst == "feishu" || refFirst == "lark") && refSecond == "mail")
        let isTaskRef = inferredChannel == "feishu_task"
            || ((refFirst == "feishu" || refFirst == "lark") && refSecond == "task")
        let isCalendarRef = inferredChannel == "feishu_calendar" || inferredChannel == "calendar"
            || ((refFirst == "feishu" || refFirst == "lark") && refSecond == "calendar")
        let platform = platformLabel(for: inferredChannel, isMail: isMailRef, isTask: isTaskRef, isCalendar: isCalendarRef)

        // Collect candidate chat IDs and any inline readable label embedded in sourceRef (e.g. wechat:123@chatroom:群名).
        var candidateIds: [String] = []
        var inlineLabel: String?

        if !rawChatId.isEmpty {
            candidateIds.append(rawChatId)
        }

        if !rawRef.isEmpty {
            candidateIds.append(rawRef)
            if refTokens.count >= 3 {
                let second = refTokens[1].trimmingCharacters(in: .whitespacesAndNewlines)
                let third = refTokens[2].trimmingCharacters(in: .whitespacesAndNewlines)
                let restAfter2 = refTokens.dropFirst(2).joined(separator: ":").trimmingCharacters(in: .whitespacesAndNewlines)
                let restAfter3 = refTokens.dropFirst(3).joined(separator: ":").trimmingCharacters(in: .whitespacesAndNewlines)
                if ["chat", "dm", "group", "room"].contains(second.lowercased()) {
                    if !third.isEmpty {
                        candidateIds.append(third)
                    }
                    if !restAfter3.isEmpty && !isOpaqueIdentifier(restAfter3) {
                        inlineLabel = restAfter3
                    }
                } else if ["task", "mail", "calendar"].contains(second.lowercased()) {
                    if !restAfter2.isEmpty && !isOpaqueIdentifier(restAfter2) {
                        inlineLabel = restAfter2
                    }
                } else {
                    if !second.isEmpty {
                        candidateIds.append(second)
                    }
                    if !restAfter2.isEmpty && !isOpaqueIdentifier(restAfter2) {
                        inlineLabel = restAfter2
                    }
                }
            } else if refTokens.count == 2 {
                let tail = refTokens[1].trimmingCharacters(in: .whitespacesAndNewlines)
                if !tail.isEmpty {
                    candidateIds.append(tail)
                    if !isOpaqueIdentifier(tail) {
                        inlineLabel = tail
                    }
                }
            } else if !isOpaqueIdentifier(rawRef) {
                inlineLabel = rawRef
            }
        }

        // Normalize candidates (also strip trailing `/msg_id` if present) and look up in chatNames.
        for candidate in candidateIds {
            let cleaned = stripKnownPrefixes(candidate)
            let slashBase = cleaned.split(separator: "/", maxSplits: 1).first.map(String.init) ?? cleaned
            for key in [candidate, cleaned, slashBase] where !key.isEmpty {
                if let mapped = chatNames[key]?.trimmingCharacters(in: .whitespacesAndNewlines), !mapped.isEmpty {
                    return platform.isEmpty ? mapped : "\(platform) · \(mapped)"
                }
            }
        }

        if let inlineLabel, !inlineLabel.isEmpty {
            return platform.isEmpty ? inlineLabel : "\(platform) · \(inlineLabel)"
        }

        if !platform.isEmpty {
            if isMailRef || isTaskRef || isCalendarRef {
                return platform
            }
            let joined = (rawChatId + " " + rawRef).lowercased()
            if joined.contains("@chatroom") || joined.contains("@g.us") || joined.contains("oc_") {
                return "\(platform) · 群聊"
            }
            if joined.contains("wxid_") || joined.contains("@s.whatsapp.net") || joined.contains("ou_") {
                return "\(platform) · 私聊"
            }
            return platform
        }

        return "—"
    }

    private static func platformLabel(for channel: String, isMail: Bool, isTask: Bool, isCalendar: Bool) -> String {
        if isTask { return "飞书任务" }
        if isCalendar {
            return channel.contains("feishu") || channel.contains("lark") || channel == "calendar" ? "飞书日历" : "日历"
        }
        if isMail {
            return channel.contains("feishu") || channel.contains("lark") ? "飞书邮件" : "邮件"
        }
        switch channel {
        case "feishu", "lark": return "飞书"
        case "feishu_task": return "飞书任务"
        case "feishu_mail": return "飞书邮件"
        case "feishu_calendar": return "飞书日历"
        case "wechat": return "微信"
        case "whatsapp": return "WhatsApp"
        case "dev", "github", "git": return "研发与 Git"
        case "voice": return "录音纪要"
        case "invoice": return "发票"
        default: return channel
        }
    }

    private static func stripKnownPrefixes(_ raw: String) -> String {
        let prefixes = [
            "feishu:chat:", "feishu:dm:", "feishu:group:", "feishu:task:", "feishu:mail:", "feishu:calendar:", "feishu:",
            "lark:chat:", "lark:task:", "lark:mail:", "lark:calendar:", "lark:",
            "wechat:chat:", "wechat:dm:", "wechat:",
            "whatsapp:chat:", "whatsapp:"
        ]
        let lower = raw.lowercased()
        for prefix in prefixes where lower.hasPrefix(prefix) {
            return String(raw.dropFirst(prefix.count))
        }
        return raw
    }

    private static func isOpaqueIdentifier(_ s: String) -> Bool {
        let trimmed = s.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return true }
        let lower = trimmed.lowercased()
        if lower.hasPrefix("oc_") || lower.hasPrefix("om_") || lower.hasPrefix("ou_")
            || lower.hasPrefix("on_") || lower.hasPrefix("cli_") || lower.hasPrefix("wxid_")
            || lower.hasPrefix("msg_") || lower.hasPrefix("task_") || lower.hasPrefix("evt_") {
            return true
        }
        if lower.hasSuffix("@chatroom") || lower.hasSuffix("@g.us")
            || lower.hasSuffix("@s.whatsapp.net") || lower.hasSuffix("@lid") {
            return true
        }
        if UUID(uuidString: trimmed) != nil {
            return true
        }
        if trimmed.allSatisfy(\.isNumber) && trimmed.count >= 6 {
            return true
        }
        // Long ASCII token with no spaces or path/issue markers looks like an opaque hash/ID.
        if trimmed.count >= 20
            && !trimmed.contains(" ")
            && !trimmed.contains("/")
            && !trimmed.contains("#")
            && !trimmed.contains(".")
            && trimmed.unicodeScalars.allSatisfy({ $0.isASCII }) {
            return true
        }
        return false
    }
}

// MARK: - Human-Readable Runtime Copy Formatters

public enum RuntimeDisplayFormatter {
    private static let clipboardRedactionRules: [(NSRegularExpression, String)] = {
        let patterns: [(String, String)] = [
            ("(?i)(bearer\\s+)[A-Za-z0-9._\\-+/=]{16,}", "$1[TOKEN]"),
            ("(?i)(basic\\s+)[A-Za-z0-9+/=]{12,}", "$1[TOKEN]"),
            ("(?<![A-Za-z0-9])sk-[A-Za-z0-9_\\-]{16,}(?![A-Za-z0-9_\\-])", "[TOKEN]"),
            ("(?<![A-Za-z0-9])ghp_[A-Za-z0-9]{20,}(?![A-Za-z0-9])", "[TOKEN]"),
            ("(?<![A-Za-z0-9])github_pat_[A-Za-z0-9_]{20,}(?![A-Za-z0-9_])", "[TOKEN]"),
            ("(?<![A-Za-z0-9])xox[baprs]-[A-Za-z0-9\\-]{16,}(?![A-Za-z0-9\\-])", "[TOKEN]"),
            ("(?<![A-Za-z0-9])AKIA[0-9A-Z]{16}(?![A-Za-z0-9])", "[TOKEN]"),
            ("(?i)(https?://)[^/@\\s:]+:[^/@\\s]+@", "$1[REDACTED]@"),
            ("(?i)([?&](?:api[_\\-]?key|access_token|token|secret|password|key)=)[^&\\s#]+", "$1[REDACTED]"),
            ("(?i)\\b(api[_\\-]?key|secret|password|access_token)([\"']?[\\s:=]+[\"']?)[^\\s\"'&,;]{6,}", "$1$2[SECRET]"),
            ("(?i)(?<![A-Z0-9])[1-9]\\d{5}(?:18|19|20)\\d{2}(?:0[1-9]|1[0-2])(?:0[1-9]|[12]\\d|3[01])\\d{3}[\\dXx](?![A-Z0-9])", "[ID_CARD]"),
            ("(?i)(?<![A-Z0-9])[0-9A-HJ-NPQRTUWXY]{2}\\d{6}[0-9A-HJ-NPQRTUWXY]{10}(?![A-Z0-9])", "[TAX_ID]"),
            ("(?<![A-Za-z0-9])\\d{4}[\\s\\-]?\\d{4}[\\s\\-]?\\d{4}[\\s\\-]?\\d{4}(?:[\\s\\-]?\\d{1,3})?(?![A-Za-z0-9])", "[BANK_ACCT]"),
            ("(?<![A-Za-z0-9])\\+[1-9]\\d{6,14}(?![A-Za-z0-9])", "[PHONE]"),
            ("(?<!\\d)0\\d{2,3}-\\d{7,8}(?!\\d)", "[PHONE]"),
            ("(?<!\\d)1[3-9]\\d[\\s\\-]?\\d{4}[\\s\\-]?\\d{4}(?!\\d)", "[PHONE]"),
            ("(?i)(验证码|动态码|校验码|otp|code)([\"']?[\\s:：=为是]{0,4}[\"']?)(\\d{4,8})(?!\\d)", "$1$2[OTP]")
        ]
        return patterns.compactMap { pattern, replacement in
            guard let regex = try? NSRegularExpression(pattern: pattern) else { return nil }
            return (regex, replacement)
        }
    }()

    public static func redactForClipboard(_ raw: String) -> String {
        var text = raw
        for (regex, replacement) in clipboardRedactionRules {
            let range = NSRange(text.startIndex..<text.endIndex, in: text)
            text = regex.stringByReplacingMatches(in: text, range: range, withTemplate: replacement)
        }
        return text
    }
    public static func humanDuration(ms: Int64) -> String {
        if ms < 1000 {
            return "< 1 秒"
        }
        if ms < 60_000 {
            return String(format: "%.1f 秒", Double(ms) / 1000.0)
        }
        let totalSec = ms / 1000
        let hours = totalSec / 3600
        let mins = (totalSec % 3600) / 60
        let secs = totalSec % 60
        if hours > 0 {
            return mins > 0 ? "\(hours) 小时 \(mins) 分" : "\(hours) 小时"
        }
        return secs > 0 ? "\(mins) 分 \(secs) 秒" : "\(mins) 分"
    }

    private static func formatScaledNumber(_ value: Double, decimals: Int) -> String {
        let formatted = String(format: "%.\(decimals)f", value)
        guard formatted.contains(".") else { return formatted }
        var s = formatted
        while s.hasSuffix("0") { s.removeLast() }
        if s.hasSuffix(".") { s.removeLast() }
        return s
    }

    /// Formats token counts with automatic Chinese unit scaling (`Token` → `万` → `亿`)
    /// and clean rounding carry-over (e.g. `99_995_000` → `1亿`, never `10000万`).
    public static func compactTokenCount(_ tokens: Int) -> String {
        formatTokenCount(tokens, spacedUnit: false)
    }

    private static func formatTokenCount(_ tokens: Int, spacedUnit: Bool) -> String {
        let safe = max(0, tokens)
        if safe < 10_000 {
            return "\(safe)"
        }
        let unitSep = spacedUnit ? " " : ""
        let wan = Double(safe) / 10_000.0
        if wan < 1_000.0 {
            let roundedWan = (wan * 10.0).rounded() / 10.0
            if roundedWan >= 1_000.0 {
                return "\(Int(roundedWan.rounded()))\(unitSep)万"
            }
            return "\(formatScaledNumber(roundedWan, decimals: 1))\(unitSep)万"
        }
        if wan < 10_000.0 {
            let roundedWanInt = wan.rounded()
            if roundedWanInt >= 10_000.0 {
                return "1\(unitSep)亿"
            }
            return "\(Int(roundedWanInt))\(unitSep)万"
        }
        let yi = Double(safe) / 100_000_000.0
        if yi < 100.0 {
            let roundedYi = (yi * 100.0).rounded() / 100.0
            if roundedYi >= 100.0 {
                return "\(Int(roundedYi.rounded()))\(unitSep)亿"
            }
            return "\(formatScaledNumber(roundedYi, decimals: 2))\(unitSep)亿"
        }
        return "\(Int(yi.rounded()))\(unitSep)亿"
    }

    public static func humanTokenCount(_ tokens: Int) -> String {
        let safe = max(0, tokens)
        return "约 \(formatTokenCount(safe, spacedUnit: true)) Token"
    }

    private static let formatterLock = NSLock()
    private static let isoFracFormatter: ISO8601DateFormatter = {
        let f = ISO8601DateFormatter()
        f.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        return f
    }()
    private static let isoPlainFormatter: ISO8601DateFormatter = {
        let f = ISO8601DateFormatter()
        f.formatOptions = [.withInternetDateTime]
        return f
    }()
    private static let parseDateFormatters: [DateFormatter] = ["yyyy-MM-dd HH:mm:ss", "yyyy-MM-dd HH:mm", "yyyy-MM-dd"].map { pattern in
        let f = DateFormatter()
        f.locale = Locale(identifier: "en_US_POSIX")
        f.timeZone = TimeZone.current
        f.dateFormat = pattern
        return f
    }
    private static var localFormattersCache: [String: DateFormatter] = [:]

    public static func parseTimestamp(_ raw: String) -> Date? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        formatterLock.lock()
        defer { formatterLock.unlock() }
        if let d = isoFracFormatter.date(from: trimmed) { return d }
        if let d = isoPlainFormatter.date(from: trimmed) { return d }
        for f in parseDateFormatters {
            if let d = f.date(from: trimmed) { return d }
        }
        return nil
    }

    public static func humanRelativeTime(_ iso: String, now: Date = Date(), allowJustNow: Bool = true) -> String {
        let trimmed = iso.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return "—" }
        guard let date = parseTimestamp(trimmed) else { return trimmed }

        let delta = now.timeIntervalSince(date)
        if allowJustNow && delta >= -30 && delta < 60 {
            return "刚刚"
        }
        let cal = Calendar.current
        let hhmm = formatLocal(date, "HH:mm")
        if cal.isDate(date, inSameDayAs: now) {
            return "今天 \(hhmm)"
        }
        if let yesterday = cal.date(byAdding: .day, value: -1, to: now), cal.isDate(date, inSameDayAs: yesterday) {
            return "昨天 \(hhmm)"
        }
        if cal.component(.year, from: date) == cal.component(.year, from: now) {
            return formatLocal(date, "MM-dd HH:mm")
        }
        return formatLocal(date, "yyyy-MM-dd HH:mm")
    }

    public static func formatShortTimestamp(_ raw: String, now: Date = Date()) -> String {
        humanRelativeTime(raw, now: now, allowJustNow: false)
    }

    /// Extracts human-readable `body_summary` from pending-queue JSON payloads without leaking raw JSON.
    public static func extractPayloadSummary(_ raw: String) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return "" }
        if let data = trimmed.data(using: .utf8),
           let obj = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] {
            for key in ["body_summary", "summary"] {
                if let text = (obj[key] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines),
                   !text.isEmpty {
                    return text
                }
            }
            return ""
        }
        if trimmed.hasPrefix("{") || trimmed.hasPrefix("[") {
            return ""
        }
        return trimmed
    }

    public static func humanizeSample(_ raw: String) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return "" }
        // Already-structured Chinese coverage summaries may contain arbitrary group/repo names
        // (e.g. "digest-webhook" or "; "), so return them untouched.
        if trimmed.hasPrefix("已巡检") || trimmed.hasPrefix("巡检范围：") || trimmed.hasPrefix("白名单监控") {
            return trimmed
        }
        if trimmed.lowercased().hasPrefix("hourly p0 radar partial") {
            return humanizeSampleSegment(trimmed)
        }
        if trimmed.contains("; ") {
            let parts = trimmed
                .components(separatedBy: "; ")
                .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
                .filter { !$0.isEmpty }
                .map { humanizeSampleSegment($0) }
            if !parts.isEmpty {
                return parts.joined(separator: "；")
            }
        }
        return humanizeSampleSegment(trimmed)
    }

    private static func humanizeSampleSegment(_ trimmed: String) -> String {
        if trimmed.hasPrefix("已巡检") || trimmed.hasPrefix("巡检范围：") || trimmed.hasPrefix("白名单监控") {
            return trimmed
        }
        let lower = trimmed.lowercased()

        if lower.contains("whitelist") {
            return "未勾选监控群聊（请到「设置 → 监测范围」添加）"
        }
        if lower.contains("mcp_url not configured") {
            return "未配置微信本地连接（请到「设置 → 监测范围」检查）"
        }
        if lower.contains("db_path not configured") {
            return "未设置 WhatsApp 数据库路径（请到「设置 → 监测范围」配置）"
        }
        if lower.contains("feishu channels not configured") {
            return "未勾选飞书监控群聊（请到「设置 → 监测范围」添加）"
        }
        if lower.contains("dev channels not configured") {
            return "未配置研发监控范围（请到「设置 → 监测范围」添加）"
        }
        if lower.contains("invoice.root_dir not configured") {
            return "未设置发票归档目录（请到「设置 → 发票报销」填写）"
        }
        if lower.contains("not configured") {
            return "尚未完成通道配置（请前往「偏好设置」）"
        }
        if lower.contains("whatsapp unchanged") || lower.contains("feishu idle") || lower.contains("0 new events") {
            return "暂无新增消息"
        }
        if lower.contains("dev idle") {
            return "暂无新的代码或仓库动态"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"max_pk=\d+,\s*(\d+)\s+messages?\s+inserted\s+across\s+(\d+)\s+pages?\s*\(\s*partial:\s*more\s+pending\s*\)"#), m.count >= 2 {
            let count = Int(m[0]) ?? 0
            let pages = Int(m[1]) ?? 0
            return "部分成功：已拉取 \(pages) 页，新采集 \(count) 条 WhatsApp 消息（仍有待同步）"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"max_pk=\d+,\s*(\d+)\s+messages?\s+inserted\s*\(\s*(\d+)\s+pages?,\s*more\s+pending\s*\)"#), m.count >= 2 {
            let count = Int(m[0]) ?? 0
            let pages = Int(m[1]) ?? 0
            return "已拉取 \(pages) 页，新采集 \(count) 条 WhatsApp 消息（仍有待同步）"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"max_pk=\d+,\s*(\d+)\s+messages?\s+inserted\b"#), m.count >= 1 {
            let count = Int(m[0]) ?? 0
            return count == 0 ? "暂无新增 WhatsApp 消息" : "新采集 \(count) 条 WhatsApp 消息"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"hourly\s+p0\s+radar\s+triaged\s+(\d+)\s+candidate\s+events?\s*\(\s*(\d+)\s+p0\s+alerts?\s*\)"#), m.count >= 2 {
            let candidates = Int(m[0]) ?? 0
            let alerts = Int(m[1]) ?? 0
            return alerts == 0
                ? "紧急雷达已筛查 \(candidates) 条候选消息（无 P0 告警）"
                : "紧急雷达已筛查 \(candidates) 条候选消息，触发 \(alerts) 条 P0 告警"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"hourly\s+p0\s+radar\s+partial\s*\(\s*(\d+)\s+candidate\s+events?(?:,\s*llm_err=([\s\S]+))?\s*\)$"#), m.count >= 1 {
            let candidates = Int(m[0]) ?? 0
            let errDetail = m.count >= 2 ? m[1].trimmingCharacters(in: .whitespacesAndNewlines) : ""
            if errDetail.isEmpty {
                return "紧急雷达筛查部分失败（候选 \(candidates) 条，模型服务异常）"
            }
            return "紧急雷达筛查部分失败（候选 \(candidates) 条：\(humanizeErrorSegment(errDetail, chatNames: nil))）"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"digest\s+written\s+to\s+daily/([^\s(]+)\s*\(\s*(\d+)\s+events?,\s*(\d+)\s+warnings?(,\s*degraded)?\s*\)"#), m.count >= 3 {
            let file = m[0]
            let events = Int(m[1]) ?? 0
            let warnings = Int(m[2]) ?? 0
            let degraded = m.count >= 4 && !m[3].isEmpty
            return degraded
                ? "已生成降级晨报 \(file)（\(events) 条动态，\(warnings) 项告警）"
                : "已生成晨报 \(file)（\(events) 条动态，\(warnings) 项告警）"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"weekly\s+review\s+written\s+to\s+weekly/([^\s(]+)(\s*\(degraded\))?\s*$"#), m.count >= 1 {
            let degraded = m.count >= 2 && !m[1].isEmpty
            return degraded ? "已生成降级周报 \(m[0])" : "已生成周报 \(m[0])"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"monthly\s+draft\s+written\s+to\s+monthly/([^\s(]+)(\s*\(degraded\))?\s*$"#), m.count >= 1 {
            let degraded = m.count >= 2 && !m[1].isEmpty
            return degraded ? "已生成降级月报 \(m[0])" : "已生成月报 \(m[0])"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"persona\s+weekly\s+synthesis:\s*(\d+)\s+rule\(s\)\s+upserted,\s*(\d+)\s+confirm\s+card\(s\)\s+sent"#), m.count >= 2 {
            return "AI 分身周度提炼：更新 \(m[0]) 条规则，推送 \(m[1]) 张确认卡"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"persona\s+pairing:\s*(\d+)\s+episode\(s\),\s*(\d+)\s+auto-closed"#), m.count >= 2 {
            return "AI 分身学习：配对 \(m[0]) 条样本，自动闭环 \(m[1]) 条待办"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"persona\s+cold-start\s+synthesis:\s*(\d+)\s+rule\(s\)\s+upserted"#), m.count >= 1 {
            return "AI 分身冷启动：提炼 \(m[0]) 条候选规则"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"sent\s+(\d+)\s+persona\s+reply\s+draft\s+card\(s\)"#), m.count >= 1 {
            return "已推送 \(m[0]) 张 AI 回复草稿卡"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"retention:\s*pruned\s+(\d+)\s+event\(s\),\s*(\d+)\s+backup\(s\),\s*(\d+)\s+log\(s\)"#), m.count >= 3 {
            return "日常清理：事件 \(m[0]) 条、备份 \(m[1]) 份、日志 \(m[2]) 份"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"re-alerted\s+(\d+)\s+due\s+snoozed\s+p0\s+item\(s\)"#), m.count >= 1 {
            return "已重新提醒 \(m[0]) 条到期延后的 P0 事项"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"hourly\s+health\s+check\s+complete\s*\(\s*(\d+)\s+warnings?\s*\)"#), m.count >= 1 {
            return "每小时健康自检完成（\(m[0]) 项告警）"
        }
        if lower == "daily digest gated until 09:00" {
            return "晨报将在 09:00 后生成"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"daily\s+digest\s+already\s+sent\s+for\s+(\d{4}-\d{2}-\d{2})"#), m.count >= 1 {
            return "\(m[0]) 晨报已发送"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"(\d+)\s+feishu\s+events?\s+inserted\s*\(\s*scanned\s+(\d+)\s*/\s*(\d+)\s+chats?\s*\)"#), m.count >= 3 {
            let events = Int(m[0]) ?? 0
            let scanned = Int(m[1]) ?? 0
            let total = Int(m[2]) ?? 0
            if events == 0 {
                return "已巡检 \(scanned)/\(total) 群，暂无新增消息"
            }
            return "已巡检 \(scanned)/\(total) 群，新采集 \(events) 条飞书与邮件消息"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"(\d+)\s+feishu\s+events?\s+inserted\b"#), m.count >= 1 {
            let events = Int(m[0]) ?? 0
            return events == 0 ? "暂无新增飞书与邮件消息" : "新采集 \(events) 条飞书与邮件消息"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"(\d+)\s+dev\s+events?\s+inserted\b"#), m.count >= 1 {
            let events = Int(m[0]) ?? 0
            return events == 0 ? "暂无新增研发动态" : "新采集 \(events) 条研发动态"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"^\[dry-run\]\s+invoice\b.*?scanned=(\d+).*?would_ingest=(\d+).*?skipped=(\d+)"#), m.count >= 3 {
            let scanned = Int(m[0]) ?? 0
            let wouldIngest = Int(m[1]) ?? 0
            let skipped = Int(m[2]) ?? 0
            if scanned == 0 {
                return "仅预览：暂无新增发票"
            }
            return "仅预览：扫描 \(scanned) 条，待入库 \(wouldIngest) 张，跳过 \(skipped) 条"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"^\[dry-run\]\s+voice\b.*?scanned=(\d+).*?would_process=(\d+)"#), m.count >= 2 {
            let scanned = Int(m[0]) ?? 0
            let wouldProcess = Int(m[1]) ?? 0
            if scanned == 0 {
                return "仅预览：暂无新增录音"
            }
            return "仅预览：扫描 \(scanned) 条录音，待处理 \(wouldProcess) 条"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"(\d+)\s+chats?\s+scanned[^\d]*(\d+)\s+events?"#), m.count >= 2 {
            let chats = Int(m[0]) ?? 0
            let events = Int(m[1]) ?? 0
            if events == 0 {
                return "已巡检 \(chats) 个群，暂无新增消息"
            }
            return "已巡检 \(chats) 个群，新采集 \(events) 条消息"
        }
        if lower.hasPrefix("invoice "), let m = firstRegexGroups(in: trimmed, pattern: #"scanned=(\d+).*?inserted=(\d+)"#), m.count >= 2 {
            let scanned = Int(m[0]) ?? 0
            let inserted = Int(m[1]) ?? 0
            return inserted == 0 ? "已扫描 \(scanned) 份文件，暂无新发票" : "已扫描 \(scanned) 份，新处理 \(inserted) 份发票"
        }
        if lower.hasPrefix("voice "), let m = firstRegexGroups(in: trimmed, pattern: #"scanned=(\d+).*?processed=(\d+)"#), m.count >= 2 {
            let scanned = Int(m[0]) ?? 0
            let processed = Int(m[1]) ?? 0
            return processed == 0 ? "收件箱暂无新录音" : "已转写 \(processed) 份录音（共扫描 \(scanned) 份）"
        }
        if lower == "cursor advanced (from_now)" {
            return "已从当前时间重置游标"
        }
        if lower == "globally paused" {
            return "已开启全局暂停"
        }
        if lower.contains("not configured") {
            return "通道尚未配置"
        }
        if lower.contains("whitelist empty") || lower.contains("whitelist_jids empty") {
            return "未勾选任何监控群聊（已安全跳过）"
        }
        if lower.contains("digest") && (lower.contains("written") || lower.contains("generated") || lower.contains("ok")) {
            return "已完成晨报与系统自检"
        }
        return trimmed
    }

    public static func humanizeError(_ raw: String, chatNames: [String: String]? = nil) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return "" }
        if trimmed.contains("; ") {
            let parts = trimmed
                .components(separatedBy: "; ")
                .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
                .filter { !$0.isEmpty }
                .map { humanizeErrorSegment($0, chatNames: chatNames) }
            if !parts.isEmpty {
                return parts.joined(separator: "；")
            }
        }
        return humanizeErrorSegment(trimmed, chatNames: chatNames)
    }

    private static func humanizeErrorSegment(_ trimmed: String, chatNames: [String: String]?) -> String {
        if trimmed.localizedCaseInsensitiveContains("offline: no network") {
            return "当前无网络连接，巡检与总结已自动暂停，联网后自动恢复"
        }
        if trimmed.localizedCaseInsensitiveContains("flock busy") || trimmed.localizedCaseInsensitiveContains("task already running") {
            return "该任务正在运行中，请稍后再试"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"^task\s+timed\s+out\s+after\s+(\d+)\s*s$"#),
           let seconds = Int(m[0]) {
            return "本轮巡检超时（超过 \(seconds) 秒）"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"^chat\s+(\S+):\s*subprocess\s+error:\s*(\S+)\s+failed\s*\(\s*exit=([^,]+),\s*timed_out=(true|false)\s*\):\s*([\s\S]+)$"#), m.count >= 5 {
            let cid = m[0]
            let label = chatNames?[cid].flatMap { $0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? nil : $0 } ?? cid
            let cli = m[1]
            let timedOut = m[3].lowercased() == "true"
            let detail = m[4].trimmingCharacters(in: .whitespacesAndNewlines)
            if timedOut {
                let cleaned = detail.trimmingCharacters(in: CharacterSet(charactersIn: "{}[]() \t\r\n."))
                return cleaned.isEmpty ? "群「\(label)」调用 \(cli) 超时" : "群「\(label)」调用 \(cli) 超时（\(detail)）"
            }
            if cli.localizedCaseInsensitiveContains("lark-cli") && detail.localizedCaseInsensitiveContains("something went wrong") {
                return "群「\(label)」拉取失败（飞书接口临时异常）"
            }
            return "群「\(label)」调用 \(cli) 失败（退出码 \(m[2])）：\(detail)"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"^subprocess\s+error:\s*(\S+)\s+failed\s*\(\s*exit=([^,]+),\s*timed_out=(true|false)\s*\):\s*([\s\S]+)$"#), m.count >= 4 {
            let cli = m[0]
            let timedOut = m[2].lowercased() == "true"
            let detail = m[3].trimmingCharacters(in: .whitespacesAndNewlines)
            return timedOut ? "调用 \(cli) 超时" : "调用 \(cli) 失败（退出码 \(m[1])）：\(detail)"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"^repo\s+(\S+).*timed\s+out(?:\s+after\s+retry)?$"#), m.count >= 1 {
            return "仓库 \(m[0]) 拉取超时"
        }
        if trimmed.localizedCaseInsensitiveContains("LLM request failed") {
            return "大模型网关请求失败（请检查本机网关是否在线）"
        }
        if trimmed.localizedCaseInsensitiveContains("LLM output failed strict JSON schema") {
            return "大模型返回格式异常（未通过 JSON 校验）"
        }
        // Watchdog / Daemon / Health Chinese mappings
        if trimmed == "lark_event_connected is false in live non-paused mode" {
            return "飞书实时事件监听未连接（正式运行中）"
        }
        if trimmed == "daemon is paused" {
            return "后台常驻服务已处于暂停状态"
        }
        if trimmed == "globally paused" {
            return "已开启全局暂停"
        }
        if trimmed == "daemon is not running (locks/daemon.lock not held)" {
            return "后台常驻服务未运行"
        }
        if trimmed == "health.json reports db_integrity_ok=false" {
            return "健康状态报告本地数据库完整性异常"
        }
        if trimmed == "health.json is stale (>24h)" {
            return "健康状态超过 24 小时未更新"
        }
        if trimmed == "health.json is missing" {
            return "健康状态文件缺失"
        }
        if trimmed == "daemon.last_heartbeat_at is stale (>24h)" {
            return "后台服务心跳超过 24 小时未更新"
        }
        if trimmed == "missing task runner executable" {
            return "找不到任务执行程序，请检查安装包"
        }
        if trimmed == "scheduler semaphore closed" {
            return "调度器内部异常，请重启后台服务"
        }
        if trimmed == "DB/FTS5 integrity check failed" {
            return "本地数据库完整性或全文索引校验失败"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"^Low\s+disk\s+space:\s*([0-9.]+)\s*GB\s+free$"#) {
            return "磁盘空间不足（仅剩 \(m[0]) GB）"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"^(?:Daemon\s+)?high\s+FD\s+count:\s*(\d+)$"#) {
            return "打开文件句柄数偏高（\(m[0])）"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"^(?:Daemon\s+)?high\s+RSS\s+memory:\s*([0-9.]+)\s*MiB$"#) {
            return "后台内存占用偏高（\(m[0]) MB）"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"^(recurring issue|persona rule|voiceprint|voice record)\s+#(\d+)\s+not\s+found$"#), m.count >= 2 {
            let label: String = {
                switch m[0].lowercased() {
                case "recurring issue": return "复发问题"
                case "persona rule": return "习惯原则"
                case "voiceprint": return "声纹记录"
                default: return "录音记录"
                }
            }()
            return "未找到对应的\(label)（#\(m[1])）"
        }
        if trimmed.hasPrefix("wechat_poll_attachment:") {
            return "微信发票附件拉取失败：" + String(trimmed.dropFirst("wechat_poll_attachment:".count)).trimmingCharacters(in: .whitespaces)
        }
        if trimmed.hasPrefix("wechat_poll:") {
            return "微信群消息拉取失败：" + String(trimmed.dropFirst("wechat_poll:".count)).trimmingCharacters(in: .whitespaces)
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"^backfill_alert_pending:\s*(\d+)\s+unresolved\s+P1\s+alert"#) {
            return "台账回填告警待补发（\(m[0]) 条）"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"^audio\s+(\S+)\s+transcribe\s+failed:\s*([\s\S]+)$"#), m.count >= 2 {
            return "录音「\(m[0])」转写失败：\(m[1])"
        }
        if let m = firstRegexGroups(in: trimmed, pattern: #"^invoice_llm\(([^)]+)\):\s*([\s\S]+)$"#), m.count >= 2 {
            return "发票「\(m[0])」大模型解析失败：\(m[1])"
        }
        return trimmed
    }

    private static func formatLocal(_ date: Date, _ format: String) -> String {
        formatterLock.lock()
        defer { formatterLock.unlock() }
        let f: DateFormatter
        if let cached = localFormattersCache[format] {
            f = cached
        } else {
            let created = DateFormatter()
            created.locale = Locale(identifier: "en_US_POSIX")
            created.timeZone = TimeZone.current
            created.dateFormat = format
            localFormattersCache[format] = created
            f = created
        }
        return f.string(from: date)
    }

    private static func firstRegexGroups(in text: String, pattern: String) -> [String]? {
        guard let regex = try? NSRegularExpression(pattern: pattern, options: [.caseInsensitive]) else {
            return nil
        }
        let range = NSRange(text.startIndex..<text.endIndex, in: text)
        guard let match = regex.firstMatch(in: text, options: [], range: range), match.numberOfRanges >= 2 else {
            return nil
        }
        var groups: [String] = []
        for idx in 1..<match.numberOfRanges {
            let r = match.range(at: idx)
            if r.location == NSNotFound {
                groups.append("")
                continue
            }
            guard let swiftRange = Range(r, in: text) else { return nil }
            groups.append(String(text[swiftRange]))
        }
        return groups
    }
}

// MARK: - Cross-Component Compatibility Typealiases

public typealias RunRecord = AssistantRun
public typealias PendingQueueRecord = PendingQueueItem
public typealias InvoiceConfig = InvoiceChannelConfig
public typealias WechatConfig = WechatChannelConfig
public typealias HealthState = HealthSnapshot
