import AppKit
import AVFoundation
import CoreGraphics
import Darwin
import Foundation
import ServiceManagement
import SwiftUI
import WorkbenchBridge

public struct ChatCatalogItem: Identifiable, Sendable, Equatable {
    public var id: String { chatId }
    public let chatId: String
    public let name: String
    public let platform: String
    public let category: String
    public let activeTier: String
    public let lastActive: String
    public let external: Bool
}

public struct DmCandidateItem: Identifiable, Sendable, Equatable {
    public var id: String { chatId }
    public let chatId: String
    public let name: String
    public let source: String
    public let priority: String
}

public enum ConsoleTab: String, CaseIterable, Identifiable {
    case channels = "通道与参数"
    case logs = "执行记录与排查"
    case whitelist = "白名单与词典"
    case engine = "引擎与自检"

    public var id: String { rawValue }
}

public enum WorkspaceSection: String, CaseIterable, Identifiable, Hashable {
    case overview = "今日总览"
    case items = "待办事项"
    case promises = "承诺雷达"
    case issues = "复发问题"
    case persona = "AI 分身"
    case invoices = "发票报销"
    case voice = "录音纪要"
    case runtime = "通道与运行"

    public var id: String { rawValue }

    public var systemImage: String {
        switch self {
        case .overview: return "sun.max"
        case .items: return "checklist"
        case .promises: return "person.2.fill"
        case .issues: return "arrow.triangle.2.circlepath.circle"
        case .persona: return "brain.head.profile"
        case .invoices: return "doc.text"
        case .voice: return "waveform"
        case .runtime: return "waveform.path.ecg"
        }
    }
}

public enum SettingsPane: String, CaseIterable, Identifiable, Hashable {
    case general = "通用"
    case scope = "监测范围"
    case rules = "规则与词典"
    case invoices = "发票报销"
    case voice = "录音纪要"
    case engine = "AI 与诊断"

    public var id: String { rawValue }

    public var systemImage: String {
        switch self {
        case .general: return "gearshape"
        case .scope: return "checklist.checked"
        case .rules: return "text.book.closed"
        case .invoices: return "doc.text"
        case .voice: return "waveform"
        case .engine: return "cpu"
        }
    }
}

public struct UndoToastState: Equatable, Identifiable, Sendable {
    public enum Action: Equatable, Sendable {
        case itemStatus(id: Int64, previousStatus: String, previousSnoozedUntil: String = "")
        case promiseStatus(id: Int64, previousStatus: String)
    }

    public let id: UUID
    public let message: String
    public let action: Action

    public init(id: UUID = UUID(), message: String, action: Action) {
        self.id = id
        self.message = message
        self.action = action
    }
}

public enum OverallStatusLevel {
    case green
    case yellow
    case red

    public func menuBarSymbolName(paused: Bool) -> String {
        if paused { return "pause.circle" }
        switch self {
        case .green: return "sparkles"
        case .yellow: return "exclamationmark.circle"
        case .red: return "exclamationmark.triangle"
        }
    }

    public func shortLabel(paused: Bool) -> String {
        if paused { return "已暂停" }
        switch self {
        case .green: return "运行正常"
        case .yellow: return "需关注"
        case .red: return "存在异常"
        }
    }

    public var tintColor: Color {
        switch self {
        case .green: return .green
        case .yellow: return .orange
        case .red: return .red
        }
    }

    public var label: String {
        switch self {
        case .green: return "运行正常"
        case .yellow: return "降级 / 暂停 / 临期"
        case .red: return "异常 / 连续失败"
        }
    }
}

private enum EntitiesDiskLoadResult: Sendable {
    case missing
    case loaded(EntitiesConfig)
    case corrupt(String)
}

private enum DaemonReloadOutcome: Sendable {
    case reloaded
    case daemonOffline
    case failed(String)
}

private struct RefreshPayload: Sendable {
    let loadedConfig: MonitorConfig?
    let configLoadError: String?
    let entitiesResult: EntitiesDiskLoadResult
    let health: HealthSnapshot?
    let snapshot: DashboardSnapshot?
    let snapshotError: String?
    let snapshots: [ConfigSnapshotInfo]
    let daemonRunningTasks: Set<String>?
}

@MainActor
public final class WorkbenchViewModel: ObservableObject {
    public static let allowedAudioExtensions: Set<String> = [
        "m4a", "mp3", "wav", "ogg", "opus", "flac", "aac"
    ]
    public static let fullDiskAccessSettingsURL = "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles"

    @Published public var selectedTab: ConsoleTab = .channels
    @Published public var selectedSection: WorkspaceSection = .overview
    @Published public var selectedSettingsPane: SettingsPane = .general
    @Published public var selectedEngineSubTab: EngineSubTab = .model
    @Published public var selectedRuntimeTab: RuntimeTab = .channels
    @Published public var requestedRuntimeTaskId: String? = nil

    public enum EngineSubTab: String, CaseIterable, Identifiable, Hashable {
        case model = "模型与额度"
        case diagnostics = "权限与维护"
        public var id: String { rawValue }
    }

    public enum RuntimeTab: String, CaseIterable, Identifiable {
        case channels = "通道状态"
        case runs = "执行历史"
        case pending = "积压队列"
        case notifications = "通知防重"
        public var id: String { rawValue }
    }
    @Published public var selectedItemId: Int64?
    @Published public var selectedPromiseId: Int64?
    @Published public var itemPriorityQuickFilter: String = ""
    @Published public var itemFilterResetToken: Int = 0
    @Published public var recentVoiceRuns: [AssistantRun] = []
    @Published public var bindingSpeakerIds: Set<String> = []

    public func openItemsWorkspaceClearingFilters() {
        itemPriorityQuickFilter = ""
        itemFilterResetToken &+= 1
        selectedSection = .items
    }
    @Published public var config: MonitorConfig = MonitorConfig() {
        didSet {
            if !isApplyingLoadedConfig {
                hasUnsavedConfigEdits = (config != persistedConfig)
            }
        }
    }
    public private(set) var chatNameLookup: [String: String] = [:]
    private var lastRawChatNames: JSONValue?

    @Published public var entities: EntitiesConfig = EntitiesConfig() {
        didSet {
            let rawChatNames = entities.extraFields["chat_names"]
            if rawChatNames != lastRawChatNames {
                lastRawChatNames = rawChatNames
                var map: [String: String] = [:]
                if let raw = rawChatNames?.objectValue {
                    for (k, v) in raw {
                        if let name = v.stringValue?.trimmingCharacters(in: .whitespacesAndNewlines), !name.isEmpty {
                            map[k] = name
                        }
                    }
                }
                chatNameLookup = map
            }
            if !isApplyingLoadedEntities {
                hasUnsavedEntitiesEdits = (entities != persistedEntities)
            }
        }
    }
    @Published public var health: HealthSnapshot = HealthSnapshot()
    @Published public var cursors: [String: CursorRecord] = [:]

    @Published public var runs: [AssistantRun] = []
    @Published public var notifications: [NotificationRecord] = []
    @Published public var pendingQueue: [PendingQueueItem] = []
    @Published public var queuedPendingCount: Int = 0
    @Published public var invoiceJobs: [InvoiceJobRecord] = []
    @Published public var invoiceSummary: InvoiceSummaryCounts = InvoiceSummaryCounts()
    @Published public var pendingSubmitJobs: [InvoiceJobRecord] = []
    @Published public var openItemsCount: Int = 0
    /// Open items attributed to the user, unassigned, or explicitly mentioning the user for action.
    public var myOpenItems: [ItemRecord] {
        ItemRecord.myOpenItems(from: items, selfAliases: config.persona.selfAliases)
    }

    /// Count of open items potentially belonging to the user.
    public var myOpenItemsCount: Int {
        myOpenItems.count
    }
    @Published public var openPromisesCount: Int = 0
    @Published public var items: [ItemRecord] = []
    @Published public var promises: [PromiseRecord] = []
    @Published public var recurringIssues: [RecurringIssueRecord] = []
    @Published public var behaviorEpisodes: [BehaviorEpisodeRecord] = []
    @Published public var personaRules: [PersonaRuleRecord] = []
    @Published public var personaMetrics: PersonaMetricsSnapshot = PersonaMetricsSnapshot()
    @Published public var voiceprints: [VoiceprintRecord] = []
    @Published public var voiceRecords: [VoiceTranscriptRecord] = []
    @Published public var availableGgmlModels: [String] = []
    @Published public var availableSenseVoiceDirs: [String] = []
    @Published public var sherpaOfflineReady: Bool = false
    @Published public var voiceModelReadiness: VoiceModelReadiness?
    @Published public var pendingVoiceFiles: [PendingVoiceFile] = []
    @Published public var latestDigest: LatestDigestDocument?
    @Published public var latestWeeklyReport: LatestDigestDocument?
    @Published public var latestMonthlyReport: LatestDigestDocument?
    @Published public var undoBanner: UndoToastState?
    @Published public var snapshots: [ConfigSnapshotInfo] = []

    @Published public var whatsappSessions: [WhatsAppSession] = []
    @Published public var whatsappSessionMeta: [String: WhatsappSessionMeta] = [:]
    @Published public var whatsappSessionError: String?
    @Published public var isLoadingWhatsAppSessions: Bool = false

    @Published public var dailyLlmCalls: Int = 0
    @Published public var dailyLlmTokens: Int = 0
    @Published public var monthlyLlmCalls: Int = 0
    @Published public var maskedApiKey: String = "未配置"
    @Published public var llmApiKeyDraft: String = ""
    @Published public var fetchedLlmModels: [String] = []
    @Published public var isFetchingLlmModels: Bool = false
    @Published public var llmModelsFetchMessage: String = ""
    @Published public var llmConnectivityStatus: String = ""
    @Published public var llmConnectivitySucceeded: Bool? = nil
    @Published public private(set) var isMutatingConfigOrKeychain: Bool = false
    private var llmApiKeyDraftOrigin: String? = nil
    private var maskedApiKeyRequestToken: UInt64 = 0
    private var llmProbeEpoch: UInt64 = 0
    private var keychainMutationEpoch: UInt64 = 0
    @Published public var feishuAuthStatus: FeishuAuthStatusResponse? = nil
    @Published public var isFeishuAuthBusy: Bool = false
    @Published public var feishuAuthChallenge: FeishuDeviceAuthStartResponse? = nil

    @Published public var runningTasks: Set<String> = []
    @Published public private(set) var runningTaskStartTimes: [String: Date] = [:]
    @Published public var runsPage: Int = 0
    @Published public var logsPageSize: Int = 50
    @Published public var filterTaskId: String = ""
    @Published public var filterRunStatus: String = ""

    @Published public var hasUnsavedConfigEdits: Bool = false
    @Published public var hasUnsavedEntitiesEdits: Bool = false
    @Published public var entitiesLoadError: String?
    @Published public private(set) var isTogglingPause: Bool = false
    @Published public private(set) var isUpdatingTaskState: Bool = false
    @Published public private(set) var isCleaningUp: Bool = false
    @Published public private(set) var isFlushingQueue: Bool = false
    @Published public private(set) var isSyncingWechatGroups: Bool = false
    @Published public private(set) var isSyncingFeishuGroups: Bool = false

    @Published public var statusBanner: String?
    @Published public var errorBanner: String?
    @Published public var isDropTargeted: Bool = false
    @Published public var launchAtLoginEnabled: Bool = false

    public let configStore: ConfigStore
    public let storeReader: StoreReader
    public let keychainStore: KeychainStore
    public let cliRunner: CLIRunner
    public let audioRecorder: RealtimeAudioRecorder

    private var persistedConfig: MonitorConfig = MonitorConfig()
    private var persistedEntities: EntitiesConfig = EntitiesConfig()
    private var isApplyingLoadedConfig: Bool = false
    private var isApplyingLoadedEntities: Bool = false
    private var configEpoch: UInt64 = 0
    private var entitiesEpoch: UInt64 = 0

    private var pollingTask: Task<Void, Never>?
    private var pollingIntervalSeconds: UInt64 = 15
    private var isRefreshing: Bool = false
    private var refreshRequestedWhileBusy: Bool = false
    private var notifiedIncidents: Set<String> = []
    private var daemonRunningTasks: Set<String> = []
    private var localCliRunningTasks: Set<String> = []
    private var daemonStatusConsecutiveFailures: Int = 0
    private var speakerBindMutationEpochs: [String: UInt64] = [:]
    private var itemMutationEpochs: [Int64: UInt64] = [:]
    private var promiseMutationEpochs: [Int64: UInt64] = [:]
    private var issueMutationEpochs: [Int64: UInt64] = [:]
    private var personaRuleMutationEpochs: [Int64: UInt64] = [:]
    private var behaviorEpisodeMutationEpochs: [Int64: UInt64] = [:]
    private var voiceprintMutationEpochs: [Int64: UInt64] = [:]
    private var inFlightItemIds: Set<Int64> = []
    private var inFlightPromiseIds: Set<Int64> = []
    private var inFlightIssueIds: Set<Int64> = []
    private var inFlightDeletedIssueIds: Set<Int64> = []
    private var inFlightPersonaRuleIds: Set<Int64> = []
    private var inFlightDeletedPersonaRuleIds: Set<Int64> = []
    private var inFlightDeletedBehaviorEpisodeIds: Set<Int64> = []
    private var inFlightVoiceprintIds: Set<Int64> = []
    private var inFlightDeletedVoiceprintIds: Set<Int64> = []
    private var inFlightCancelQueueIds: Set<Int64> = []
    private var visibleSurfaces: Set<String> = []
    private var runsRequestToken: UInt64 = 0
    private var notificationsRequestToken: UInt64 = 0
    private var modelScanToken: UInt64 = 0
    private var pendingVoiceFilesToken: UInt64 = 0
    private var undoDismissTask: Task<Void, Never>?
    private var spoolWatcher: DispatchSourceFileSystemObject?
    private var isDrainingNotificationSpool: Bool = false
    private var spoolDrainRequestedWhileBusy: Bool = false

    public init(
        assistantHome: URL? = nil,
        keychainStore: KeychainStore = KeychainStore()
    ) {
        let home = assistantHome ?? ConfigStore.resolveAssistantHome()
        self.configStore = ConfigStore(assistantHome: home)
        self.storeReader = StoreReader(assistantHome: home)
        self.keychainStore = keychainStore
        self.cliRunner = CLIRunner(assistantHome: home)
        self.audioRecorder = RealtimeAudioRecorder(outputDirURL: self.configStore.voiceInboxDirURL)
        refreshLaunchAtLoginStatus()
        refreshMaskedApiKey()
        scanLocalVoiceModels()
    }

    deinit {
        pollingTask?.cancel()
        pollingTask = nil
        undoDismissTask?.cancel()
        undoDismissTask = nil
        if let watcher = spoolWatcher {
            watcher.setEventHandler(handler: nil)
            watcher.cancel()
        }
        spoolWatcher = nil
    }

    public func setSurfaceVisible(_ surface: String, _ isVisible: Bool) {
        let wasEmpty = visibleSurfaces.isEmpty
        if isVisible {
            visibleSurfaces.insert(surface)
            if wasEmpty {
                Task { [weak self] in
                    await self?.refreshAll()
                }
            }
        } else {
            visibleSurfaces.remove(surface)
        }
    }

    public func isVoiceprintInFlight(_ id: Int64) -> Bool {
        inFlightVoiceprintIds.contains(id) || inFlightDeletedVoiceprintIds.contains(id)
    }

    public func startPolling(intervalSeconds: UInt64 = 15) {
        startNotificationSpoolWatcherIfBundled()
        if let existing = pollingTask, !existing.isCancelled, pollingIntervalSeconds == intervalSeconds {
            return
        }
        pollingIntervalSeconds = max(5, intervalSeconds)
        pollingTask?.cancel()
        let interval = pollingIntervalSeconds
        pollingTask = Task { [weak self] in
            await self?.drainLocalNotificationSpool()
            await self?.refreshAll()
            while !Task.isCancelled {
                let isVisible = await MainActor.run { [weak self] in
                    guard let self else { return false }
                    return !self.visibleSurfaces.isEmpty
                }
                let sleepSec = isVisible ? interval : max(30, min(60, interval * 3))
                try? await Task.sleep(nanoseconds: sleepSec * 1_000_000_000)
                guard !Task.isCancelled else { break }
                let stillVisible = await MainActor.run { [weak self] in
                    guard let self else { return false }
                    return !self.visibleSurfaces.isEmpty
                }
                if stillVisible {
                    await self?.refreshAll()
                } else {
                    await self?.refreshLightStatus()
                }
            }
        }
    }

    public func stopPolling() {
        pollingTask?.cancel()
        pollingTask = nil
        if let watcher = spoolWatcher {
            watcher.setEventHandler(handler: nil)
            watcher.cancel()
        }
        spoolWatcher = nil
    }

    private func refreshLightStatus() async {
        let sReader = storeReader
        let ipcSocket = config.global.ipcSocketPath
        let home = configStore.assistantHome
        let (loadedHealth, daemonTasks) = await Task.detached(priority: .utility) {
            let h = try? sReader.readHealth()
            let client = IPCClient(socketPath: ipcSocket, assistantHome: home, timeoutSeconds: 2)
            let running: Set<String>?
            if let resp = try? client.send(cmd: "status"), resp.ok {
                let rawList = resp.data?.objectValue?["running_tasks"]?.arrayValue ?? []
                running = Set(rawList.compactMap(\.stringValue))
            } else {
                running = nil
            }
            return (h, running)
        }.value

        if let loadedHealth, loadedHealth != health {
            health = loadedHealth
        }
        if let daemonTasks {
            daemonStatusConsecutiveFailures = 0
            if daemonRunningTasks != daemonTasks {
                daemonRunningTasks = daemonTasks
            }
        } else {
            daemonStatusConsecutiveFailures += 1
            if daemonStatusConsecutiveFailures >= 2 && !daemonRunningTasks.isEmpty {
                daemonRunningTasks.removeAll()
            }
        }
        reconcileRunningTasks()
        await drainLocalNotificationSpool()
        await evaluateFallbackNotifications()
    }

    public var isLlmCircuitBreakerTripped: Bool {
        let dailyCap = Int(config.llm.dailyCallCap)
        let monthlyCap = Int(config.llm.monthlyCallCap)
        return (dailyCap > 0 && dailyLlmCalls >= dailyCap)
            || (monthlyCap > 0 && monthlyLlmCalls >= monthlyCap)
    }

    public var isDaemonAlive: Bool {
        guard let pid = health.daemon.pid, pid > 0 else { return false }
        return kill(pid_t(pid), 0) == 0
    }

    public var hasValidLlmOrigin: Bool {
        KeychainStore.originKey(forBaseUrl: config.llm.baseUrl) != nil
    }

    /// F2: Pending API Key draft is valid ONLY when bound to the currently active non-nil edited origin.
    private func validatedPendingDraftForCurrentOrigin() -> String? {
        guard let currentOrigin = KeychainStore.originKey(forBaseUrl: config.llm.baseUrl),
              llmApiKeyDraftOrigin == currentOrigin else {
            return nil
        }
        let trimmed = llmApiKeyDraft.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }

    public var hasPendingLlmApiKeyDraft: Bool {
        validatedPendingDraftForCurrentOrigin() != nil
    }

    public var hasUnsavedConfigOrKeyEdits: Bool {
        hasUnsavedConfigEdits || hasPendingLlmApiKeyDraft
    }

    public func invalidateLlmProbeState() {
        llmProbeEpoch &+= 1
        // F8: Always clear busy state on invalidation so changing inputs mid-flight never locks buttons.
        isFetchingLlmModels = false
        fetchedLlmModels = []
        llmModelsFetchMessage = ""
        llmConnectivityStatus = ""
        llmConnectivitySucceeded = nil
    }

    public func updateLlmApiKeyDraft(_ newValue: String) {
        llmApiKeyDraft = newValue
        let trimmed = newValue.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty {
            llmApiKeyDraftOrigin = nil
        } else {
            llmApiKeyDraftOrigin = KeychainStore.originKey(forBaseUrl: config.llm.baseUrl)
        }
        invalidateLlmProbeState()
    }

    public func handleLlmBaseUrlChanged(_ newBaseUrl: String) {
        let newOrigin = KeychainStore.originKey(forBaseUrl: newBaseUrl)
        if llmApiKeyDraftOrigin != newOrigin {
            llmApiKeyDraft = ""
            llmApiKeyDraftOrigin = nil
        }
        invalidateLlmProbeState()
        refreshMaskedApiKey(forBaseUrl: newBaseUrl)
    }

    public var isLoopbackLlmUrl: Bool {
        let raw = config.llm.baseUrl.trimmingCharacters(in: .whitespacesAndNewlines)
        guard ConfigStore.isValidLlmBaseUrl(raw, allowInsecureLocalTest: true),
              let components = URLComponents(string: raw),
              let scheme = components.scheme?.lowercased(),
              scheme == "http" || scheme == "https",
              let host = components.host?.lowercased() else {
            return false
        }
        let stripped = host.hasPrefix("[") && host.hasSuffix("]") ? String(host.dropFirst().dropLast()) : host
        return stripped == "127.0.0.1" || stripped == "localhost" || stripped == "::1"
    }

    public var isKeylessLoopbackLlm: Bool {
        config.llm.allowInsecureLocalTest && isLoopbackLlmUrl
    }

    public var chatNameMap: [String: String] {
        SourceDisplayFormatter.extractChatNames(from: entities)
    }

    public func readableSourceName(channel: String, chatId: String = "", sourceRef: String = "") -> String {
        SourceDisplayFormatter.displayName(
            channel: channel,
            chatId: chatId,
            sourceRef: sourceRef,
            chatNames: chatNameMap
        )
    }

    public var openItems: [ItemRecord] {
        items.filter { $0.status == "open" }
    }

    /// Urgent P0 open items potentially belonging to the user.
    public var urgentP0Count: Int {
        myOpenItems.filter { $0.priority.uppercased() == "P0" }.count
    }

    /// Urgent P0 open items across everyone (including items owned by others).
    public var allUrgentP0Count: Int {
        openItems.filter { $0.priority.uppercased() == "P0" }.count
    }

    public var openPromises: [PromiseRecord] {
        promises.filter(\.isOpen)
    }

    public var candidatePersonaRulesCount: Int {
        personaMetrics.candidateRulesCount
    }

    public var failedTaskCount: Int {
        WorkbenchTaskID.allCases.filter {
            (config.tasks[$0.rawValue]?.enabled ?? false) && sourceConsecutiveFails($0.rawValue) > 0
        }.count
    }

    public var hasRuntimeAttention: Bool {
        queuedPendingCount > 0 || overallStatus != .green
    }

    public func taskRowIssue(for task: WorkbenchTaskID) -> String? {
        let enabled = config.tasks[task.rawValue]?.enabled ?? false
        guard enabled else { return nil }
        if task == .collectWhatsapp && !health.checks.tccWhatsappOk {
            return "缺磁盘权限"
        }
        return nil
    }

    public var statusReasons: [String] {
        var reasons: [String] = []
        if !health.checks.dbIntegrityOk {
            reasons.append("本地数据库完整性异常")
        }
        for task in WorkbenchTaskID.allCases {
            let enabled = config.tasks[task.rawValue]?.enabled ?? false
            let fails = sourceConsecutiveFails(task.rawValue)
            if enabled && fails >= 2 {
                reasons.append("\(task.shortName)连续失败 \(fails) 次")
            }
        }
        if (config.tasks[WorkbenchTaskID.collectWhatsapp.rawValue]?.enabled ?? false) && !health.checks.tccWhatsappOk {
            reasons.append("WhatsApp 已开启，尚未授予完全磁盘访问权限")
        }
        if config.global.paused || health.globalPaused {
            reasons.append("已开启全局暂停")
        } else if isOfflinePaused {
            reasons.append("当前无网络连接，巡检与总结已自动暂停，恢复联网后自动继续")
        }
        if !isDaemonAlive {
            reasons.append("后台常驻服务未启动")
        }
        if !isOfflinePaused {
            for task in WorkbenchTaskID.allCases {
                let enabled = config.tasks[task.rawValue]?.enabled ?? false
                let fails = sourceConsecutiveFails(task.rawValue)
                if enabled && fails == 1 {
                    reasons.append("\(task.shortName)最近一次执行失败")
                }
            }
            if (config.tasks[WorkbenchTaskID.collectWechat.rawValue]?.enabled ?? false) && !health.checks.wechatMcpOk {
                reasons.append("微信本地连接未就绪")
            }
            if (config.tasks[WorkbenchTaskID.collectFeishu.rawValue]?.enabled ?? false) && !health.checks.larkCliOk {
                reasons.append("飞书命令行工具未授权")
            }
        }
        if isLlmCircuitBreakerTripped {
            reasons.append("大模型调用已达熔断上限")
        }
        return reasons
    }

    public var isOfflinePaused: Bool {
        !health.networkOnline
    }

    public var overallStatusShortLabel: String {
        let paused = config.global.paused || health.globalPaused
        if paused { return "已暂停" }
        switch overallStatus {
        case .red: return "存在异常"
        case .yellow:
            if isOfflinePaused { return "离线暂停" }
            return !isDaemonAlive ? "后台未启动" : "需关注"
        case .green: return "运行正常"
        }
    }

    public var overallStatus: OverallStatusLevel {
        if !health.checks.dbIntegrityOk {
            return .red
        }
        let hasRepeatedFails = WorkbenchTaskID.allCases.contains { task in
            let enabled = config.tasks[task.rawValue]?.enabled ?? false
            let fails = sourceConsecutiveFails(task.rawValue)
            return enabled && fails >= 2
        }
        if hasRepeatedFails {
            return .red
        }
        if (config.tasks[WorkbenchTaskID.collectWhatsapp.rawValue]?.enabled ?? false) && !health.checks.tccWhatsappOk {
            return .red
        }
        if config.global.paused || health.globalPaused || isOfflinePaused || !isDaemonAlive {
            return .yellow
        }
        let hasSingleFail = WorkbenchTaskID.allCases.contains { task in
            (config.tasks[task.rawValue]?.enabled ?? false) && sourceConsecutiveFails(task.rawValue) == 1
        }
        let wechatBad = (config.tasks[WorkbenchTaskID.collectWechat.rawValue]?.enabled ?? false) && !health.checks.wechatMcpOk
        let feishuBad = (config.tasks[WorkbenchTaskID.collectFeishu.rawValue]?.enabled ?? false) && !health.checks.larkCliOk
        if hasSingleFail || wechatBad || feishuBad || isLlmCircuitBreakerTripped {
            return .yellow
        }
        return .green
    }

    public var unsavedConfigDiffSummary: [String] {
        guard hasUnsavedConfigEdits || hasPendingLlmApiKeyDraft else { return [] }
        var lines: [String] = []
        let old = persistedConfig
        let cur = config

        appendListDiff("微信核心群", old: old.channels.wechat.wave1ChatIds, new: cur.channels.wechat.wave1ChatIds, into: &lines)
        appendListDiff("微信业务群", old: old.channels.wechat.wave2ChatIds, new: cur.channels.wechat.wave2ChatIds, into: &lines)
        appendListDiff("微信观察群", old: old.channels.wechat.wave3ChatIds, new: cur.channels.wechat.wave3ChatIds, into: &lines)
        appendListDiff("微信私聊白名单", old: old.channels.wechat.whitelistDmIds, new: cur.channels.wechat.whitelistDmIds, into: &lines)
        appendListDiff("微信排除列表", old: old.channels.wechat.excludedChatIds, new: cur.channels.wechat.excludedChatIds, into: &lines)
        appendListDiff("微信自动排除标签", old: old.channels.wechat.excludedTags, new: cur.channels.wechat.excludedTags, into: &lines)
        appendListDiff("微信排除会话名", old: old.channels.wechat.excludedNames, new: cur.channels.wechat.excludedNames, into: &lines)
        appendListDiff("微信附件关键词", old: old.channels.wechat.attachmentKeywords, new: cur.channels.wechat.attachmentKeywords, into: &lines)
        appendListDiff("飞书监控群", old: old.channels.feishu.monitoredChatIds, new: cur.channels.feishu.monitoredChatIds, into: &lines)
        if old.channels.feishu.transportMode != cur.channels.feishu.transportMode {
            lines.append("飞书连接模式：\(old.channels.feishu.transportMode.displayName) → \(cur.channels.feishu.transportMode.displayName)")
        }
        if old.channels.feishu.botAppId != cur.channels.feishu.botAppId {
            lines.append("飞书 App ID 已修改")
        }
        if old.channels.feishu.userOpenId != cur.channels.feishu.userOpenId {
            lines.append("飞书本人 open_id 已修改")
        }
        if old.channels.feishu.selfEmail != cur.channels.feishu.selfEmail {
            lines.append("飞书本人邮箱已修改")
        }
        appendListDiff("飞书公共邮箱排除", old: old.channels.feishu.publicMailboxes, new: cur.channels.feishu.publicMailboxes, into: &lines)
        appendListDiff("WhatsApp 白名单", old: old.channels.whatsapp.whitelistJids, new: cur.channels.whatsapp.whitelistJids, into: &lines)
        appendListDiff("GitHub 团队名", old: old.channels.dev.githubOrgs, new: cur.channels.dev.githubOrgs, into: &lines)
        appendListDiff("GitHub 个人账号", old: old.channels.dev.githubUsers, new: cur.channels.dev.githubUsers, into: &lines)
        appendListDiff("本地 Git 目录", old: old.channels.dev.localGitRoots, new: cur.channels.dev.localGitRoots, into: &lines)
        appendListDiff("本地 Git 排除目录", old: old.channels.dev.localGitExcludeDirs, new: cur.channels.dev.localGitExcludeDirs, into: &lines)
        if old.channels.dev.localGitMaxDepth != cur.channels.dev.localGitMaxDepth {
            lines.append("本地 Git 最大扫描深度：\(old.channels.dev.localGitMaxDepth) → \(cur.channels.dev.localGitMaxDepth) 层")
        }
        if old.channels.dev.projectsDocPath != cur.channels.dev.projectsDocPath {
            lines.append("PROJECTS.md 路径已修改")
        }
        if old.channels.dev.includeParticipating != cur.channels.dev.includeParticipating {
            lines.append("研发通知范围开关已修改")
        }
        if old.channels.dev.ignoreCiActivity != cur.channels.dev.ignoreCiActivity {
            lines.append("忽略自动构建/测试通知开关已修改")
        }
        appendListDiff("微信紧急词", old: old.channels.wechat.p0Keywords, new: cur.channels.wechat.p0Keywords, into: &lines)
        appendListDiff("微信重点词", old: old.channels.wechat.p1Keywords, new: cur.channels.wechat.p1Keywords, into: &lines)
        appendListDiff("飞书紧急词", old: old.channels.feishu.p0Keywords, new: cur.channels.feishu.p0Keywords, into: &lines)
        appendListDiff("飞书重点词", old: old.channels.feishu.p1Keywords, new: cur.channels.feishu.p1Keywords, into: &lines)
        appendListDiff("内部邮箱域", old: old.channels.feishu.internalMailDomains, new: cur.channels.feishu.internalMailDomains, into: &lines)

        if old.channels.invoice != cur.channels.invoice {
            lines.append("发票通道参数已修改")
        }
        if old.channels.voice != cur.channels.voice {
            lines.append("录音纪要参数已修改")
        }
        if old.channels.integrations.sherpaOnnxBinDir != cur.channels.integrations.sherpaOnnxBinDir {
            lines.append("本地语音引擎目录已修改")
        }
        if old.channels.whatsapp.dbPath != cur.channels.whatsapp.dbPath {
            lines.append("WhatsApp 数据库路径已修改")
        }
        if old.global != cur.global {
            lines.append("全局参数已修改")
        }
        appendListDiff("本人别名", old: old.persona.selfAliases, new: cur.persona.selfAliases, into: &lines)
        if old.persona.enabled != cur.persona.enabled
            || old.persona.evidenceThreshold != cur.persona.evidenceThreshold
            || old.persona.audienceOverrides != cur.persona.audienceOverrides {
            lines.append("AI 分身参数已修改")
        }
        if old.llm != cur.llm {
            lines.append("AI 模型参数已修改")
        }
        if hasPendingLlmApiKeyDraft {
            lines.append("API Key（待存入钥匙串）")
        }
        if old.tasks != cur.tasks {
            lines.append("任务调度参数已修改")
        }
        if lines.isEmpty {
            lines.append("配置字段存在未保存更改")
        }
        return lines
    }

    public func sourceHealth(for taskId: String) -> SourceHealth {
        health.sources[taskId] ?? SourceHealth()
    }

    public func sourceConsecutiveFails(_ taskId: String) -> Int {
        max(health.sources[taskId]?.consecutiveFails ?? 0, cursors[taskId]?.consecutiveFails ?? 0)
    }

    public func elapsedDurationText(for taskId: String, at now: Date = Date()) -> String {
        guard let started = runningTaskStartTimes[taskId] else {
            return "00:00"
        }
        let elapsed = max(0, Int(now.timeIntervalSince(started)))
        let hours = elapsed / 3600
        let minutes = (elapsed % 3600) / 60
        let seconds = elapsed % 60
        if hours > 0 {
            return String(format: "%d:%02d:%02d", hours, minutes, seconds)
        }
        return String(format: "%02d:%02d", minutes, seconds)
    }

    public static func formatYuan(_ cents: Int64?, currency: String = "CNY") -> String {
        guard let cents else { return "待定" }
        let code = currency.trimmingCharacters(in: .whitespacesAndNewlines).uppercased()
        let symbol: String
        switch code {
        case "", "CNY", "RMB": symbol = "¥"
        case "USD": symbol = "$"
        case "EUR": symbol = "€"
        default: symbol = "\(code) "
        }
        return String(format: "%@%.2f", symbol, Double(cents) / 100.0)
    }

    public func originalChatName(for chatId: String) -> String? {
        for contact in entities.contacts {
            let matchesId = [
                contact["chat_id"]?.stringValue,
                contact["wechat_id"]?.stringValue,
                contact["whatsapp_jid"]?.stringValue
            ]
                .compactMap { $0 }
                .contains(chatId)
            if matchesId, let name = contact["name"]?.stringValue?.trimmingCharacters(in: .whitespacesAndNewlines), !name.isEmpty {
                return name
            }
        }
        if let chatNames = entities.extraFields["chat_names"]?.objectValue,
           let name = chatNames[chatId]?.stringValue?.trimmingCharacters(in: .whitespacesAndNewlines),
           !name.isEmpty {
            return name
        }
        if let wechatChats = entities.extraFields["wechat_chats"]?.objectValue,
           let entry = wechatChats[chatId] {
            if let name = entry.stringValue?.trimmingCharacters(in: .whitespacesAndNewlines), !name.isEmpty {
                return name
            }
            if let name = entry.objectValue?["name"]?.stringValue?.trimmingCharacters(in: .whitespacesAndNewlines), !name.isEmpty {
                return name
            }
        }
        return nil
    }

    public func groupTags(for chatId: String) -> [String] {
        var tags: [String] = []
        for model in config.groups.g1Products.keys.sorted() where config.groups.g1Products[model]?.contains(chatId) == true {
            tags.append("产品:\(model)")
        }
        if config.groups.g2Supply.contains(chatId) { tags.append("供应链") }
        if config.groups.g3Customers.contains(chatId) { tags.append("客户") }
        if config.groups.g4Mgmt.contains(chatId) { tags.append("管理") }
        if config.groups.g5Invoice.contains(chatId) || config.channels.invoice.chatId == chatId {
            tags.append("发票群")
        }
        return tags
    }

    public func humanReadableChatName(for chatId: String) -> String? {
        if let original = originalChatName(for: chatId) {
            return original
        }
        let tags = groupTags(for: chatId)
        return tags.isEmpty ? nil : tags.joined(separator: " / ")
    }

    public func setChatName(_ name: String, for chatId: String) {
        let trimmedId = chatId.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedName = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedId.isEmpty, !trimmedName.isEmpty, entitiesLoadError == nil else { return }
        let cStore = configStore
        Task { [weak self] in
            let res: Result<[String: String], Error> = await Task.detached(priority: .userInitiated) {
                do {
                    return .success(try cStore.mergeChatNames([trimmedId: trimmedName]))
                } catch {
                    return .failure(error)
                }
            }.value
            await MainActor.run {
                guard let self else { return }
                switch res {
                case .success(let merged):
                    let wasDirty = self.hasUnsavedEntitiesEdits
                    var persistedMap = self.persistedEntities.extraFields["chat_names"]?.objectValue ?? [:]
                    var currentMap = self.entities.extraFields["chat_names"]?.objectValue ?? [:]
                    if let savedName = merged[trimmedId] {
                        persistedMap[trimmedId] = .string(savedName)
                        currentMap[trimmedId] = .string(savedName)
                    }
                    self.isApplyingLoadedEntities = true
                    self.persistedEntities.extraFields["chat_names"] = .object(persistedMap)
                    self.entities.extraFields["chat_names"] = .object(currentMap)
                    self.isApplyingLoadedEntities = false
                    self.hasUnsavedEntitiesEdits = wasDirty && (self.entities != self.persistedEntities)
                    self.statusBanner = "已更新群聊名称「\(trimmedName)」"
                    self.errorBanner = nil
                case .failure(let err):
                    self.errorBanner = "更新群聊名称失败：\(err.localizedDescription)"
                }
            }
        }
    }

    public var wechatCatalogGroups: [ChatCatalogItem] {
        var byId: [String: ChatCatalogItem] = [:]
        if let catalog = entities.extraFields["chat_catalog"]?.objectValue {
            for (cid, val) in catalog {
                guard let obj = val.objectValue else { continue }
                let platform = obj["platform"]?.stringValue ?? (cid.hasSuffix("@chatroom") ? "wechat" : "")
                guard platform == "wechat" || cid.hasSuffix("@chatroom") else { continue }
                let name = obj["name"]?.stringValue?.trimmingCharacters(in: .whitespacesAndNewlines)
                    ?? originalChatName(for: cid)
                    ?? cid
                byId[cid] = ChatCatalogItem(
                    chatId: cid,
                    name: name.isEmpty ? cid : name,
                    platform: "wechat",
                    category: obj["category"]?.stringValue ?? "",
                    activeTier: obj["active_tier"]?.stringValue ?? "recent",
                    lastActive: obj["last_active"]?.stringValue ?? "",
                    external: obj["external"]?.boolValue ?? false
                )
            }
        }
        if let names = entities.extraFields["chat_names"]?.objectValue {
            for (cid, val) in names where cid.hasSuffix("@chatroom") && byId[cid] == nil {
                let name = val.stringValue?.trimmingCharacters(in: .whitespacesAndNewlines) ?? cid
                byId[cid] = ChatCatalogItem(
                    chatId: cid,
                    name: name.isEmpty ? cid : name,
                    platform: "wechat",
                    category: "微信群",
                    activeTier: "recent",
                    lastActive: "",
                    external: false
                )
            }
        }
        return byId.values.sorted { a, b in
            let aRecent = a.activeTier != "low_freq"
            let bRecent = b.activeTier != "low_freq"
            if aRecent != bRecent { return aRecent }
            if a.lastActive != b.lastActive { return a.lastActive > b.lastActive }
            return a.name.localizedCompare(b.name) == .orderedAscending
        }
    }

    public var feishuCatalogGroups: [ChatCatalogItem] {
        var byId: [String: ChatCatalogItem] = [:]
        let extSet = Set(config.channels.feishu.externalChatIds)
        if let catalog = entities.extraFields["chat_catalog"]?.objectValue {
            for (cid, val) in catalog {
                guard let obj = val.objectValue else { continue }
                let platform = obj["platform"]?.stringValue ?? (cid.hasPrefix("oc_") ? "feishu" : "")
                guard platform == "feishu" || cid.hasPrefix("oc_") else { continue }
                let name = obj["name"]?.stringValue?.trimmingCharacters(in: .whitespacesAndNewlines)
                    ?? originalChatName(for: cid)
                    ?? cid
                byId[cid] = ChatCatalogItem(
                    chatId: cid,
                    name: name.isEmpty ? cid : name,
                    platform: "feishu",
                    category: obj["category"]?.stringValue ?? "",
                    activeTier: obj["active_tier"]?.stringValue ?? "work",
                    lastActive: obj["last_active"]?.stringValue ?? "",
                    external: (obj["external"]?.boolValue ?? false) || extSet.contains(cid)
                )
            }
        }
        let extraIds = Set(config.channels.feishu.monitoredChatIds)
            .union(extSet)
            .union((entities.extraFields["chat_names"]?.objectValue?.keys ?? [:].keys).filter { $0.hasPrefix("oc_") })
        for cid in extraIds where byId[cid] == nil {
            byId[cid] = ChatCatalogItem(
                chatId: cid,
                name: originalChatName(for: cid) ?? cid,
                platform: "feishu",
                category: extSet.contains(cid) ? "外部合作" : "内部群",
                activeTier: "work",
                lastActive: "",
                external: extSet.contains(cid)
            )
        }
        let monSet = Set(config.channels.feishu.monitoredChatIds)
        return byId.values.sorted { a, b in
            if a.external != b.external { return a.external }
            let aMon = monSet.contains(a.chatId)
            let bMon = monSet.contains(b.chatId)
            if aMon != bMon { return aMon }
            return a.name.localizedCompare(b.name) == .orderedAscending
        }
    }

    public var dmCandidates: [DmCandidateItem] {
        guard let arr = entities.extraFields["dm_candidates"]?.arrayValue else { return [] }
        return arr.compactMap { item in
            guard let obj = item.objectValue,
                  let cid = obj["chat_id"]?.stringValue?.trimmingCharacters(in: .whitespacesAndNewlines),
                  !cid.isEmpty else { return nil }
            let name = obj["name"]?.stringValue?.trimmingCharacters(in: .whitespacesAndNewlines) ?? cid
            return DmCandidateItem(
                chatId: cid,
                name: name.isEmpty ? cid : name,
                source: obj["source"]?.stringValue ?? "",
                priority: obj["priority"]?.stringValue ?? "P1"
            )
        }
    }

    public func syncWechatGroups() {
        guard !isSyncingWechatGroups else { return }
        if entitiesLoadError != nil {
            errorBanner = "entities.json 解析异常，已拒绝同步写入。"
            return
        }
        let rawUrl = config.channels.wechat.mcpUrl.trimmingCharacters(in: .whitespacesAndNewlines)
        guard ConfigStore.isValidWechatMcpUrl(rawUrl), let url = URL(string: rawUrl) else {
            errorBanner = "微信本地连接地址无效，仅允许本机回环 http/https 地址。"
            return
        }
        isSyncingWechatGroups = true
        errorBanner = nil
        statusBanner = "正在从本机微信同步群列表（仅读元数据）..."
        let cStore = configStore

        Task { [weak self] in
            let result: Result<(count: Int, nameUpdates: [String: String], catalogUpdates: [String: [String: Any]], mergedNames: [String: String], mergedCatalog: [String: Any]), Error> = await Task.detached(priority: .userInitiated) {
                do {
                    let groups = try await Self.fetchWechatGroupListFromMCP(url: url)
                    var nameUpdates: [String: String] = [:]
                    var catalogUpdates: [String: [String: Any]] = [:]
                    for (cid, name) in groups {
                        nameUpdates[cid] = name
                        catalogUpdates[cid] = [
                            "chat_id": cid,
                            "name": name,
                            "platform": "wechat",
                            "category": "同步新群",
                            "active_tier": "recent",
                            "last_active": "",
                            "external": false
                        ]
                    }
                    let merged = try cStore.mergeChatMetadata(chatNames: nameUpdates, chatCatalog: catalogUpdates)
                    return .success((groups.count, nameUpdates, catalogUpdates, merged.chatNames, merged.chatCatalog))
                } catch {
                    return .failure(error)
                }
            }.value

            await MainActor.run {
                guard let self else { return }
                self.isSyncingWechatGroups = false
                switch result {
                case .success(let payload):
                    let existingNames = self.entities.extraFields["chat_names"]?.objectValue ?? [:]
                    let added = payload.nameUpdates.keys.filter { existingNames[$0] == nil }.count
                    self.applyMergedChatMetadata(
                        nameKeys: Set(payload.nameUpdates.keys),
                        mergedNames: payload.mergedNames,
                        catalogKeys: Set(payload.catalogUpdates.keys),
                        mergedCatalog: payload.mergedCatalog
                    )
                    self.statusBanner = "已从微信同步 \(payload.count) 个群聊（新增 \(added) 个）"
                case .failure(let err):
                    self.errorBanner = "同步微信群列表失败：\(err.localizedDescription)"
                }
            }
        }
    }

    public var persistedFeishuTransportMode: FeishuTransportMode {
        persistedConfig.channels.feishu.transportMode
    }

    public var hasUnsavedFeishuIdentityEdits: Bool {
        config.channels.feishu.transportMode != persistedConfig.channels.feishu.transportMode ||
        config.channels.feishu.botAppId.trimmingCharacters(in: .whitespacesAndNewlines) != persistedConfig.channels.feishu.botAppId.trimmingCharacters(in: .whitespacesAndNewlines) ||
        config.channels.feishu.userOpenId.trimmingCharacters(in: .whitespacesAndNewlines) != persistedConfig.channels.feishu.userOpenId.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    public func syncFeishuGroups() {
        guard !isSyncingFeishuGroups else { return }
        if isOfflinePaused {
            statusBanner = "当前无网络连接，请联网后再同步飞书群列表。"
            return
        }
        // B-F4: Refuse sync if Feishu transport_mode / App ID / open_id has unsaved draft edits.
        if hasUnsavedFeishuIdentityEdits {
            errorBanner = "请先保存当前的飞书配置（模式、App ID 与个人 open_id），再从飞书同步群列表。"
            return
        }
        if entitiesLoadError != nil {
            errorBanner = "entities.json 解析异常，已拒绝同步写入。"
            return
        }
        isSyncingFeishuGroups = true
        errorBanner = nil
        statusBanner = "正在从飞书同步全量群列表..."
        let cStore = configStore
        let runner = cliRunner
        let expectedMode = persistedConfig.channels.feishu.transportMode

        Task { [weak self] in
            let result: Result<(count: Int, nameUpdates: [String: String], catalogUpdates: [String: [String: Any]], mergedNames: [String: String], mergedCatalog: [String: Any]), Error> = await Task.detached(priority: .userInitiated) {
                do {
                    // F16 / B-F4: Delegate chat sync exclusively through `assistant-core feishu-chats --json`
                    // and assert ok == true + transport_mode matches persisted configuration.
                    let entries = try await runner.fetchFeishuChats(asIdentity: "user", expectedTransportMode: expectedMode)
                    let groups = entries.compactMap { entry -> (String, String, Bool)? in
                        let cid = entry.chatId.trimmingCharacters(in: .whitespacesAndNewlines)
                        guard !cid.isEmpty else { return nil }
                        let nm = entry.name.trimmingCharacters(in: .whitespacesAndNewlines)
                        return (cid, nm.isEmpty ? cid : nm, entry.external)
                    }.sorted { $0.1.localizedCompare($1.1) == .orderedAscending }
                    var nameUpdates: [String: String] = [:]
                    var catalogUpdates: [String: [String: Any]] = [:]
                    for (cid, name, isExt) in groups {
                        nameUpdates[cid] = name
                        catalogUpdates[cid] = [
                            "chat_id": cid,
                            "name": name,
                            "platform": "feishu",
                            "category": isExt ? "外部合作" : "内部群",
                            "active_tier": "work",
                            "external": isExt
                        ]
                    }
                    let merged = try cStore.mergeChatMetadata(chatNames: nameUpdates, chatCatalog: catalogUpdates)
                    return .success((groups.count, nameUpdates, catalogUpdates, merged.chatNames, merged.chatCatalog))
                } catch {
                    return .failure(error)
                }
            }.value

            await MainActor.run {
                guard let self else { return }
                self.isSyncingFeishuGroups = false
                switch result {
                case .success(let payload):
                    let existingNames = self.entities.extraFields["chat_names"]?.objectValue ?? [:]
                    let added = payload.nameUpdates.keys.filter { existingNames[$0] == nil }.count
                    self.applyMergedChatMetadata(
                        nameKeys: Set(payload.nameUpdates.keys),
                        mergedNames: payload.mergedNames,
                        catalogKeys: Set(payload.catalogUpdates.keys),
                        mergedCatalog: payload.mergedCatalog
                    )
                    self.statusBanner = "已从飞书同步 \(payload.count) 个群聊（新增 \(added) 个）"
                case .failure(let err):
                    self.errorBanner = "同步飞书群列表失败：\(err.localizedDescription)"
                }
            }
        }
    }

    private func applyMergedChatMetadata(
        nameKeys: Set<String>,
        mergedNames: [String: String],
        catalogKeys: Set<String>,
        mergedCatalog: [String: Any]
    ) {
        let wasDirty = hasUnsavedEntitiesEdits
        var persistedNames = persistedEntities.extraFields["chat_names"]?.objectValue ?? [:]
        var currentNames = entities.extraFields["chat_names"]?.objectValue ?? [:]
        for key in nameKeys {
            if let name = mergedNames[key] {
                persistedNames[key] = .string(name)
                currentNames[key] = .string(name)
            }
        }
        var persistedCat = persistedEntities.extraFields["chat_catalog"]?.objectValue ?? [:]
        var currentCat = entities.extraFields["chat_catalog"]?.objectValue ?? [:]
        for key in catalogKeys {
            if let entry = mergedCatalog[key] as? [String: Any],
               let raw = try? JSONSerialization.data(withJSONObject: entry),
               let jsonVal = try? JSONDecoder().decode(JSONValue.self, from: raw) {
                persistedCat[key] = jsonVal
                currentCat[key] = jsonVal
            }
        }
        isApplyingLoadedEntities = true
        persistedEntities.extraFields["chat_names"] = .object(persistedNames)
        entities.extraFields["chat_names"] = .object(currentNames)
        persistedEntities.extraFields["chat_catalog"] = .object(persistedCat)
        entities.extraFields["chat_catalog"] = .object(currentCat)
        isApplyingLoadedEntities = false
        hasUnsavedEntitiesEdits = wasDirty && (entities != persistedEntities)
    }

    private nonisolated static func fetchWechatGroupListFromMCP(url: URL) async throws -> [(String, String)] {
        let proto = "2025-11-25"
        var sessionId: String?
        var reqId = 0

        let sessionConfig = URLSessionConfiguration.ephemeral
        sessionConfig.connectionProxyDictionary = [:]
        sessionConfig.waitsForConnectivity = false
        sessionConfig.httpShouldSetCookies = false
        sessionConfig.timeoutIntervalForRequest = 15
        sessionConfig.timeoutIntervalForResource = 18
        let session = URLSession(configuration: sessionConfig)
        defer { session.invalidateAndCancel() }

        func postRPC(_ payload: [String: Any]) async throws -> [String: Any] {
            var req = URLRequest(url: url, timeoutInterval: 15)
            req.httpMethod = "POST"
            req.setValue("application/json", forHTTPHeaderField: "Content-Type")
            req.setValue("application/json, text/event-stream", forHTTPHeaderField: "Accept")
            req.setValue(proto, forHTTPHeaderField: "Mcp-Protocol-Version")
            if let sid = sessionId {
                req.setValue(sid, forHTTPHeaderField: "Mcp-Session-Id")
            }
            req.httpBody = try JSONSerialization.data(withJSONObject: payload)
            let (data, resp) = try await session.data(for: req)
            if let http = resp as? HTTPURLResponse {
                if let sid = http.value(forHTTPHeaderField: "Mcp-Session-Id"), !sid.isEmpty {
                    sessionId = sid
                }
                guard (200..<300).contains(http.statusCode) else {
                    throw NSError(domain: "WeChatSync", code: http.statusCode, userInfo: [NSLocalizedDescriptionKey: "HTTP \(http.statusCode)"])
                }
            }
            guard !data.isEmpty else { return [:] }
            var text = String(data: data, encoding: .utf8) ?? ""
            for line in text.split(whereSeparator: \.isNewline) {
                if line.hasPrefix("data:") {
                    text = String(line.dropFirst(5)).trimmingCharacters(in: .whitespaces)
                    break
                }
            }
            guard let jsonData = text.data(using: .utf8),
                  let obj = try? JSONSerialization.jsonObject(with: jsonData) as? [String: Any] else {
                return [:]
            }
            return obj
        }

        func callReadonly(_ tool: String, args: [String: Any]) async throws -> [String: Any] {
            reqId += 1
            let res = try await postRPC([
                "jsonrpc": "2.0",
                "id": reqId,
                "method": "tools/call",
                "params": ["name": tool, "arguments": args]
            ])
            if let result = res["result"] as? [String: Any],
               let content = result["content"] as? [[String: Any]] {
                for item in content {
                    if let txt = item["text"] as? String,
                       let td = txt.data(using: .utf8),
                       let parsed = try? JSONSerialization.jsonObject(with: td) as? [String: Any] {
                        return parsed
                    }
                }
            }
            return res
        }

        reqId += 1
        _ = try await postRPC([
            "jsonrpc": "2.0",
            "id": reqId,
            "method": "initialize",
            "params": [
                "protocolVersion": proto,
                "capabilities": [:],
                "clientInfo": ["name": "local-ai-workbench", "version": "0.1.0"]
            ]
        ])
        _ = try? await postRPC(["jsonrpc": "2.0", "method": "notifications/initialized"])

        let accts = try await callReadonly("accounts.list", args: [:])
        guard let list = (accts["accounts"] as? [[String: Any]]) ?? (accts["items"] as? [[String: Any]]),
              let acctId = (list.first?["account_id"] as? String) ?? (list.first?["id"] as? String),
              !acctId.isEmpty else {
            throw NSError(domain: "WeChatSync", code: 2, userInfo: [NSLocalizedDescriptionKey: "未检测到已登录的微信账号"])
        }

        var groups: [String: String] = [:]
        var cursor: String?
        for _ in 0..<15 {
            var args: [String: Any] = ["account_id": acctId, "page_size": 200]
            if let cursor { args["cursor"] = cursor }
            let res = try await callReadonly("conversations.list", args: args)
            let items = (res["conversations"] as? [[String: Any]]) ?? (res["items"] as? [[String: Any]]) ?? []
            for c in items {
                let cid = ((c["conversation_id"] as? String) ?? (c["id"] as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
                let name = ((c["display_name"] as? String) ?? (c["name"] as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
                if cid.hasSuffix("@chatroom") && !name.isEmpty {
                    groups[cid] = name
                }
            }
            let hasMore = (res["has_more"] as? Bool) ?? false
            let next = res["next_cursor"] as? String
            if !hasMore || next == nil || next == cursor { break }
            cursor = next
        }
        return groups.map { ($0.key, $0.value) }.sorted { $0.1.localizedCompare($1.1) == .orderedAscending }
    }

    // MARK: - Feishu Direct API Auth (Single-Owner via assistant-core, F4 / B-F1..B-F5)

    public func refreshFeishuAuthStatus(reportErrors: Bool = false) {
        if reportErrors && hasUnsavedFeishuIdentityEdits {
            errorBanner = "请先保存当前的飞书配置（模式、App ID 与个人 open_id），再刷新授权状态。"
            return
        }
        let runner = cliRunner
        Task { [weak self] in
            let res: Result<FeishuAuthStatusResponse, Error> = await Task.detached(priority: .utility) {
                do { return .success(try await runner.fetchFeishuAuthStatus()) }
                catch { return .failure(error) }
            }.value
            await MainActor.run {
                guard let self else { return }
                switch res {
                case .success(let st):
                    self.feishuAuthStatus = st
                case .failure(let err):
                    if reportErrors {
                        self.errorBanner = "刷新飞书直连授权状态失败：\(err.localizedDescription)"
                    }
                }
            }
        }
    }

    public func saveFeishuAppSecret(_ secret: String, onSaved: @escaping () -> Void = {}) {
        let trimmed = secret.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            errorBanner = "请输入飞书 App Secret 后再保存。"
            return
        }
        // B-F1: Reject oversized secret before spawning child.
        guard trimmed.utf8.count <= 4096 else {
            errorBanner = "飞书 App Secret 超过 4096 字节上限，请检查粘贴内容。"
            return
        }
        guard !isFeishuAuthBusy else { return }
        if hasUnsavedConfigEdits {
            errorBanner = "请先保存当前的飞书配置（确保 App ID 已落盘），再写入 App Secret。"
            return
        }
        // B-F1: Match assistant-core dry_run guard before piping secret to child stdin.
        if config.global.dryRun || persistedConfig.global.dryRun {
            errorBanner = "当前处于演练模式（dry_run），请先关闭演练模式后再写入 App Secret。"
            return
        }
        isFeishuAuthBusy = true
        errorBanner = nil
        statusBanner = "正在将飞书 App Secret 安全写入系统钥匙串..."
        let runner = cliRunner
        Task { [weak self] in
            let res: Result<Void, Error> = await Task.detached(priority: .userInitiated) {
                do {
                    try await runner.setFeishuAppSecret(trimmed)
                    return .success(())
                } catch {
                    return .failure(error)
                }
            }.value
            await MainActor.run {
                guard let self else { return }
                self.isFeishuAuthBusy = false
                switch res {
                case .success:
                    onSaved()
                    self.statusBanner = "已通过 assistant-core 将飞书 App Secret 安全写入钥匙串。"
                    self.refreshFeishuAuthStatus(reportErrors: true)
                case .failure(let err):
                    self.errorBanner = "写入飞书 App Secret 失败：\(err.localizedDescription)"
                }
            }
        }
    }

    public func startFeishuDirectAuth() {
        guard !isFeishuAuthBusy else { return }
        if hasUnsavedConfigEdits {
            errorBanner = "请先保存当前飞书配置（模式、App ID 与个人 open_id），再启动直连授权。"
            return
        }
        if config.global.dryRun || persistedConfig.global.dryRun {
            errorBanner = "当前处于演练模式（dry_run），请先关闭演练模式后再进行授权写入。"
            return
        }
        isFeishuAuthBusy = true
        errorBanner = nil
        feishuAuthChallenge = nil
        statusBanner = "正在向飞书申请设备授权链接..."
        let runner = cliRunner
        Task { [weak self] in
            let startRes: Result<FeishuDeviceAuthStartResponse, Error> = await Task.detached(priority: .userInitiated) {
                do { return .success(try await runner.startFeishuDeviceAuthNoWait()) }
                catch { return .failure(error) }
            }.value
            switch startRes {
            case .failure(let err):
                await MainActor.run {
                    guard let self else { return }
                    self.isFeishuAuthBusy = false
                    self.errorBanner = "发起飞书直连授权失败：\(err.localizedDescription)"
                }
            case .success(let ch):
                // B-F2: Enforce strict Feishu HTTPS host allowlist (no userinfo) and check NSWorkspace.open return value
                // BEFORE setting "opened" banner or starting the 260s --resume poller.
                let openedOk: Bool = await MainActor.run {
                    guard let self else { return false }
                    let rawUri = ch.verificationUriComplete.isEmpty ? ch.verificationUri : ch.verificationUriComplete
                    guard let safeUrl = CLIRunner.trustedFeishuAuthURL(from: rawUri) else {
                        self.isFeishuAuthBusy = false
                        self.feishuAuthChallenge = nil
                        self.errorBanner = "飞书返回的授权链接域名不受信任（已拦截跳转），请检查网络或配置。"
                        return false
                    }
                    guard NSWorkspace.shared.open(safeUrl) else {
                        self.isFeishuAuthBusy = false
                        self.feishuAuthChallenge = nil
                        self.errorBanner = "无法调用默认浏览器打开飞书授权页，请手动在终端执行 assistant-core feishu-auth。"
                        return false
                    }
                    self.feishuAuthChallenge = ch
                    self.statusBanner = "已在浏览器打开飞书授权页，请完成确认（授权码：\(ch.userCode)）..."
                    return true
                }
                guard openedOk else { return }
                let resumeRes: Result<Void, Error> = await Task.detached(priority: .userInitiated) {
                    do {
                        try await runner.resumeFeishuDeviceAuth()
                        return .success(())
                    } catch {
                        return .failure(error)
                    }
                }.value
                await MainActor.run {
                    guard let self else { return }
                    self.isFeishuAuthBusy = false
                    self.feishuAuthChallenge = nil
                    switch resumeRes {
                    case .success:
                        self.statusBanner = "飞书原生直连个人授权成功！"
                        self.refreshFeishuAuthStatus(reportErrors: true)
                    case .failure(let err):
                        self.errorBanner = "飞书直连授权未完成：\(err.localizedDescription)"
                        self.refreshFeishuAuthStatus(reportErrors: false)
                    }
                }
            }
        }
    }

    public func logoutFeishuDirectAuth() {
        guard !isFeishuAuthBusy else { return }
        // B-F5: Guard against unsaved Feishu config edits so logout targets the exact App ID shown.
        if hasUnsavedFeishuIdentityEdits {
            errorBanner = "请先保存当前的飞书配置（确保 App ID 与磁盘一致），再执行注销。"
            return
        }
        isFeishuAuthBusy = true
        errorBanner = nil
        let runner = cliRunner
        Task { [weak self] in
            let res: Result<Void, Error> = await Task.detached(priority: .userInitiated) {
                do {
                    try await runner.logoutFeishuAuth()
                    return .success(())
                } catch {
                    return .failure(error)
                }
            }.value
            await MainActor.run {
                guard let self else { return }
                self.isFeishuAuthBusy = false
                switch res {
                case .success:
                    self.feishuAuthChallenge = nil
                    // B-F5: Immediately reset local auth state to unauthenticated even if follow-up refresh fails.
                    let prev = self.feishuAuthStatus
                    self.feishuAuthStatus = FeishuAuthStatusResponse(
                        transportMode: prev?.transportMode ?? self.persistedConfig.channels.feishu.transportMode.rawValue,
                        botAppId: prev?.botAppId ?? self.persistedConfig.channels.feishu.botAppId,
                        oauth: FeishuOAuthStatusSummary(
                            hasAppSecret: prev?.oauth.hasAppSecret ?? false,
                            authorized: false,
                            status: "unauthenticated"
                        )
                    )
                    self.statusBanner = "已注销飞书直连个人 OAuth 凭据。"
                    self.refreshFeishuAuthStatus(reportErrors: true)
                case .failure(let err):
                    self.errorBanner = "注销飞书直连凭据失败：\(err.localizedDescription)"
                }
            }
        }
    }

    // MARK: - Polling & Off-MainActor I/O

    public func refreshAll() async {
        if isRefreshing {
            refreshRequestedWhileBusy = true
            return
        }
        isRefreshing = true
        defer { isRefreshing = false }

        while true {
            refreshRequestedWhileBusy = false
            await performSingleRefresh()
            if !refreshRequestedWhileBusy {
                break
            }
        }
    }

    private func performSingleRefresh() async {
        let startConfigEpoch = configEpoch
        let startEntitiesEpoch = entitiesEpoch
        let startRunsToken = runsRequestToken

        let cStore = configStore
        let sReader = storeReader
        let runLimit = logsPageSize
        let runOffset = runsPage * logsPageSize
        let runTaskId = filterTaskId.isEmpty ? nil : filterTaskId
        let runStatus = filterRunStatus.isEmpty ? nil : filterRunStatus
        let ipcSocket = config.global.ipcSocketPath
        let home = configStore.assistantHome

        let payload: RefreshPayload = await Task.detached(priority: .utility) {
            var loadedConfig: MonitorConfig?
            var configErr: String?
            if FileManager.default.fileExists(atPath: cStore.monitorConfigURL.path) {
                do {
                    loadedConfig = try cStore.loadMonitorConfig()
                } catch {
                    configErr = error.localizedDescription
                }
            }

            let entitiesResult: EntitiesDiskLoadResult
            if FileManager.default.fileExists(atPath: cStore.entitiesConfigURL.path) {
                do {
                    entitiesResult = .loaded(try cStore.loadEntitiesConfig())
                } catch {
                    entitiesResult = .corrupt(error.localizedDescription)
                }
            } else {
                entitiesResult = .missing
            }

            let health = try? sReader.readHealth()

            var snapshot: DashboardSnapshot?
            var snapshotErr: String?
            do {
                snapshot = try sReader.readDashboardSnapshot(
                    runLimit: runLimit,
                    invoiceLimit: 100,
                    runOffset: runOffset,
                    runTaskId: runTaskId,
                    runStatus: runStatus,
                    notificationLimit: runLimit,
                    pendingLimit: runLimit
                )
            } catch {
                snapshotErr = error.localizedDescription
            }

            let snapshots = cStore.listConfigSnapshots()

            let effectiveSocket = loadedConfig?.global.ipcSocketPath ?? ipcSocket
            let client = IPCClient(socketPath: effectiveSocket, assistantHome: home, timeoutSeconds: 2)
            let daemonTasks: Set<String>?
            if let resp = try? client.send(cmd: "status"), resp.ok {
                let rawList = resp.data?.objectValue?["running_tasks"]?.arrayValue ?? []
                daemonTasks = Set(rawList.compactMap(\.stringValue))
            } else {
                daemonTasks = nil
            }

            return RefreshPayload(
                loadedConfig: loadedConfig,
                configLoadError: configErr,
                entitiesResult: entitiesResult,
                health: health,
                snapshot: snapshot,
                snapshotError: snapshotErr,
                snapshots: snapshots,
                daemonRunningTasks: daemonTasks
            )
        }.value

        if let loadedConfig = payload.loadedConfig, startConfigEpoch == configEpoch {
            if persistedConfig != loadedConfig { persistedConfig = loadedConfig }
            if !hasUnsavedConfigEdits && config != loadedConfig {
                applyLoadedConfig(loadedConfig)
            }
        }

        if startEntitiesEpoch == entitiesEpoch {
            switch payload.entitiesResult {
            case .loaded(let loadedEntities):
                if entitiesLoadError != nil { entitiesLoadError = nil }
                if persistedEntities != loadedEntities { persistedEntities = loadedEntities }
                if !hasUnsavedEntitiesEdits && entities != loadedEntities {
                    applyLoadedEntities(loadedEntities)
                }
            case .missing:
                let empty = EntitiesConfig()
                if entitiesLoadError != nil { entitiesLoadError = nil }
                if persistedEntities != empty { persistedEntities = empty }
                if !hasUnsavedEntitiesEdits && entities != empty {
                    applyLoadedEntities(empty)
                }
            case .corrupt(let msg):
                let errText = "entities.json 解析失败（已拒绝覆盖，请先手动修复文件后点击重新加载）：\(msg)"
                if entitiesLoadError != errText { entitiesLoadError = errText }
            }
        }

        if let loadedHealth = payload.health, loadedHealth != health {
            health = loadedHealth
        }

        if let snap = payload.snapshot {
            if startRunsToken == runsRequestToken && runs != snap.runs { runs = snap.runs }
            if cursors != snap.cursors { cursors = snap.cursors }
            if notifications != snap.notifications { notifications = snap.notifications }
            if invoiceJobs != snap.invoiceJobs { invoiceJobs = snap.invoiceJobs }
            if pendingSubmitJobs != snap.pendingSubmitJobs { pendingSubmitJobs = snap.pendingSubmitJobs }
            if invoiceSummary != snap.invoiceSummary { invoiceSummary = snap.invoiceSummary }
            if pendingQueue != snap.pendingQueue { pendingQueue = snap.pendingQueue }
            if queuedPendingCount != snap.queuedPendingCount { queuedPendingCount = snap.queuedPendingCount }
            if inFlightItemIds.isEmpty {
                if items != snap.items { items = snap.items }
                if openItemsCount != snap.openItemsCount { openItemsCount = snap.openItemsCount }
            } else {
                let existingById = Dictionary(uniqueKeysWithValues: items.map { ($0.id, $0) })
                var openDelta = 0
                let mergedItems = snap.items.map { dbItem in
                    guard inFlightItemIds.contains(dbItem.id), let opt = existingById[dbItem.id] else {
                        return dbItem
                    }
                    if dbItem.isOpen && !opt.isOpen { openDelta -= 1 }
                    else if !dbItem.isOpen && opt.isOpen { openDelta += 1 }
                    return opt
                }
                if items != mergedItems { items = mergedItems }
                let nextOpenItems = max(0, snap.openItemsCount + openDelta)
                if openItemsCount != nextOpenItems { openItemsCount = nextOpenItems }
            }
            if inFlightPromiseIds.isEmpty {
                if promises != snap.promises { promises = snap.promises }
                if openPromisesCount != snap.openPromisesCount { openPromisesCount = snap.openPromisesCount }
            } else {
                let existingById = Dictionary(uniqueKeysWithValues: promises.map { ($0.id, $0) })
                var openDelta = 0
                let mergedPromises = snap.promises.map { dbPromise in
                    guard inFlightPromiseIds.contains(dbPromise.id), let opt = existingById[dbPromise.id] else {
                        return dbPromise
                    }
                    if dbPromise.isOpen && !opt.isOpen { openDelta -= 1 }
                    else if !dbPromise.isOpen && opt.isOpen { openDelta += 1 }
                    return opt
                }
                if promises != mergedPromises { promises = mergedPromises }
                let nextOpenPromises = max(0, snap.openPromisesCount + openDelta)
                if openPromisesCount != nextOpenPromises { openPromisesCount = nextOpenPromises }
            }
            if inFlightIssueIds.isEmpty && inFlightDeletedIssueIds.isEmpty {
                if recurringIssues != snap.recurringIssues { recurringIssues = snap.recurringIssues }
            } else {
                let existingById = Dictionary(uniqueKeysWithValues: recurringIssues.map { ($0.id, $0) })
                let mergedIssues = snap.recurringIssues
                    .filter { !inFlightDeletedIssueIds.contains($0.id) }
                    .map { inFlightIssueIds.contains($0.id) ? (existingById[$0.id] ?? $0) : $0 }
                if recurringIssues != mergedIssues { recurringIssues = mergedIssues }
            }
            if latestDigest != snap.latestDigest { latestDigest = snap.latestDigest }
            if latestWeeklyReport != snap.latestWeeklyReport { latestWeeklyReport = snap.latestWeeklyReport }
            if latestMonthlyReport != snap.latestMonthlyReport { latestMonthlyReport = snap.latestMonthlyReport }
            if inFlightDeletedBehaviorEpisodeIds.isEmpty {
                if behaviorEpisodes != snap.behaviorEpisodes { behaviorEpisodes = snap.behaviorEpisodes }
            } else {
                let mergedEpisodes = snap.behaviorEpisodes.filter { !inFlightDeletedBehaviorEpisodeIds.contains($0.id) }
                if behaviorEpisodes != mergedEpisodes { behaviorEpisodes = mergedEpisodes }
            }
            if inFlightPersonaRuleIds.isEmpty && inFlightDeletedPersonaRuleIds.isEmpty {
                if personaRules != snap.personaRules { personaRules = snap.personaRules }
                if personaMetrics != snap.personaMetrics { personaMetrics = snap.personaMetrics }
            } else {
                let existingById = Dictionary(uniqueKeysWithValues: personaRules.map { ($0.id, $0) })
                var adjustedMetrics = snap.personaMetrics
                let mergedRules = snap.personaRules
                    .filter { rule in
                        if inFlightDeletedPersonaRuleIds.contains(rule.id) {
                            Self.adjustRuleStatusMetrics(&adjustedMetrics, from: rule.status, to: nil)
                            return false
                        }
                        return true
                    }
                    .map { rule in
                        if inFlightPersonaRuleIds.contains(rule.id), let local = existingById[rule.id] {
                            Self.adjustRuleStatusMetrics(&adjustedMetrics, from: rule.status, to: local.status)
                            return local
                        }
                        return rule
                    }
                if personaRules != mergedRules { personaRules = mergedRules }
                if personaMetrics != adjustedMetrics { personaMetrics = adjustedMetrics }
            }
            if inFlightVoiceprintIds.isEmpty && inFlightDeletedVoiceprintIds.isEmpty {
                if voiceprints != snap.voiceprints { voiceprints = snap.voiceprints }
            } else {
                let existingById = Dictionary(uniqueKeysWithValues: voiceprints.map { ($0.id, $0) })
                let mergedVps = snap.voiceprints
                    .filter { !inFlightDeletedVoiceprintIds.contains($0.id) }
                    .map { inFlightVoiceprintIds.contains($0.id) ? (existingById[$0.id] ?? $0) : $0 }
                if voiceprints != mergedVps { voiceprints = mergedVps }
            }
            if voiceRecords != snap.voiceRecords { voiceRecords = snap.voiceRecords }
            if dailyLlmCalls != snap.todayLlmCalls { dailyLlmCalls = snap.todayLlmCalls }
            if monthlyLlmCalls != snap.monthLlmCalls { monthlyLlmCalls = snap.monthLlmCalls }
            if dailyLlmTokens != snap.todayLlmTokens { dailyLlmTokens = snap.todayLlmTokens }
            if whatsappSessionMeta != snap.whatsappSessions { whatsappSessionMeta = snap.whatsappSessions }
            if recentVoiceRuns != snap.recentVoiceRuns { recentVoiceRuns = snap.recentVoiceRuns }
        }

        if snapshots != payload.snapshots { snapshots = payload.snapshots }

        if let configErr = payload.configLoadError {
            errorBanner = "读取 monitor_config.json 失败：\(configErr)"
        } else if let snapshotErr = payload.snapshotError {
            errorBanner = "读取 assistant.db 失败：\(snapshotErr)"
        } else if errorBanner?.hasPrefix("读取 ") == true {
            errorBanner = nil
        }

        if let daemonTasks = payload.daemonRunningTasks {
            daemonStatusConsecutiveFailures = 0
            daemonRunningTasks = daemonTasks
        } else {
            daemonStatusConsecutiveFailures += 1
            if daemonStatusConsecutiveFailures >= 2 {
                daemonRunningTasks.removeAll()
            }
        }
        reconcileRunningTasks()

        await drainLocalNotificationSpool()
        await evaluateFallbackNotifications()
    }

    public func readVoiceRecordDetail(id: Int64) async -> VoiceTranscriptRecord? {
        let sReader = storeReader
        return await Task.detached(priority: .userInitiated) {
            try? sReader.readVoiceRecordDetail(recordId: id)
        }.value
    }

    public func searchVoiceRecordIds(query: String) async -> Set<Int64>? {
        let trimmed = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        let sReader = storeReader
        return await Task.detached(priority: .userInitiated) {
            try? sReader.searchVoiceRecordIds(query: trimmed, limit: 200)
        }.value
    }

    public func refreshMaskedApiKey(forBaseUrl overrideBaseUrl: String? = nil) {
        let targetBaseUrl = overrideBaseUrl ?? config.llm.baseUrl
        let targetOrigin = KeychainStore.originKey(forBaseUrl: targetBaseUrl)
        let persistedOrigin = KeychainStore.originKey(forBaseUrl: persistedConfig.llm.baseUrl)
        // F3: Invalid URLs never fall back to the active Keychain slot.
        // F7: Same valid origin prefers the active Keychain slot (authoritative runtime key).
        guard let validTargetOrigin = targetOrigin else {
            maskedApiKeyRequestToken &+= 1
            if maskedApiKey != "地址无效" {
                maskedApiKey = "地址无效"
            }
            return
        }
        let preferActive = (validTargetOrigin == persistedOrigin)
        let kcStore = keychainStore
        maskedApiKeyRequestToken &+= 1
        let token = maskedApiKeyRequestToken
        let mutEpoch = keychainMutationEpoch

        Task { [weak self] in
            let masked = await Task.detached(priority: .utility) {
                kcStore.maskedDisplay(forBaseUrl: targetBaseUrl, preferActive: preferActive)
            }.value
            await MainActor.run {
                guard let self,
                      self.maskedApiKeyRequestToken == token,
                      self.keychainMutationEpoch == mutEpoch,
                      KeychainStore.originKey(forBaseUrl: self.config.llm.baseUrl) == validTargetOrigin else { return }
                if self.maskedApiKey != masked {
                    self.maskedApiKey = masked
                }
            }
        }
    }

    public func loadFilteredRuns() async {
        runsRequestToken &+= 1
        let token = runsRequestToken
        let sReader = storeReader
        let limit = logsPageSize
        let offset = runsPage * logsPageSize
        let taskId = filterTaskId.isEmpty ? nil : filterTaskId
        let status = filterRunStatus.isEmpty ? nil : filterRunStatus

        let result: Result<[AssistantRun], Error> = await Task.detached(priority: .userInitiated) {
            Result {
                try sReader.readRuns(limit: limit, offset: offset, taskId: taskId, status: status)
            }
        }.value

        guard token == runsRequestToken else { return }
        switch result {
        case .success(let rows):
            if runs != rows { runs = rows }
            errorBanner = nil
        case .failure(let err):
            errorBanner = "读取执行记录失败：\(err.localizedDescription)"
        }
    }

    public func loadNotifications() async {
        notificationsRequestToken &+= 1
        let token = notificationsRequestToken
        let sReader = storeReader
        let limit = logsPageSize

        let result: Result<[NotificationRecord], Error> = await Task.detached(priority: .userInitiated) {
            Result {
                try sReader.readNotifications(limit: limit, offset: 0, status: nil)
            }
        }.value

        guard token == notificationsRequestToken else { return }
        switch result {
        case .success(let rows):
            if notifications != rows { notifications = rows }
        case .failure(let err):
            errorBanner = "读取通知记录失败：\(err.localizedDescription)"
        }
    }

    public func reloadEntitiesFromDisk() {
        entitiesEpoch &+= 1
        let cStore = configStore
        Task { [weak self] in
            let loadRes: EntitiesDiskLoadResult = await Task.detached(priority: .userInitiated) {
                if !FileManager.default.fileExists(atPath: cStore.entitiesConfigURL.path) {
                    return .missing
                }
                do {
                    return .loaded(try cStore.loadEntitiesConfig())
                } catch {
                    return .corrupt(error.localizedDescription)
                }
            }.value

            await MainActor.run {
                guard let self else { return }
                self.entitiesEpoch &+= 1
                switch loadRes {
                case .loaded(let loaded):
                    self.entitiesLoadError = nil
                    self.persistedEntities = loaded
                    self.applyLoadedEntities(loaded)
                    self.statusBanner = "已重新加载 entities.json"
                case .missing:
                    self.entitiesLoadError = nil
                    self.persistedEntities = EntitiesConfig()
                    self.applyLoadedEntities(EntitiesConfig())
                    self.statusBanner = "entities.json 尚不存在（使用空白词典）"
                case .corrupt(let msg):
                    self.entitiesLoadError = "entities.json 解析失败（已拒绝覆盖，请先手动修复文件）：\(msg)"
                }
            }
        }
    }

    public func syncDaemonStatus() async {
        let ipcSocket = config.global.ipcSocketPath
        let home = configStore.assistantHome
        let daemonTasks: Set<String>? = await Task.detached(priority: .utility) {
            let client = IPCClient(socketPath: ipcSocket, assistantHome: home, timeoutSeconds: 2)
            guard let resp = try? client.send(cmd: "status"), resp.ok else {
                return nil
            }
            let rawList = resp.data?.objectValue?["running_tasks"]?.arrayValue ?? []
            return Set(rawList.compactMap(\.stringValue))
        }.value

        if let daemonTasks {
            daemonStatusConsecutiveFailures = 0
            daemonRunningTasks = daemonTasks
        } else {
            daemonStatusConsecutiveFailures += 1
            if daemonStatusConsecutiveFailures >= 2 {
                daemonRunningTasks.removeAll()
            }
        }
        reconcileRunningTasks()
    }

    // MARK: - Config & Entities Persistence (Off-MainActor)

    public func resetUnsavedConfigEdits() {
        guard !isMutatingConfigOrKeychain else { return }
        llmApiKeyDraft = ""
        llmApiKeyDraftOrigin = nil
        invalidateLlmProbeState()
        applyLoadedConfig(persistedConfig)
        refreshMaskedApiKey(forBaseUrl: persistedConfig.llm.baseUrl)
        statusBanner = "已放弃未保存的配置更改"
    }

    public func saveConfig() {
        guard !isMutatingConfigOrKeychain else { return }
        NSApp.keyWindow?.makeFirstResponder(nil)
        let submittedConfig = config
        var draft = submittedConfig
        draft.global.redactOutbound = true
        // Enforce group-only (@g.us) WhatsApp whitelist when saving from UI while keeping legacy config loads safe.
        draft.channels.whatsapp.whitelistJids = draft.channels.whatsapp.whitelistJids.filter {
            WhatsAppReader.isGroupJid($0)
        }
        let invoiceTask = draft.tasks[WorkbenchTaskID.pipelineInvoice.rawValue]
        let invoiceLive = (invoiceTask?.enabled ?? false) && !draft.global.dryRun && !(invoiceTask?.dryRun ?? true)
        if invoiceLive && draft.channels.invoice.approvalCode.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            errorBanner = "安全拦截：发票流水线处于正式运行状态时，飞书审批模板编号不能为空（请先开启演练模式或填写审批模板编号）"
            return
        }
        // F1/F3/F10: Validate full config and pending API Key BEFORE touching Keychain or disk.
        do {
            try ConfigStore.validate(draft)
        } catch {
            errorBanner = error.localizedDescription
            return
        }
        let pendingRaw = validatedPendingDraftForCurrentOrigin()
        let validatedPendingKey: String?
        if let pendingRaw {
            do {
                validatedPendingKey = try KeychainStore.validateAPIKey(pendingRaw)
            } catch {
                errorBanner = error.localizedDescription
                return
            }
        } else {
            validatedPendingKey = nil
        }

        let oldBaseUrl = persistedConfig.llm.baseUrl
        let newBaseUrl = draft.llm.baseUrl
        let oldOrigin = KeychainStore.originKey(forBaseUrl: oldBaseUrl)
        let newOrigin = KeychainStore.originKey(forBaseUrl: newBaseUrl)
        let originChanged = (oldOrigin != newOrigin)
        if (originChanged || validatedPendingKey != nil) && newOrigin == nil {
            errorBanner = "接口地址无效，无法保存或切换 API Key"
            return
        }

        let savedPendingKey = (validatedPendingKey != nil)
        isMutatingConfigOrKeychain = true
        configEpoch &+= 1
        keychainMutationEpoch &+= 1
        let mutEpoch = keychainMutationEpoch
        let cStore = configStore
        let kc = keychainStore
        let ipcSocket = draft.global.ipcSocketPath
        let home = configStore.assistantHome

        Task { [weak self] in
            enum SaveStepOutcome {
                case fullSuccess(MonitorConfig, DaemonReloadOutcome, String)
                case configSavedKeychainFailed(MonitorConfig, String, Bool)
                case failed(Error)
            }
            let outcome: SaveStepOutcome = await Task.detached(priority: .userInitiated) {
                do {
                    // F1/F7: Archive old active key ONCE BEFORE touching disk (fail closed if archiving
                    // fails on cross-origin switch so the sole valid active key can never be lost).
                    if originChanged {
                        try kc.archiveActiveKey(forBaseUrl: oldBaseUrl)
                    }
                    try cStore.saveMonitorConfig(draft)
                } catch {
                    return .failed(error)
                }
                // Disk is now `draft`. Activate matching Keychain slot; on failure after cross-origin switch,
                // explicitly verify active-slot cleanup without swallowing delete errors (F1/F7).
                do {
                    let activeMasked = try kc.activateAPIKey(
                        fromBaseUrl: oldBaseUrl,
                        toBaseUrl: newBaseUrl,
                        pendingDraft: validatedPendingKey,
                        skipArchive: true
                    )
                    let reloadOutcome = Self.notifyDaemonReload(socketPath: ipcSocket, assistantHome: home)
                    return .fullSuccess(draft, reloadOutcome, activeMasked)
                } catch let kcErr {
                    var cleanedActive = !originChanged
                    if originChanged {
                        do {
                            try kc.deleteAPIKey()
                            cleanedActive = true
                        } catch {
                            cleanedActive = false
                        }
                    }
                    if cleanedActive {
                        _ = Self.notifyDaemonReload(socketPath: ipcSocket, assistantHome: home)
                    }
                    return .configSavedKeychainFailed(draft, kcErr.localizedDescription, cleanedActive)
                }
            }.value

            await MainActor.run {
                guard let self else { return }
                self.isMutatingConfigOrKeychain = false
                switch outcome {
                case .fullSuccess(let saved, let reloadOutcome, let activeMasked):
                    self.configEpoch &+= 1
                    self.persistedConfig = saved
                    if savedPendingKey,
                       self.keychainMutationEpoch == mutEpoch,
                       self.llmApiKeyDraft.trimmingCharacters(in: .whitespacesAndNewlines) == validatedPendingKey {
                        self.llmApiKeyDraft = ""
                        self.llmApiKeyDraftOrigin = nil
                    }
                    if self.keychainMutationEpoch == mutEpoch && KeychainStore.originKey(forBaseUrl: self.config.llm.baseUrl) == newOrigin {
                        self.maskedApiKey = activeMasked
                    }
                    if self.config == submittedConfig || self.config == draft {
                        self.applyLoadedConfig(saved)
                    } else {
                        self.hasUnsavedConfigEdits = (self.config != self.persistedConfig)
                    }
                    let keyNote = savedPendingKey ? "与 API Key " : ""
                    switch reloadOutcome {
                    case .reloaded:
                        self.statusBanner = "已保存配置\(keyNote)并通知后台服务热重载"
                        self.errorBanner = nil
                    case .daemonOffline:
                        self.statusBanner = "已保存配置\(keyNote)（后台服务未运行）"
                        self.errorBanner = nil
                    case .failed(let reloadErr):
                        self.statusBanner = "已保存配置\(keyNote)，但后台热重载失败"
                        self.errorBanner = "后台热重载失败：\(reloadErr)"
                    }
                case .configSavedKeychainFailed(let saved, let kcErrText, let cleanedActive):
                    self.configEpoch &+= 1
                    self.persistedConfig = saved
                    // F5: Preserve concurrent edits made while save was in-flight.
                    if self.config == submittedConfig || self.config == draft {
                        self.applyLoadedConfig(saved)
                    } else {
                        self.hasUnsavedConfigEdits = (self.config != self.persistedConfig)
                    }
                    self.refreshMaskedApiKey(forBaseUrl: self.config.llm.baseUrl)
                    if cleanedActive {
                        self.errorBanner = "配置已保存，但钥匙串密钥切换失败（已清除旧激活槽以阻断跨源复用）：\(kcErrText)"
                    } else {
                        self.errorBanner = "配置已保存，但钥匙串密钥切换及旧激活槽清理均失败，请立即检查或清除旧 API Key：\(kcErrText)"
                    }
                case .failed(let err):
                    self.errorBanner = err.localizedDescription
                }
            }
            await self?.refreshAll()
        }
    }

    public func saveEntities() {
        if entitiesLoadError != nil {
            errorBanner = "entities.json 处于损坏状态，已拒绝覆盖写入；请先手动修复文件并重新加载。"
            return
        }
        entitiesEpoch &+= 1
        let draft = entities
        let cStore = configStore

        Task { [weak self] in
            let result: Result<EntitiesConfig, Error> = await Task.detached(priority: .userInitiated) {
                do {
                    // Corrupt-file verification and atomic write execute together inside locks/entities.lock.
                    try cStore.saveEntitiesConfig(draft)
                    return .success(draft)
                } catch {
                    return .failure(error)
                }
            }.value

            await MainActor.run {
                guard let self else { return }
                switch result {
                case .success(let saved):
                    self.entitiesEpoch &+= 1
                    self.persistedEntities = saved
                    if self.entities == draft {
                        self.applyLoadedEntities(saved)
                    } else {
                        self.hasUnsavedEntitiesEdits = (self.entities != self.persistedEntities)
                    }
                    self.entitiesLoadError = nil
                    self.statusBanner = "已原子保存 entities.json"
                    self.errorBanner = nil
                case .failure(let err):
                    if err.localizedDescription.contains("解析失败") {
                        self.entitiesLoadError = err.localizedDescription
                    }
                    self.errorBanner = err.localizedDescription
                }
            }
        }
    }

    // MARK: - Serialized Global Pause & Task Enablement (including from_now)

    private nonisolated static func performSetGlobalPaused(
        _ paused: Bool,
        configStore: ConfigStore,
        fallbackConfig: MonitorConfig,
        ipcSocket: String?,
        assistantHome: URL
    ) -> Result<String, Error> {
        let cmd = paused ? "pause" : "resume"
        let client = IPCClient(socketPath: ipcSocket, assistantHome: assistantHome, timeoutSeconds: 5)
        do {
            let resp = try client.send(cmd: cmd)
            if resp.ok {
                return .success(paused ? "已通过后台服务开启全局暂停" : "已通过后台服务恢复全局运行")
            }
            return .failure(IPCError.invalidResponse(resp.error ?? "后台控制 \(cmd) 失败"))
        } catch let ipcErr as IPCError {
            guard case .connectFailed = ipcErr else {
                // Daemon was reachable and may have already applied the toggle; do NOT blindly overwrite disk.
                return .failure(ipcErr)
            }
            // Daemon offline: perform focused RMW under monitor_config.lock without clobbering unsaved drafts.
            do {
                _ = try configStore.updateMonitorConfigLocked(fallback: fallbackConfig) { diskCfg in
                    diskCfg.global.paused = paused
                    diskCfg.global.redactOutbound = true
                }
                return .success(paused ? "后台服务未运行，已离线写入全局暂停" : "后台服务未运行，已离线恢复运行")
            } catch let saveErr {
                return .failure(saveErr)
            }
        } catch {
            return .failure(error)
        }
    }

    public func toggleGlobalPause() {
        guard !isTogglingPause else { return }
        isTogglingPause = true
        configEpoch &+= 1

        let nextPaused = !config.global.paused
        let cStore = configStore
        let fallbackConfig = persistedConfig
        let ipcSocket = persistedConfig.global.ipcSocketPath ?? config.global.ipcSocketPath
        let home = configStore.assistantHome

        Task { [weak self] in
            let outcome: Result<String, Error> = await Task.detached(priority: .userInitiated) {
                Self.performSetGlobalPaused(
                    nextPaused,
                    configStore: cStore,
                    fallbackConfig: fallbackConfig,
                    ipcSocket: ipcSocket,
                    assistantHome: home
                )
            }.value

            await MainActor.run {
                guard let self else { return }
                self.isTogglingPause = false
                switch outcome {
                case .success(let msg):
                    self.configEpoch &+= 1
                    self.persistedConfig.global.paused = nextPaused
                    let wasDirty = self.hasUnsavedConfigEdits
                    self.isApplyingLoadedConfig = true
                    self.config.global.paused = nextPaused
                    self.isApplyingLoadedConfig = false
                    self.hasUnsavedConfigEdits = wasDirty && (self.config != self.persistedConfig)
                    self.statusBanner = msg
                    self.errorBanner = nil
                case .failure(let err):
                    self.errorBanner = "切换全局暂停失败：\(err.localizedDescription)"
                }
            }
            await self?.refreshAll()
        }
    }

    /// Persists `global.paused = true` via daemon IPC `"pause"` (falling back to atomic `ConfigStore` RMW when offline).
    /// Fails closed on reachable-daemon errors so quit flow never exits silently without pausing.
    public func pauseGloballyBeforeQuit() async -> Result<Void, Error> {
        configEpoch &+= 1
        let cStore = configStore
        let fallbackConfig = persistedConfig
        let ipcSocket = persistedConfig.global.ipcSocketPath ?? config.global.ipcSocketPath
        let home = configStore.assistantHome

        let outcome: Result<String, Error> = await Task.detached(priority: .userInitiated) {
            Self.performSetGlobalPaused(
                true,
                configStore: cStore,
                fallbackConfig: fallbackConfig,
                ipcSocket: ipcSocket,
                assistantHome: home
            )
        }.value

        switch outcome {
        case .success(let msg):
            configEpoch &+= 1
            persistedConfig.global.paused = true
            let wasDirty = hasUnsavedConfigEdits
            isApplyingLoadedConfig = true
            config.global.paused = true
            isApplyingLoadedConfig = false
            hasUnsavedConfigEdits = wasDirty && (config != persistedConfig)
            statusBanner = msg
            errorBanner = nil
            return .success(())
        case .failure(let err):
            errorBanner = "暂停后台失败：\(err.localizedDescription)"
            return .failure(err)
        }
    }

    public func effectiveDryRun(for taskId: String, requestedDryRun: Bool? = nil) -> Bool {
        config.global.dryRun || (requestedDryRun ?? config.tasks[taskId]?.dryRun ?? true)
    }

    public func setTaskEnabled(_ taskId: String, enabled: Bool, resumeMode: String? = nil) {
        guard !isUpdatingTaskState else { return }
        isUpdatingTaskState = true
        configEpoch &+= 1

        let cStore = configStore
        let runner = cliRunner
        let fallbackConfig = persistedConfig
        let ipcSocket = persistedConfig.global.ipcSocketPath ?? config.global.ipcSocketPath
        let home = configStore.assistantHome

        Task { [weak self] in
            var fromNowBackend: String?
            if enabled && resumeMode == "from_now" {
                // Advance cursor BEFORE enabling task in config so scheduler cannot race-catch-up old history.
                let advanceOutcome: Result<String, Error> = await Task.detached(priority: .userInitiated) {
                    let client = IPCClient(socketPath: ipcSocket, assistantHome: home, timeoutSeconds: 8)
                    do {
                        let resp = try client.send(cmd: "from-now", args: ["task_id": .string(taskId)])
                        if resp.ok {
                            return .success("后台服务")
                        }
                        let errMsg = resp.error ?? "后台推进游标失败"
                        if !errMsg.localizedCaseInsensitiveContains("unknown IPC command") {
                            return .failure(IPCError.invalidResponse(errMsg))
                        }
                    } catch let ipcErr as IPCError {
                        guard case .connectFailed = ipcErr else {
                            return .failure(ipcErr)
                        }
                    } catch {
                        return .failure(error)
                    }
                    do {
                        _ = try await runner.advanceFromNow(taskId: taskId)
                        return .success("命令行工具")
                    } catch {
                        return .failure(error)
                    }
                }.value

                switch advanceOutcome {
                case .failure(let err):
                    await MainActor.run {
                        guard let self else { return }
                        self.isUpdatingTaskState = false
                        self.errorBanner = "推进 \(taskId) 游标 (from_now) 失败，已保持关闭防止历史刷屏：\(err.localizedDescription)"
                    }
                    return
                case .success(let backend):
                    fromNowBackend = backend
                }
            }

            // Focused single-task RMW under locks/monitor_config.lock against latest disk config,
            // never committing unrelated unsaved edits from other console tabs.
            let saveRes: Result<(MonitorConfig, TaskConfig, DaemonReloadOutcome), Error> = await Task.detached(priority: .userInitiated) {
                do {
                    var updatedTask = TaskConfig(enabled: enabled, dryRun: true)
                    let savedDisk = try cStore.updateMonitorConfigLocked(fallback: fallbackConfig) { diskCfg in
                        var task = diskCfg.tasks[taskId] ?? TaskConfig(enabled: enabled, dryRun: true)
                        if enabled && taskId == WorkbenchTaskID.pipelineInvoice.rawValue
                            && !(diskCfg.global.dryRun || task.dryRun)
                            && diskCfg.channels.invoice.approvalCode.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                            task.dryRun = true
                        }
                        task.enabled = enabled
                        diskCfg.tasks[taskId] = task
                        diskCfg.global.redactOutbound = true
                        updatedTask = task
                    }
                    let reloadSocket = savedDisk.global.ipcSocketPath ?? ipcSocket
                    let reloadOutcome = Self.notifyDaemonReload(socketPath: reloadSocket, assistantHome: home)
                    return .success((savedDisk, updatedTask, reloadOutcome))
                } catch {
                    return .failure(error)
                }
            }.value

            await MainActor.run {
                guard let self else { return }
                self.isUpdatingTaskState = false
                switch saveRes {
                case .success(let (savedDisk, updatedTask, reloadOutcome)):
                    self.configEpoch &+= 1
                    self.persistedConfig = savedDisk
                    if !self.hasUnsavedConfigEdits {
                        self.applyLoadedConfig(savedDisk)
                    } else {
                        let wasDirty = self.hasUnsavedConfigEdits
                        self.isApplyingLoadedConfig = true
                        self.config.tasks[taskId] = updatedTask
                        self.isApplyingLoadedConfig = false
                        self.hasUnsavedConfigEdits = wasDirty && (self.config != self.persistedConfig)
                    }

                    let baseMsg: String
                    if let backend = fromNowBackend {
                        baseMsg = "已开启 \(taskId) 并通过 \(backend) 将游标推进至当前时间（仅读新增）"
                    } else if enabled, let resumeMode {
                        baseMsg = "已开启 \(taskId)（策略：\(resumeMode)）"
                    } else {
                        baseMsg = enabled ? "已开启 \(taskId)" : "已关闭 \(taskId)"
                    }

                    switch reloadOutcome {
                    case .reloaded:
                        self.statusBanner = baseMsg
                        self.errorBanner = nil
                    case .daemonOffline:
                        self.statusBanner = "\(baseMsg)（后台服务未运行）"
                        self.errorBanner = nil
                    case .failed(let reloadErr):
                        self.statusBanner = "\(baseMsg)，但后台热重载失败"
                        self.errorBanner = "后台热重载失败：\(reloadErr)"
                    }

                    if enabled && resumeMode == "catch_up" {
                        self.runTask(taskId, dryRun: self.effectiveDryRun(for: taskId, requestedDryRun: updatedTask.dryRun))
                    }
                case .failure(let err):
                    if fromNowBackend != nil {
                        self.errorBanner = "游标已推进，但保存配置失败：\(err.localizedDescription)"
                    } else {
                        self.errorBanner = err.localizedDescription
                    }
                }
            }
            await self?.refreshAll()
        }
    }

    // MARK: - Task Execution & Supervision

    public func runTask(_ taskId: String, dryRun: Bool? = nil, forceDigest: Bool = false) {
        guard !runningTasks.contains(taskId) else { return }
        runningTasks.insert(taskId)
        runningTaskStartTimes[taskId] = Date()
        let useDryRun = effectiveDryRun(for: taskId, requestedDryRun: dryRun)
        let modeText = useDryRun ? "预览模式" : "正式运行"
        let rawTimeoutSec = config.tasks[taskId]?.timeoutSec ?? 120
        let effectiveTimeoutSec = TimeInterval(max(60, min(rawTimeoutSec, 900)))
        let ipcSocket = config.global.ipcSocketPath
        let home = configStore.assistantHome
        let runner = cliRunner

        Task { [weak self] in
            do {
                let response = try await Task.detached(priority: .userInitiated) {
                    let client = IPCClient(socketPath: ipcSocket, assistantHome: home, timeoutSeconds: 10)
                    return try client.runTask(taskId: taskId, dryRun: useDryRun, forceDigest: forceDigest)
                }.value

                await MainActor.run {
                    guard let self else { return }
                    if response.ok {
                        self.daemonRunningTasks.insert(taskId)
                        self.reconcileRunningTasks()
                        let display = WorkbenchTaskID(rawValue: taskId)?.shortName ?? taskId
                        self.statusBanner = forceDigest
                            ? "已触发强制重新生成晨报（\(modeText)）"
                            : "已触发后台任务「\(display)」（\(modeText)）"
                        self.errorBanner = nil
                    } else {
                        self.daemonRunningTasks.remove(taskId)
                        self.reconcileRunningTasks()
                        self.errorBanner = response.error ?? "后台触发失败"
                    }
                }
            } catch let ipcErr as IPCError {
                guard case .connectFailed = ipcErr else {
                    // Daemon was reachable and may already have started the task; never double-execute via CLI.
                    await MainActor.run {
                        guard let self else { return }
                        self.daemonRunningTasks.remove(taskId)
                        self.reconcileRunningTasks()
                        self.errorBanner = "触发任务「\(WorkbenchTaskID(rawValue: taskId)?.shortName ?? taskId)」时后台通信异常（未回退命令行工具以防重复执行）：\(ipcErr.localizedDescription)"
                    }
                    await self?.refreshAll()
                    return
                }
                await MainActor.run {
                    guard let self else { return }
                    self.localCliRunningTasks.insert(taskId)
                    self.reconcileRunningTasks()
                }
                do {
                    _ = try await runner.runTaskOnce(
                        taskId: taskId,
                        dryRun: useDryRun,
                        forceDigest: forceDigest,
                        timeoutSec: effectiveTimeoutSec
                    )
                    await MainActor.run {
                        guard let self else { return }
                        self.localCliRunningTasks.remove(taskId)
                        self.reconcileRunningTasks()
                        let display = WorkbenchTaskID(rawValue: taskId)?.shortName ?? taskId
                        self.statusBanner = forceDigest
                            ? "命令行工具已完成重新生成晨报（\(modeText)）"
                            : "命令行工具已执行任务「\(display)」（\(modeText)）"
                        self.errorBanner = nil
                    }
                } catch {
                    await MainActor.run {
                        guard let self else { return }
                        self.localCliRunningTasks.remove(taskId)
                        self.reconcileRunningTasks()
                        self.errorBanner = "运行「\(WorkbenchTaskID(rawValue: taskId)?.shortName ?? taskId)」失败：\(error.localizedDescription)"
                    }
                }
            } catch {
                await MainActor.run {
                    guard let self else { return }
                    self.reconcileRunningTasks()
                    self.errorBanner = "触发任务「\(WorkbenchTaskID(rawValue: taskId)?.shortName ?? taskId)」失败：\(error.localizedDescription)"
                }
            }
            await self?.refreshAll()
        }
    }

    public func regenerateDailyDigest() {
        runTask(
            WorkbenchTaskID.jobDigestAndHealth.rawValue,
            dryRun: effectiveDryRun(for: WorkbenchTaskID.jobDigestAndHealth.rawValue),
            forceDigest: true
        )
    }

    public func toggleGlobalDryRun(_ isDryRun: Bool) {
        let cStore = configStore
        let fallbackConfig = persistedConfig
        let ipcSocket = persistedConfig.global.ipcSocketPath ?? config.global.ipcSocketPath
        let home = configStore.assistantHome
        configEpoch &+= 1
        let opEpoch = configEpoch

        Task { [weak self] in
            let saveRes: Result<(MonitorConfig, DaemonReloadOutcome), Error> = await Task.detached(priority: .userInitiated) {
                do {
                    let savedDisk = try cStore.updateMonitorConfigLocked(fallback: fallbackConfig) { diskCfg in
                        if !isDryRun {
                            let invEnabled = diskCfg.tasks[WorkbenchTaskID.pipelineInvoice.rawValue]?.enabled ?? false
                            let invLive = invEnabled && !(diskCfg.tasks[WorkbenchTaskID.pipelineInvoice.rawValue]?.dryRun ?? true)
                            if invLive && diskCfg.channels.invoice.approvalCode.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                                throw ConfigStoreError.invalidTaskConfig("发票流水线已启用且非预览状态，必须先填写飞书审批模板编号")
                            }
                        }
                        diskCfg.global.dryRun = isDryRun
                        diskCfg.global.redactOutbound = true
                    }
                    let reloadSocket = savedDisk.global.ipcSocketPath ?? ipcSocket
                    let reloadOutcome = Self.notifyDaemonReload(socketPath: reloadSocket, assistantHome: home)
                    return .success((savedDisk, reloadOutcome))
                } catch {
                    return .failure(error)
                }
            }.value

            await MainActor.run {
                guard let self, self.configEpoch == opEpoch else { return }
                switch saveRes {
                case .success(let (savedDisk, reloadOutcome)):
                    self.configEpoch &+= 1
                    self.persistedConfig = savedDisk
                    if !self.hasUnsavedConfigEdits {
                        self.applyLoadedConfig(savedDisk)
                    } else {
                        let wasDirty = self.hasUnsavedConfigEdits
                        self.isApplyingLoadedConfig = true
                        self.config.global.dryRun = savedDisk.global.dryRun
                        self.isApplyingLoadedConfig = false
                        self.hasUnsavedConfigEdits = wasDirty && (self.config != self.persistedConfig)
                    }
                    let baseMsg = isDryRun ? "已开启全局演练模式" : "已关闭全局演练模式（正式运行）"
                    switch reloadOutcome {
                    case .reloaded:
                        self.statusBanner = baseMsg
                        self.errorBanner = nil
                    case .daemonOffline:
                        self.statusBanner = "\(baseMsg)（后台服务未运行）"
                        self.errorBanner = nil
                    case .failed(let reloadErr):
                        self.statusBanner = "\(baseMsg)，但后台热重载失败"
                        self.errorBanner = "后台热重载失败：\(reloadErr)"
                    }
                case .failure(let err):
                    self.errorBanner = "切换全局演练模式失败：\(err.localizedDescription)"
                }
            }
        }
    }

    public func setTaskDryRun(taskId: String, dryRun: Bool) {
        let cStore = configStore
        let fallbackConfig = persistedConfig
        let ipcSocket = persistedConfig.global.ipcSocketPath ?? config.global.ipcSocketPath
        let home = configStore.assistantHome
        configEpoch &+= 1
        let opEpoch = configEpoch

        Task { [weak self] in
            let saveRes: Result<(MonitorConfig, TaskConfig, DaemonReloadOutcome), Error> = await Task.detached(priority: .userInitiated) {
                do {
                    var updatedTask = TaskConfig(enabled: true, dryRun: dryRun)
                    let savedDisk = try cStore.updateMonitorConfigLocked(fallback: fallbackConfig) { diskCfg in
                        if !dryRun && taskId == WorkbenchTaskID.pipelineInvoice.rawValue
                            && diskCfg.channels.invoice.approvalCode.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                            throw ConfigStoreError.invalidTaskConfig("发票流水线必须先填写有效的飞书审批模板编号")
                        }
                        var task = diskCfg.tasks[taskId] ?? TaskConfig(enabled: true, dryRun: dryRun)
                        task.dryRun = dryRun
                        diskCfg.tasks[taskId] = task
                        diskCfg.global.redactOutbound = true
                        updatedTask = task
                    }
                    let reloadSocket = savedDisk.global.ipcSocketPath ?? ipcSocket
                    let reloadOutcome = Self.notifyDaemonReload(socketPath: reloadSocket, assistantHome: home)
                    return .success((savedDisk, updatedTask, reloadOutcome))
                } catch {
                    return .failure(error)
                }
            }.value

            await MainActor.run {
                guard let self, self.configEpoch == opEpoch else { return }
                switch saveRes {
                case .success(let (savedDisk, updatedTask, reloadOutcome)):
                    self.configEpoch &+= 1
                    self.persistedConfig = savedDisk
                    if !self.hasUnsavedConfigEdits {
                        self.applyLoadedConfig(savedDisk)
                    } else {
                        let wasDirty = self.hasUnsavedConfigEdits
                        self.isApplyingLoadedConfig = true
                        self.config.tasks[taskId] = updatedTask
                        self.isApplyingLoadedConfig = false
                        self.hasUnsavedConfigEdits = wasDirty && (self.config != self.persistedConfig)
                    }
                    let name = WorkbenchTaskID(rawValue: taskId)?.shortName ?? taskId
                    let baseMsg: String
                    if !dryRun && savedDisk.global.dryRun {
                        baseMsg = "已关闭「\(name)」单独预览，但全局「演练模式」仍开启"
                    } else {
                        baseMsg = dryRun ? "「\(name)」已切换为仅预览" : "「\(name)」已切换为正式运行"
                    }
                    switch reloadOutcome {
                    case .reloaded:
                        self.statusBanner = baseMsg
                        self.errorBanner = nil
                    case .daemonOffline:
                        self.statusBanner = "\(baseMsg)（后台服务未运行）"
                        self.errorBanner = nil
                    case .failed(let reloadErr):
                        self.statusBanner = "\(baseMsg)，但后台热重载失败"
                        self.errorBanner = "后台热重载失败：\(reloadErr)"
                    }
                case .failure(let err):
                    self.errorBanner = "切换任务运行模式失败：\(err.localizedDescription)"
                }
            }
        }
    }

    public func stripWhitelistDmIds(matchingTokens tokens: Set<String>) {
        let normalized = Set(tokens.map { $0.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() }.filter { !$0.isEmpty })
        guard !normalized.isEmpty else { return }
        let cStore = configStore
        let fallbackConfig = persistedConfig
        let ipcSocket = persistedConfig.global.ipcSocketPath ?? config.global.ipcSocketPath
        let home = configStore.assistantHome
        configEpoch &+= 1
        let opEpoch = configEpoch

        Task { [weak self] in
            let saveRes: Result<(MonitorConfig, Int, DaemonReloadOutcome), Error> = await Task.detached(priority: .userInitiated) {
                do {
                    var removedCount = 0
                    let savedDisk = try cStore.updateMonitorConfigLocked(fallback: fallbackConfig) { diskCfg in
                        let before = diskCfg.channels.wechat.whitelistDmIds.count
                        diskCfg.channels.wechat.whitelistDmIds.removeAll {
                            normalized.contains($0.trimmingCharacters(in: .whitespacesAndNewlines).lowercased())
                        }
                        removedCount = before - diskCfg.channels.wechat.whitelistDmIds.count
                        diskCfg.global.redactOutbound = true
                    }
                    let reloadOutcome: DaemonReloadOutcome = removedCount > 0
                        ? Self.notifyDaemonReload(socketPath: savedDisk.global.ipcSocketPath ?? ipcSocket, assistantHome: home)
                        : .reloaded
                    return .success((savedDisk, removedCount, reloadOutcome))
                } catch {
                    return .failure(error)
                }
            }.value

            await MainActor.run {
                guard let self, self.configEpoch == opEpoch else { return }
                switch saveRes {
                case .success(let (savedDisk, removedCount, reloadOutcome)):
                    guard removedCount > 0 else { return }
                    self.configEpoch &+= 1
                    self.persistedConfig = savedDisk
                    if !self.hasUnsavedConfigEdits {
                        self.applyLoadedConfig(savedDisk)
                    } else {
                        let wasDirty = self.hasUnsavedConfigEdits
                        self.isApplyingLoadedConfig = true
                        self.config.channels.wechat.whitelistDmIds = savedDisk.channels.wechat.whitelistDmIds
                        self.isApplyingLoadedConfig = false
                        self.hasUnsavedConfigEdits = wasDirty && (self.config != self.persistedConfig)
                    }
                    let msg = "已自动从私聊白名单移除 \(removedCount) 个离职成员账号"
                    if case .failed(let err) = reloadOutcome {
                        self.statusBanner = "\(msg)，但后台热重载失败"
                        self.errorBanner = "后台热重载失败：\(err)"
                    } else {
                        self.statusBanner = msg
                    }
                case .failure(let err):
                    self.errorBanner = "同步移除私聊白名单失败：\(err.localizedDescription)"
                }
            }
        }
    }

    public func killTask(_ taskId: String) {
        let runner = cliRunner
        let sock = config.global.ipcSocketPath
        let home = configStore.assistantHome
        let actionLabel = Self.ipcCommandLabel("kill")
        daemonRunningTasks.remove(taskId)
        localCliRunningTasks.remove(taskId)
        reconcileRunningTasks()

        Task { [weak self] in
            let (localKilled, ipcResult): (Bool, Result<IPCResponse, Error>) = await Task.detached(priority: .userInitiated) {
                let killedLocally = runner.killTask(taskId: taskId)
                do {
                    let client = IPCClient(socketPath: sock, assistantHome: home, timeoutSeconds: 5)
                    let resp = try client.send(cmd: "kill", args: ["task_id": .string(taskId)])
                    return (killedLocally, .success(resp))
                } catch {
                    return (killedLocally, .failure(error))
                }
            }.value

            await MainActor.run {
                guard let self else { return }
                switch ipcResult {
                case .success(let response):
                    if response.ok {
                        // daemon.rs returns {"killed": "<task_id>"} on kill and {"killed": false} when not running.
                        var daemonKilled = false
                        if case .object(let dict) = response.data {
                            if let b = dict["killed"]?.boolValue {
                                daemonKilled = b
                            } else if let s = dict["killed"]?.stringValue, !s.isEmpty {
                                daemonKilled = true
                            }
                        }
                        if daemonKilled || localKilled {
                            self.statusBanner = "已执行：\(actionLabel)"
                            self.errorBanner = nil
                        } else {
                            self.errorBanner = "中止任务失败：目标任务当前未在后台运行"
                        }
                    } else if localKilled {
                        self.statusBanner = "已中止本地任务进程"
                        self.errorBanner = nil
                    } else {
                        self.errorBanner = response.error ?? "执行「\(actionLabel)」失败"
                    }
                case .failure(let error):
                    if localKilled {
                        self.statusBanner = "已中止本地任务进程"
                        self.errorBanner = nil
                    } else {
                        let msg = error.localizedDescription
                        if msg.contains("errno 2") || msg.contains("errno 61") || msg.localizedCaseInsensitiveContains("no such file") || msg.localizedCaseInsensitiveContains("connection refused") {
                            self.errorBanner = "后台常驻服务尚未启动，暂时无法执行「\(actionLabel)」。确认加载后台服务后即可使用。"
                        } else {
                            self.errorBanner = "无法连接后台服务（\(actionLabel)）：\(msg)"
                        }
                    }
                }
            }
            await self?.refreshAll()
        }
    }

    public func restartLarkEvent() {
        sendIPCAsync(cmd: "lark-event-restart")
    }

    public func rollbackSnapshot(_ filename: String) {
        let trimmed = filename.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
              trimmed.hasSuffix(".json"),
              !trimmed.contains("/"),
              !trimmed.contains("\\"),
              !trimmed.contains("..") else {
            errorBanner = "非法的配置快照文件名：\(filename)"
            return
        }

        guard !isMutatingConfigOrKeychain else { return }
        isMutatingConfigOrKeychain = true
        llmApiKeyDraft = ""
        llmApiKeyDraftOrigin = nil
        invalidateLlmProbeState()
        configEpoch &+= 1
        keychainMutationEpoch &+= 1
        let opEpoch = configEpoch
        let mutEpoch = keychainMutationEpoch
        let oldBaseUrl = persistedConfig.llm.baseUrl
        let ipcSocket = config.global.ipcSocketPath
        let home = configStore.assistantHome
        let cStore = configStore
        let kc = keychainStore

        Task { [weak self] in
            enum RollbackOutcome {
                case success(MonitorConfig, String, String?)
                case partialError(MonitorConfig, String, String?)
                case failed(Error)
            }
            let outcome: RollbackOutcome = await Task.detached(priority: .userInitiated) {
                let client = IPCClient(socketPath: ipcSocket, assistantHome: home, timeoutSeconds: 5)
                let restored: MonitorConfig
                var msg: String
                var usedIpc = false
                var ipcPostCommitError: String? = nil
                do {
                    let resp = try client.send(cmd: "config-rollback", args: ["snapshot": .string(trimmed)])
                    if resp.ok {
                        restored = try cStore.loadMonitorConfig()
                        msg = "已通过后台服务回滚配置快照：\(trimmed)"
                        usedIpc = true
                    } else {
                        // F4: IPC may have already written the rolled-back config before failing a later step.
                        if let diskCfg = try? cStore.loadMonitorConfig(),
                           KeychainStore.originKey(forBaseUrl: diskCfg.llm.baseUrl) != KeychainStore.originKey(forBaseUrl: oldBaseUrl) {
                            restored = diskCfg
                            msg = ""
                            usedIpc = true
                            ipcPostCommitError = resp.error ?? "后台服务回滚配置快照返回失败"
                        } else {
                            return .failed(IPCError.invalidResponse(resp.error ?? "后台服务回滚配置快照失败"))
                        }
                    }
                } catch let ipcErr as IPCError {
                    if case .connectFailed = ipcErr {
                        // Offline fallback: validate & atomically restore snapshot directly via ConfigStore advisory locks.
                        do {
                            restored = try cStore.rollbackSnapshot(trimmed)
                            msg = "后台服务未运行，已离线原子回滚配置快照：\(trimmed)"
                        } catch let offlineErr {
                            return .failed(offlineErr)
                        }
                    } else if let diskCfg = try? cStore.loadMonitorConfig(),
                              KeychainStore.originKey(forBaseUrl: diskCfg.llm.baseUrl) != KeychainStore.originKey(forBaseUrl: oldBaseUrl) {
                        // F4: Uncertain IPC outcome where disk origin already changed -> still sync Keychain!
                        restored = diskCfg
                        msg = ""
                        usedIpc = true
                        ipcPostCommitError = ipcErr.localizedDescription
                    } else {
                        return .failed(ipcErr)
                    }
                } catch {
                    return .failed(error)
                }

                // F4: Synchronize active Keychain slot when rollback crosses LLM origins; never swallow failures.
                let oldOrigin = KeychainStore.originKey(forBaseUrl: oldBaseUrl)
                let restoredOrigin = KeychainStore.originKey(forBaseUrl: restored.llm.baseUrl)
                var syncedMasked: String? = nil
                if oldOrigin != restoredOrigin, restoredOrigin != nil {
                    do {
                        syncedMasked = try kc.activateAPIKey(
                            fromBaseUrl: oldBaseUrl,
                            toBaseUrl: restored.llm.baseUrl,
                            pendingDraft: nil
                        )
                        if usedIpc {
                            _ = Self.notifyDaemonReload(socketPath: restored.global.ipcSocketPath, assistantHome: home)
                        }
                    } catch let kcErr {
                        var cleanedActive = false
                        do {
                            try kc.deleteAPIKey()
                            cleanedActive = true
                        } catch {
                            cleanedActive = false
                        }
                        if cleanedActive && usedIpc {
                            _ = Self.notifyDaemonReload(socketPath: restored.global.ipcSocketPath, assistantHome: home)
                        }
                        let detail = cleanedActive
                            ? "配置已回滚，但目标接口钥匙串密钥切换失败（已清除旧激活槽）：\(kcErr.localizedDescription)"
                            : "配置已回滚，但密钥切换与旧激活槽清理均失败，请立即检查钥匙串：\(kcErr.localizedDescription)"
                        return .partialError(restored, detail, nil)
                    }
                }
                if let postErr = ipcPostCommitError {
                    return .partialError(restored, "后台回滚返回异常（磁盘配置与密钥已同步）：\(postErr)", syncedMasked)
                }
                return .success(restored, msg, syncedMasked)
            }.value

            await MainActor.run {
                guard let self else { return }
                self.isMutatingConfigOrKeychain = false
                guard self.configEpoch == opEpoch else { return }
                switch outcome {
                case .success(let restored, let msg, let syncedMasked):
                    self.configEpoch &+= 1
                    self.persistedConfig = restored
                    self.applyLoadedConfig(restored)
                    if let syncedMasked, self.keychainMutationEpoch == mutEpoch {
                        self.maskedApiKey = syncedMasked
                    } else {
                        self.refreshMaskedApiKey(forBaseUrl: restored.llm.baseUrl)
                    }
                    self.statusBanner = msg
                    self.errorBanner = nil
                case .partialError(let restored, let errMsg, let syncedMasked):
                    self.configEpoch &+= 1
                    self.persistedConfig = restored
                    self.applyLoadedConfig(restored)
                    if let syncedMasked, self.keychainMutationEpoch == mutEpoch {
                        self.maskedApiKey = syncedMasked
                    } else {
                        self.refreshMaskedApiKey(forBaseUrl: restored.llm.baseUrl)
                    }
                    self.errorBanner = errMsg
                case .failed(let err):
                    self.errorBanner = "回滚快照失败：\(err.localizedDescription)"
                }
            }
            await self?.refreshAll()
        }
    }

    public func runInspectionNow() {
        runTask(WorkbenchTaskID.jobDigestAndHealth.rawValue, dryRun: nil)
    }

    public func retryFailedTasks() {
        let failed = WorkbenchTaskID.allCases.filter {
            (config.tasks[$0.rawValue]?.enabled ?? false) && sourceConsecutiveFails($0.rawValue) > 0
        }
        if failed.isEmpty {
            statusBanner = "当前无已启用的失败任务"
            return
        }
        for task in failed {
            runTask(task.rawValue, dryRun: effectiveDryRun(for: task.rawValue))
        }
    }

    // MARK: - Utility, Cleanup, TCC & Queue Actions

    public static func normalizeResolutionNote(_ raw: String, maxChars: Int = 4000) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard trimmed.count > maxChars else { return trimmed }
        return String(trimmed.prefix(maxChars))
    }

    public func openLatestDigest() {
        let home = configStore.assistantHome
        Task { [weak self] in
            let latestPath: String? = await Task.detached(priority: .userInitiated) {
                StoreReader(assistantHome: home).readLatestDigest()?.path
            }.value

            await MainActor.run {
                guard let self else { return }
                if let latestPath {
                    guard let safeURL = self.safeRegularFileInsideAssistantHome(latestPath) else {
                        self.errorBanner = "安全拦截：晨报文件路径无效或超出应用目录"
                        return
                    }
                    NSWorkspace.shared.open(safeURL)
                } else {
                    self.statusBanner = "尚无晨报文件"
                }
            }
        }
    }

    public func openDigestInFinder() {
        openReportInFinder(latestDigest, kind: .daily)
    }

    private func safeRegularFileInsideAssistantHome(_ rawPath: String) -> URL? {
        let homeCanonical = configStore.assistantHome.resolvingSymlinksInPath().path
        let url = URL(fileURLWithPath: rawPath, isDirectory: false)
        var st = stat()
        guard lstat(url.path, &st) == 0, (st.st_mode & S_IFMT) == S_IFREG else {
            return nil
        }
        let canonical = url.resolvingSymlinksInPath().path
        guard canonical.hasPrefix(homeCanonical + "/") else {
            return nil
        }
        return URL(fileURLWithPath: canonical, isDirectory: false)
    }

    private func safeOpenDirectoryInsideAssistantHome(_ dir: URL, label: String, createIfMissing: Bool = true) {
        let homeCanonical = configStore.assistantHome.resolvingSymlinksInPath().path
        var st = stat()
        if lstat(dir.path, &st) == 0 {
            if (st.st_mode & S_IFMT) == S_IFLNK {
                errorBanner = "安全拦截：\(label)目录是符号链接，已拒绝打开"
                return
            }
            if (st.st_mode & S_IFMT) != S_IFDIR {
                errorBanner = "安全拦截：\(label)路径不是目录，已拒绝打开"
                return
            }
        } else if errno == ENOENT && createIfMissing {
            do {
                try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
            } catch {
                errorBanner = "创建\(label)目录失败：\(error.localizedDescription)"
                return
            }
        } else if errno == ENOENT {
            statusBanner = "尚无\(label)目录"
            return
        } else {
            errorBanner = "无法访问\(label)目录：\(String(cString: strerror(errno)))"
            return
        }
        guard lstat(dir.path, &st) == 0, (st.st_mode & S_IFMT) == S_IFDIR else {
            errorBanner = "安全拦截：\(label)路径异常，已拒绝打开"
            return
        }
        let canonical = dir.resolvingSymlinksInPath().path
        guard canonical.hasPrefix(homeCanonical + "/") else {
            errorBanner = "安全拦截：\(label)目录超出应用数据根目录，已拒绝打开"
            return
        }
        NSWorkspace.shared.open(URL(fileURLWithPath: canonical, isDirectory: true))
    }

    public func openReportExternally(_ doc: LatestDigestDocument?, kind: ReportKind) {
        if let doc {
            if let safe = safeRegularFileInsideAssistantHome(doc.path) {
                NSWorkspace.shared.open(safe)
                return
            } else if FileManager.default.fileExists(atPath: doc.path) {
                errorBanner = "安全拦截：\(kind.rawValue)文件路径异常或为符号链接，已拒绝打开"
                return
            }
        }
        let home = configStore.assistantHome
        let subdir = kind.subdir
        Task { [weak self] in
            let latestPath: String? = await Task.detached(priority: .userInitiated) {
                StoreReader(assistantHome: home).readLatestReport(subdir: subdir)?.path
            }.value

            await MainActor.run {
                guard let self else { return }
                if let latestPath, let safe = self.safeRegularFileInsideAssistantHome(latestPath) {
                    NSWorkspace.shared.open(safe)
                } else if latestPath != nil {
                    self.errorBanner = "安全拦截：\(kind.rawValue)文件路径异常或为符号链接，已拒绝打开"
                } else {
                    self.statusBanner = "尚无\(kind.rawValue)文件"
                }
            }
        }
    }

    public func openReportInFinder(_ doc: LatestDigestDocument?, kind: ReportKind) {
        if let doc, let safe = safeRegularFileInsideAssistantHome(doc.path) {
            NSWorkspace.shared.activateFileViewerSelecting([safe])
            return
        }
        let dir = storeReader.reportDirURL(subdir: kind.subdir)
        safeOpenDirectoryInsideAssistantHome(dir, label: kind.rawValue, createIfMissing: false)
    }

    public func openPersonaDirInFinder() {
        safeOpenDirectoryInsideAssistantHome(configStore.personaDirURL, label: "persona ")
    }

    public func openVoiceInboxInFinder() {
        safeOpenDirectoryInsideAssistantHome(configStore.voiceInboxDirURL, label: "语音收件箱")
    }

    public func openModelsDirInFinder() {
        let dir = configStore.assistantHome.appendingPathComponent("models", isDirectory: true)
        safeOpenDirectoryInsideAssistantHome(dir, label: "模型")
    }

    public func scanLocalVoiceModels() {
        modelScanToken &+= 1
        let token = modelScanToken
        let home = configStore.assistantHome
        let voiceCfg = config.channels.voice
        let integrations = config.channels.integrations
        Task { [weak self] in
            let (inv, readiness) = await Task.detached(priority: .utility) {
                (
                    LocalVoiceModelScanner.scan(assistantHome: home, sherpaOnnxBinDir: integrations.sherpaOnnxBinDir),
                    LocalVoiceModelScanner.inspectReadiness(
                        assistantHome: home,
                        voiceConfig: voiceCfg,
                        integrations: integrations
                    )
                )
            }.value
            await MainActor.run {
                guard let self, self.modelScanToken == token else { return }
                if self.availableGgmlModels != inv.ggmlModels { self.availableGgmlModels = inv.ggmlModels }
                if self.availableSenseVoiceDirs != inv.senseVoiceDirs { self.availableSenseVoiceDirs = inv.senseVoiceDirs }
                if self.sherpaOfflineReady != inv.sherpaOfflineOk { self.sherpaOfflineReady = inv.sherpaOfflineOk }
                if self.voiceModelReadiness != readiness { self.voiceModelReadiness = readiness }
            }
        }
        refreshPendingVoiceFiles()
    }

    public func refreshPendingVoiceFiles() {
        pendingVoiceFilesToken &+= 1
        let token = pendingVoiceFilesToken
        let inboxDir = configStore.voiceInboxDirURL
        let allowed = Self.allowedAudioExtensions
        Task { [weak self] in
            let files = await Task.detached(priority: .utility) {
                LocalVoiceModelScanner.listPendingAudioFiles(in: inboxDir, allowedExtensions: allowed)
            }.value
            await MainActor.run {
                guard let self, self.pendingVoiceFilesToken == token else { return }
                if self.pendingVoiceFiles != files { self.pendingVoiceFiles = files }
            }
        }
    }

    public func removePendingVoiceFile(_ url: URL) {
        guard !runningTasks.contains(WorkbenchTaskID.pipelineVoice.rawValue) else {
            errorBanner = "语音转写任务运行中，请等待完成后再移除待处理文件"
            return
        }
        let name = url.lastPathComponent
        let ext = url.pathExtension.lowercased()
        guard !name.isEmpty,
              !name.hasPrefix("."),
              !name.lowercased().hasSuffix(".tmp"),
              Self.allowedAudioExtensions.contains(ext) else {
            errorBanner = "安全拦截：目标不是有效的待处理音频文件"
            return
        }
        let inboxCanonical = configStore.voiceInboxDirURL.resolvingSymlinksInPath().path
        let parentCanonical = url.deletingLastPathComponent().resolvingSymlinksInPath().path
        guard parentCanonical == inboxCanonical else {
            errorBanner = "安全拦截：仅允许移除语音收件箱根目录下的待处理文件"
            return
        }
        var st = stat()
        guard lstat(url.path, &st) == 0, (st.st_mode & S_IFMT) == S_IFREG else {
            errorBanner = "安全拦截：目标不是有效的本地音频文件"
            return
        }
        do {
            try FileManager.default.trashItem(at: url, resultingItemURL: nil)
        } catch {
            errorBanner = "移至废纸篓失败：\(error.localizedDescription)"
            return
        }
        statusBanner = "已将 \(name) 移至废纸篓"
        errorBanner = nil
        refreshPendingVoiceFiles()
    }

    public func toggleVoiceDryRun(_ isDryRun: Bool) {
        let taskId = WorkbenchTaskID.pipelineVoice.rawValue
        let cStore = configStore
        let fallbackConfig = persistedConfig
        let ipcSocket = persistedConfig.global.ipcSocketPath ?? config.global.ipcSocketPath
        let home = configStore.assistantHome
        configEpoch &+= 1
        let opEpoch = configEpoch

        Task { [weak self] in
            let saveRes: Result<(MonitorConfig, TaskConfig, DaemonReloadOutcome), Error> = await Task.detached(priority: .userInitiated) {
                do {
                    var updatedTask = TaskConfig(enabled: true, dryRun: isDryRun)
                    let savedDisk = try cStore.updateMonitorConfigLocked(fallback: fallbackConfig) { diskCfg in
                        var task = diskCfg.tasks[taskId] ?? TaskConfig(enabled: true, dryRun: isDryRun)
                        task.dryRun = isDryRun
                        diskCfg.tasks[taskId] = task
                        diskCfg.global.redactOutbound = true
                        updatedTask = task
                    }
                    let reloadSocket = savedDisk.global.ipcSocketPath ?? ipcSocket
                    let reloadOutcome = Self.notifyDaemonReload(socketPath: reloadSocket, assistantHome: home)
                    return .success((savedDisk, updatedTask, reloadOutcome))
                } catch {
                    return .failure(error)
                }
            }.value

            await MainActor.run {
                guard let self, self.configEpoch == opEpoch else { return }
                switch saveRes {
                case .success(let (savedDisk, updatedTask, reloadOutcome)):
                    self.configEpoch &+= 1
                    self.persistedConfig = savedDisk
                    if !self.hasUnsavedConfigEdits {
                        self.applyLoadedConfig(savedDisk)
                    } else {
                        let wasDirty = self.hasUnsavedConfigEdits
                        self.isApplyingLoadedConfig = true
                        self.config.tasks[taskId] = updatedTask
                        self.isApplyingLoadedConfig = false
                        self.hasUnsavedConfigEdits = wasDirty && (self.config != self.persistedConfig)
                    }
                    let baseMsg: String
                    if !isDryRun && savedDisk.global.dryRun {
                        baseMsg = "已关闭语音单独预览，但全局「演练模式」仍开启"
                    } else {
                        baseMsg = isDryRun ? "录音纪要已切换为「仅预览」" : "录音纪要已切换为「正式运行」"
                    }
                    switch reloadOutcome {
                    case .reloaded:
                        self.statusBanner = baseMsg
                        self.errorBanner = nil
                    case .daemonOffline:
                        self.statusBanner = "\(baseMsg)（后台服务未运行）"
                        self.errorBanner = nil
                    case .failed(let reloadErr):
                        self.statusBanner = "\(baseMsg)，但后台热重载失败"
                        self.errorBanner = "后台热重载失败：\(reloadErr)"
                    }
                case .failure(let err):
                    self.errorBanner = "切换录音纪要运行模式失败：\(err.localizedDescription)"
                }
            }
        }
    }

    public func findVoiceRecordFileURL(filename: String) -> URL? {
        let trimmed = filename.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
              !trimmed.hasPrefix("."),
              !trimmed.lowercased().hasSuffix(".tmp"),
              !trimmed.contains("\0"),
              !trimmed.contains("/"),
              !trimmed.contains("\\"),
              trimmed != ".",
              trimmed != ".." else {
            return nil
        }
        let ext = (trimmed as NSString).pathExtension.lowercased()
        guard Self.allowedAudioExtensions.contains(ext) else {
            return nil
        }
        let fm = FileManager.default
        let inboxDir = configStore.voiceInboxDirURL
        let inboxCanonical = inboxDir.resolvingSymlinksInPath().path

        var candidateDirs: [URL] = [
            inboxDir,
            inboxDir.appendingPathComponent("archive", isDirectory: true)
        ]
        let archiveDir = inboxDir.appendingPathComponent("archive", isDirectory: true)
        if let subdirs = try? fm.contentsOfDirectory(
            at: archiveDir,
            includingPropertiesForKeys: [.isDirectoryKey, .isSymbolicLinkKey],
            options: [.skipsHiddenFiles]
        ) {
            for sub in subdirs {
                guard let vals = try? sub.resourceValues(forKeys: [.isDirectoryKey, .isSymbolicLinkKey]),
                      vals.isDirectory == true,
                      vals.isSymbolicLink != true else {
                    continue
                }
                candidateDirs.append(sub)
            }
        }

        for dir in candidateDirs {
            let candidate = dir.appendingPathComponent(trimmed, isDirectory: false)
            var st = stat()
            guard lstat(candidate.path, &st) == 0, (st.st_mode & S_IFMT) == S_IFREG else {
                continue
            }
            let candCanonical = candidate.resolvingSymlinksInPath().path
            if candCanonical.hasPrefix(inboxCanonical + "/") {
                return candidate
            }
        }
        return nil
    }

    public func isVoiceRecordInInbox(filename: String) -> Bool {
        guard let url = findVoiceRecordFileURL(filename: filename) else { return false }
        let parentCanonical = url.deletingLastPathComponent().resolvingSymlinksInPath().path
        let inboxCanonical = configStore.voiceInboxDirURL.resolvingSymlinksInPath().path
        return parentCanonical == inboxCanonical
    }

    public func openVoiceRecordFile(filename: String) {
        guard let url = findVoiceRecordFileURL(filename: filename) else {
            errorBanner = "未在语音收件箱或归档目录中找到「\(filename)」"
            return
        }
        NSWorkspace.shared.open(url)
    }

    public var microphonePermissionGranted: Bool {
        AVCaptureDevice.authorizationStatus(for: .audio) == .authorized
    }

    public var screenCapturePermissionGranted: Bool {
        CGPreflightScreenCaptureAccess()
    }

    public func openMicrophonePrivacySettings() {
        if let url = URL(string: "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone") {
            NSWorkspace.shared.open(url)
        }
    }

    public func openScreenCapturePrivacySettings() {
        if let url = URL(string: "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture") {
            NSWorkspace.shared.open(url)
        }
    }

    // MARK: - Voiceprints & Speaker Binding (IPC)

    public func renameVoiceprint(
        id: Int64,
        displayName: String,
        onResult: (@MainActor (Bool) -> Void)? = nil
    ) {
        let trimmed = displayName.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        let idx = voiceprints.firstIndex(where: { $0.id == id })
        let prev = idx.map { voiceprints[$0] }
        let nextEpoch = (voiceprintMutationEpochs[id] ?? 0) &+ 1
        voiceprintMutationEpochs[id] = nextEpoch
        inFlightVoiceprintIds.insert(id)
        if let idx {
            voiceprints[idx].displayName = trimmed
        }

        let ipcSocket = config.global.ipcSocketPath
        let home = configStore.assistantHome
        Task { [weak self] in
            let outcome: Result<Void, Error> = await Task.detached(priority: .userInitiated) {
                do {
                    let client = IPCClient(socketPath: ipcSocket, assistantHome: home, timeoutSeconds: 5)
                    let resp = try client.renameVoiceprint(id: id, displayName: trimmed)
                    guard resp.ok else {
                        return .failure(IPCError.invalidResponse(resp.error ?? "声纹重命名失败"))
                    }
                    return .success(())
                } catch {
                    return .failure(error)
                }
            }.value

            await MainActor.run {
                guard let self else { return }
                let isLatest = (self.voiceprintMutationEpochs[id] == nextEpoch)
                if isLatest {
                    self.inFlightVoiceprintIds.remove(id)
                    self.voiceprintMutationEpochs.removeValue(forKey: id)
                }
                switch outcome {
                case .success:
                    self.statusBanner = "已更新声纹名称为「\(trimmed)」"
                    self.errorBanner = nil
                    onResult?(true)
                case .failure(let err):
                    if isLatest, let prev, let curIdx = self.voiceprints.firstIndex(where: { $0.id == id }) {
                        self.voiceprints[curIdx] = prev
                    }
                    self.errorBanner = "重命名声纹失败：\(err.localizedDescription)"
                    onResult?(false)
                }
            }
            await self?.refreshAll()
        }
    }

    public func deleteVoiceprint(
        id: Int64,
        onResult: (@MainActor (Bool) -> Void)? = nil
    ) {
        let prevIndex = voiceprints.firstIndex(where: { $0.id == id })
        let prev = prevIndex.map { voiceprints[$0] }
        let nextEpoch = (voiceprintMutationEpochs[id] ?? 0) &+ 1
        voiceprintMutationEpochs[id] = nextEpoch
        inFlightDeletedVoiceprintIds.insert(id)
        inFlightVoiceprintIds.remove(id)
        if let prevIndex {
            voiceprints.remove(at: prevIndex)
        }

        let ipcSocket = config.global.ipcSocketPath
        let home = configStore.assistantHome
        Task { [weak self] in
            let outcome: Result<Void, Error> = await Task.detached(priority: .userInitiated) {
                do {
                    let client = IPCClient(socketPath: ipcSocket, assistantHome: home, timeoutSeconds: 5)
                    _ = try await client.deleteVoiceprint(id: id)
                    return .success(())
                } catch {
                    return .failure(error)
                }
            }.value

            await MainActor.run {
                guard let self else { return }
                let isLatest = (self.voiceprintMutationEpochs[id] == nextEpoch)
                if isLatest {
                    self.inFlightDeletedVoiceprintIds.remove(id)
                    self.voiceprintMutationEpochs.removeValue(forKey: id)
                }
                switch outcome {
                case .success:
                    self.statusBanner = "已删除声纹记录"
                    self.errorBanner = nil
                    onResult?(true)
                case .failure(let err):
                    if isLatest, let prev, !self.voiceprints.contains(where: { $0.id == id }) {
                        let insertAt = min(prevIndex ?? self.voiceprints.count, self.voiceprints.count)
                        self.voiceprints.insert(prev, at: insertAt)
                    }
                    self.errorBanner = "删除声纹失败：\(err.localizedDescription)"
                    onResult?(false)
                }
            }
            await self?.refreshAll()
        }
    }

    public func bindVoiceSpeaker(
        recordId: Int64,
        speakerLabel: String,
        displayName: String,
        saveVoiceprint: Bool = true,
        onResult: (@MainActor (Bool) -> Void)? = nil
    ) {
        let trimmedName = displayName.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedLabel = speakerLabel.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedName.isEmpty, !trimmedLabel.isEmpty else { return }

        let bindKey = "\(recordId)|\(trimmedLabel)"
        let nextEpoch = (speakerBindMutationEpochs[bindKey] ?? 0) &+ 1
        speakerBindMutationEpochs[bindKey] = nextEpoch
        bindingSpeakerIds.insert(bindKey)

        let ipcSocket = config.global.ipcSocketPath
        let home = configStore.assistantHome
        Task { [weak self] in
            let outcome: Result<Bool, Error> = await Task.detached(priority: .userInitiated) {
                do {
                    let client = IPCClient(socketPath: ipcSocket, assistantHome: home, timeoutSeconds: 8)
                    let resp = try client.bindVoiceSpeaker(
                        recordId: recordId,
                        speakerLabel: trimmedLabel,
                        displayName: trimmedName,
                        saveVoiceprint: saveVoiceprint
                    )
                    guard resp.ok else {
                        return .failure(IPCError.invalidResponse(resp.error ?? "绑定说话人失败"))
                    }
                    var voiceprintSaved = false
                    if case .object(let dict) = resp.data {
                        if case .bool(let updated) = dict["updated"], !updated {
                            return .failure(IPCError.invalidResponse("未找到对应的录音或说话人记录，未能更新"))
                        }
                        if let vpId = dict["voiceprint_id"]?.intValue, vpId > 0 {
                            voiceprintSaved = true
                        }
                    }
                    return .success(voiceprintSaved)
                } catch {
                    return .failure(error)
                }
            }.value

            let shouldRefresh = await MainActor.run { () -> Bool in
                guard let self else { return false }
                let isLatest = (self.speakerBindMutationEpochs[bindKey] == nextEpoch)
                guard isLatest else {
                    onResult?(false)
                    return false
                }
                self.bindingSpeakerIds.remove(bindKey)
                self.speakerBindMutationEpochs.removeValue(forKey: bindKey)
                switch outcome {
                case .success(let voiceprintSaved):
                    self.statusBanner = voiceprintSaved
                        ? "已将「\(trimmedLabel)」命名为「\(trimmedName)」并保存声纹"
                        : "已将「\(trimmedLabel)」命名为「\(trimmedName)」"
                    self.errorBanner = nil
                    onResult?(true)
                case .failure(let err):
                    let msg = err.localizedDescription
                    if msg.contains("errno 2") || msg.contains("errno 61") || msg.localizedCaseInsensitiveContains("connection refused") || msg.localizedCaseInsensitiveContains("no such file") {
                        self.errorBanner = "绑定说话人需要后台常驻服务运行，请先启动后台服务后重试"
                    } else {
                        self.errorBanner = "绑定说话人失败：\(msg)"
                    }
                    onResult?(false)
                }
                return true
            }
            if shouldRefresh {
                await self?.refreshAll()
            }
        }
    }

    // MARK: - Optimistic Workspace Mutations (IPC -> CLI Fallback + Undo)

    public func dismissUndoBanner() {
        undoDismissTask?.cancel()
        undoDismissTask = nil
        undoBanner = nil
    }

    public func undoLastStatusChange() {
        guard let current = undoBanner else { return }
        dismissUndoBanner()
        switch current.action {
        case .itemStatus(let id, let previousStatus, let previousSnoozedUntil):
            updateItem(id: id, status: previousStatus, resolutionNote: nil, snoozedUntil: previousSnoozedUntil, allowUndo: false)
        case .promiseStatus(let id, let previousStatus):
            updatePromise(id: id, status: previousStatus, resolutionNote: nil, allowUndo: false)
        }
    }

    private func presentUndoBanner(_ state: UndoToastState) {
        undoDismissTask?.cancel()
        undoBanner = state
        let targetId = state.id
        undoDismissTask = Task { [weak self] in
            try? await Task.sleep(nanoseconds: 4_000_000_000)
            guard !Task.isCancelled else { return }
            await MainActor.run {
                guard let self, self.undoBanner?.id == targetId else { return }
                self.undoBanner = nil
            }
        }
    }

    public func updateItem(
        id: Int64,
        status: String? = nil,
        resolutionNote: String? = nil,
        snoozedUntil: String? = nil,
        allowUndo: Bool = false,
        onResult: (@MainActor (Bool) -> Void)? = nil
    ) {
        let normalizedNote = resolutionNote.map { Self.normalizeResolutionNote($0) }
        guard status != nil || normalizedNote != nil || snoozedUntil != nil else { return }
        let idx = items.firstIndex(where: { $0.id == id })
        let prevItem = idx.map { items[$0] }
        var appliedOpenDelta = 0

        let nextEpoch = (itemMutationEpochs[id] ?? 0) &+ 1
        itemMutationEpochs[id] = nextEpoch
        inFlightItemIds.insert(id)

        if let idx, let prev = prevItem {
            var updated = prev
            if let status { updated.status = status }
            if let normalizedNote { updated.resolutionNote = normalizedNote }
            if let snoozedUntil { updated.snoozedUntil = snoozedUntil }
            items[idx] = updated
            if let status, status != prev.status {
                if prev.status == "open" && status != "open" {
                    openItemsCount = max(0, openItemsCount - 1)
                    appliedOpenDelta = -1
                } else if prev.status != "open" && status == "open" {
                    openItemsCount += 1
                    appliedOpenDelta = 1
                }
                if allowUndo {
                    let msg: String
                    switch status {
                    case "done": msg = "已标记完成"
                    case "ignored": msg = "已忽略该事项"
                    case "open": msg = "已重新打开"
                    default: msg = "已更新事项状态"
                    }
                    presentUndoBanner(UndoToastState(message: msg, action: .itemStatus(id: id, previousStatus: prev.status, previousSnoozedUntil: prev.snoozedUntil)))
                }
            }
        }

        let ipcSocket = config.global.ipcSocketPath
        let home = configStore.assistantHome
        let runner = cliRunner

        Task { [weak self] in
            let outcome: Result<String, Error> = await Task.detached(priority: .userInitiated) {
                let client = IPCClient(socketPath: ipcSocket, assistantHome: home, timeoutSeconds: 5)
                do {
                    let resp = try client.updateItem(
                        id: id,
                        status: status,
                        resolutionNote: normalizedNote,
                        snoozedUntil: snoozedUntil
                    )
                    if resp.ok { return .success("Daemon") }
                    let errMsg = resp.error ?? "IPC item_update 失败"
                    if !errMsg.localizedCaseInsensitiveContains("unknown IPC command") {
                        return .failure(IPCError.invalidResponse(errMsg))
                    }
                } catch let ipcErr as IPCError {
                    guard case .connectFailed = ipcErr else {
                        return .failure(ipcErr)
                    }
                } catch {
                    return .failure(error)
                }
                do {
                    _ = try await runner.updateItem(
                        id: id,
                        status: status,
                        resolutionNote: normalizedNote,
                        snoozedUntil: snoozedUntil
                    )
                    return .success("CLI")
                } catch {
                    return .failure(error)
                }
            }.value

            await MainActor.run {
                guard let self else { return }
                let isLatest = (self.itemMutationEpochs[id] == nextEpoch)
                if isLatest {
                    self.inFlightItemIds.remove(id)
                    self.itemMutationEpochs.removeValue(forKey: id)
                }
                switch outcome {
                case .success:
                    if normalizedNote != nil && status == nil {
                        self.statusBanner = "已保存处理备注"
                    } else if status == nil && snoozedUntil == "" {
                        self.statusBanner = "已解除暂缓提醒"
                    }
                    self.errorBanner = nil
                    onResult?(true)
                case .failure(let err):
                    if isLatest, let prev = prevItem, let curIdx = self.items.firstIndex(where: { $0.id == id }) {
                        self.items[curIdx] = prev
                        if appliedOpenDelta != 0 {
                            self.openItemsCount = max(0, self.openItemsCount - appliedOpenDelta)
                        }
                        if case .itemStatus(let undoId, _, _) = self.undoBanner?.action, undoId == id {
                            self.dismissUndoBanner()
                        }
                    }
                    self.errorBanner = "更新事项失败：\(err.localizedDescription)"
                    onResult?(false)
                }
            }
            await self?.refreshAll()
        }
    }

    public func updatePromise(
        id: Int64,
        status: String? = nil,
        resolutionNote: String? = nil,
        allowUndo: Bool = false,
        onResult: (@MainActor (Bool) -> Void)? = nil
    ) {
        let normalizedNote = resolutionNote.map { Self.normalizeResolutionNote($0) }
        guard status != nil || normalizedNote != nil else { return }
        let idx = promises.firstIndex(where: { $0.id == id })
        let prevPromise = idx.map { promises[$0] }
        var appliedOpenDelta = 0

        let nextEpoch = (promiseMutationEpochs[id] ?? 0) &+ 1
        promiseMutationEpochs[id] = nextEpoch
        inFlightPromiseIds.insert(id)

        if let idx, let prev = prevPromise {
            var updated = prev
            if let status { updated.status = status }
            if let normalizedNote { updated.resolutionNote = normalizedNote }
            promises[idx] = updated
            if let status, status != prev.status {
                if prev.isOpen && !updated.isOpen {
                    openPromisesCount = max(0, openPromisesCount - 1)
                    appliedOpenDelta = -1
                } else if !prev.isOpen && updated.isOpen {
                    openPromisesCount += 1
                    appliedOpenDelta = 1
                }
                if allowUndo {
                    let msg: String
                    switch status {
                    case "done": msg = "已标记承诺兑现"
                    case "cancelled": msg = "已取消该承诺"
                    default: msg = "已更新承诺状态"
                    }
                    presentUndoBanner(UndoToastState(message: msg, action: .promiseStatus(id: id, previousStatus: prev.status)))
                }
            }
        }

        let ipcSocket = config.global.ipcSocketPath
        let home = configStore.assistantHome
        let runner = cliRunner

        Task { [weak self] in
            let outcome: Result<String, Error> = await Task.detached(priority: .userInitiated) {
                let client = IPCClient(socketPath: ipcSocket, assistantHome: home, timeoutSeconds: 5)
                do {
                    let resp = try client.updatePromise(id: id, status: status, resolutionNote: normalizedNote)
                    if resp.ok { return .success("Daemon") }
                    let errMsg = resp.error ?? "IPC promise_update 失败"
                    if !errMsg.localizedCaseInsensitiveContains("unknown IPC command") {
                        return .failure(IPCError.invalidResponse(errMsg))
                    }
                } catch let ipcErr as IPCError {
                    guard case .connectFailed = ipcErr else {
                        return .failure(ipcErr)
                    }
                } catch {
                    return .failure(error)
                }
                do {
                    _ = try await runner.updatePromise(id: id, status: status, resolutionNote: normalizedNote)
                    return .success("CLI")
                } catch {
                    return .failure(error)
                }
            }.value

            await MainActor.run {
                guard let self else { return }
                let isLatest = (self.promiseMutationEpochs[id] == nextEpoch)
                if isLatest {
                    self.inFlightPromiseIds.remove(id)
                    self.promiseMutationEpochs.removeValue(forKey: id)
                }
                switch outcome {
                case .success:
                    if normalizedNote != nil && status == nil {
                        self.statusBanner = "已保存承诺备注"
                    }
                    self.errorBanner = nil
                    onResult?(true)
                case .failure(let err):
                    if isLatest, let prev = prevPromise, let curIdx = self.promises.firstIndex(where: { $0.id == id }) {
                        self.promises[curIdx] = prev
                        if appliedOpenDelta != 0 {
                            self.openPromisesCount = max(0, self.openPromisesCount - appliedOpenDelta)
                        }
                        if case .promiseStatus(let undoId, _) = self.undoBanner?.action, undoId == id {
                            self.dismissUndoBanner()
                        }
                    }
                    self.errorBanner = "更新承诺失败：\(err.localizedDescription)"
                    onResult?(false)
                }
            }
            await self?.refreshAll()
        }
    }

    public func updateRecurringIssue(
        id: Int64,
        rootCauseOrFix: String,
        onResult: (@MainActor (Bool) -> Void)? = nil
    ) {
        let normalizedFix = Self.normalizeResolutionNote(rootCauseOrFix)
        let idx = recurringIssues.firstIndex(where: { $0.id == id })
        let prevIssue = idx.map { recurringIssues[$0] }

        let nextEpoch = (issueMutationEpochs[id] ?? 0) &+ 1
        issueMutationEpochs[id] = nextEpoch
        inFlightIssueIds.insert(id)

        if let idx, let prev = prevIssue {
            var updated = prev
            updated.rootCauseOrFix = normalizedFix
            recurringIssues[idx] = updated
        }

        let ipcSocket = config.global.ipcSocketPath
        let home = configStore.assistantHome
        let runner = cliRunner

        Task { [weak self] in
            let outcome: Result<String, Error> = await Task.detached(priority: .userInitiated) {
                let client = IPCClient(socketPath: ipcSocket, assistantHome: home, timeoutSeconds: 5)
                do {
                    let resp = try client.updateRecurringIssue(id: id, rootCauseOrFix: normalizedFix)
                    if resp.ok { return .success("Daemon") }
                    let errMsg = resp.error ?? "IPC issue_update 失败"
                    if !errMsg.localizedCaseInsensitiveContains("unknown IPC command") {
                        return .failure(IPCError.invalidResponse(errMsg))
                    }
                } catch let ipcErr as IPCError {
                    guard case .connectFailed = ipcErr else {
                        return .failure(ipcErr)
                    }
                } catch {
                    return .failure(error)
                }
                do {
                    _ = try await runner.updateRecurringIssue(id: id, rootCauseOrFix: normalizedFix)
                    return .success("CLI")
                } catch {
                    return .failure(error)
                }
            }.value

            await MainActor.run {
                guard let self else { return }
                let isLatest = (self.issueMutationEpochs[id] == nextEpoch)
                if isLatest {
                    self.inFlightIssueIds.remove(id)
                    self.issueMutationEpochs.removeValue(forKey: id)
                }
                switch outcome {
                case .success:
                    self.statusBanner = "已保存根因与对策"
                    self.errorBanner = nil
                    onResult?(true)
                case .failure(let err):
                    if isLatest, let prev = prevIssue, let curIdx = self.recurringIssues.firstIndex(where: { $0.id == id }) {
                        self.recurringIssues[curIdx] = prev
                    }
                    self.errorBanner = "保存复发问题对策失败：\(err.localizedDescription)"
                    onResult?(false)
                }
            }
            await self?.refreshAll()
        }
    }

    public func deleteRecurringIssue(id: Int64, onResult: ((Bool) -> Void)? = nil) {
        let prevIndex = recurringIssues.firstIndex(where: { $0.id == id })
        let prevIssue = prevIndex.map { recurringIssues[$0] }

        let nextEpoch = (issueMutationEpochs[id] ?? 0) &+ 1
        issueMutationEpochs[id] = nextEpoch
        inFlightDeletedIssueIds.insert(id)
        inFlightIssueIds.remove(id)

        if let prevIndex {
            recurringIssues.remove(at: prevIndex)
        }

        let ipcSocket = config.global.ipcSocketPath
        let home = configStore.assistantHome
        let runner = cliRunner

        Task { [weak self] in
            let outcome: Result<String, Error> = await Task.detached(priority: .userInitiated) {
                let client = IPCClient(socketPath: ipcSocket, assistantHome: home, timeoutSeconds: 5)
                do {
                    _ = try await client.deleteRecurringIssue(id: id)
                    return .success("Daemon")
                } catch let ipcErr as IPCError {
                    switch ipcErr {
                    case .connectFailed:
                        break
                    case .invalidResponse(let msg) where msg.localizedCaseInsensitiveContains("unknown IPC command"):
                        break
                    default:
                        return .failure(ipcErr)
                    }
                } catch {
                    return .failure(error)
                }
                do {
                    try await runner.deleteRecurringIssue(id: id)
                    return .success("CLI")
                } catch {
                    return .failure(error)
                }
            }.value

            await MainActor.run {
                guard let self else { return }
                let isLatest = (self.issueMutationEpochs[id] == nextEpoch)
                if isLatest {
                    self.inFlightDeletedIssueIds.remove(id)
                    self.issueMutationEpochs.removeValue(forKey: id)
                }
                switch outcome {
                case .success:
                    self.statusBanner = "已删除复发问题记录"
                    self.errorBanner = nil
                    onResult?(true)
                case .failure(let err):
                    if isLatest, let prev = prevIssue, !self.recurringIssues.contains(where: { $0.id == id }) {
                        let insertAt = min(prevIndex ?? self.recurringIssues.count, self.recurringIssues.count)
                        self.recurringIssues.insert(prev, at: insertAt)
                    }
                    self.errorBanner = "删除复发问题失败：\(err.localizedDescription)"
                    onResult?(false)
                }
            }
            await self?.refreshAll()
        }
    }

    // MARK: - AI Persona Rules CRUD (Optimistic + IPC -> CLI Fallback)

    public func upsertPersonaRule(
        audienceBucket: String,
        category: String,
        ruleText: String,
        status: String = "confirmed",
        sourceNote: String = "手动添加",
        onResult: (@MainActor (Bool) -> Void)? = nil
    ) {
        let trimmedText = ruleText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedText.isEmpty else { return }
        let bucket = audienceBucket.trimmingCharacters(in: .whitespacesAndNewlines)
        let cat = category.trimmingCharacters(in: .whitespacesAndNewlines)
        let note = sourceNote.trimmingCharacters(in: .whitespacesAndNewlines)

        let ipcSocket = config.global.ipcSocketPath
        let home = configStore.assistantHome
        let runner = cliRunner

        Task { [weak self] in
            let outcome: Result<String, Error> = await Task.detached(priority: .userInitiated) {
                let client = IPCClient(socketPath: ipcSocket, assistantHome: home, timeoutSeconds: 5)
                do {
                    let resp = try client.upsertPersonaRule(
                        audienceBucket: bucket,
                        category: cat,
                        ruleText: trimmedText,
                        status: status,
                        sourceNote: note
                    )
                    if resp.ok { return .success("后台服务") }
                    let errMsg = resp.error ?? "后台新增习惯原则失败"
                    if !errMsg.localizedCaseInsensitiveContains("unknown IPC command") {
                        return .failure(IPCError.invalidResponse(errMsg))
                    }
                } catch let ipcErr as IPCError {
                    guard case .connectFailed = ipcErr else {
                        return .failure(ipcErr)
                    }
                } catch {
                    return .failure(error)
                }
                do {
                    _ = try await runner.upsertPersonaRule(
                        audienceBucket: bucket,
                        category: cat,
                        ruleText: trimmedText,
                        status: status,
                        sourceNote: note
                    )
                    return .success("命令行工具")
                } catch {
                    return .failure(error)
                }
            }.value

            await MainActor.run {
                guard let self else { return }
                switch outcome {
                case .success:
                    self.statusBanner = "已添加习惯原则"
                    self.errorBanner = nil
                    onResult?(true)
                case .failure(let err):
                    self.errorBanner = "添加习惯原则失败：\(err.localizedDescription)"
                    onResult?(false)
                }
            }
            await self?.refreshAll()
        }
    }

    public func updatePersonaRule(
        id: Int64,
        status: String? = nil,
        ruleText: String? = nil,
        onResult: (@MainActor (Bool) -> Void)? = nil
    ) {
        guard status != nil || ruleText != nil else { return }
        let idx = personaRules.firstIndex(where: { $0.id == id })
        let prevRule = idx.map { personaRules[$0] }

        let nextEpoch = (personaRuleMutationEpochs[id] ?? 0) &+ 1
        personaRuleMutationEpochs[id] = nextEpoch
        inFlightPersonaRuleIds.insert(id)

        if let idx, let prev = prevRule {
            var updated = prev
            if let status { updated.status = status }
            if let ruleText { updated.ruleText = ruleText }
            personaRules[idx] = updated
            Self.adjustRuleStatusMetrics(&personaMetrics, from: prev.status, to: updated.status)
        }

        let ipcSocket = config.global.ipcSocketPath
        let home = configStore.assistantHome
        let runner = cliRunner

        Task { [weak self] in
            let outcome: Result<String, Error> = await Task.detached(priority: .userInitiated) {
                let client = IPCClient(socketPath: ipcSocket, assistantHome: home, timeoutSeconds: 5)
                do {
                    let resp = try client.updatePersonaRule(id: id, status: status, ruleText: ruleText)
                    if resp.ok { return .success("后台服务") }
                    let errMsg = resp.error ?? "后台更新习惯原则失败"
                    if !errMsg.localizedCaseInsensitiveContains("unknown IPC command") {
                        return .failure(IPCError.invalidResponse(errMsg))
                    }
                } catch let ipcErr as IPCError {
                    guard case .connectFailed = ipcErr else {
                        return .failure(ipcErr)
                    }
                } catch {
                    return .failure(error)
                }
                do {
                    _ = try await runner.updatePersonaRule(id: id, status: status, ruleText: ruleText)
                    return .success("命令行工具")
                } catch {
                    return .failure(error)
                }
            }.value

            await MainActor.run {
                guard let self else { return }
                let isLatest = (self.personaRuleMutationEpochs[id] == nextEpoch)
                if isLatest {
                    self.inFlightPersonaRuleIds.remove(id)
                    self.personaRuleMutationEpochs.removeValue(forKey: id)
                }
                switch outcome {
                case .success:
                    self.statusBanner = "已更新习惯原则"
                    self.errorBanner = nil
                    onResult?(true)
                case .failure(let err):
                    if isLatest, let prev = prevRule, let curIdx = self.personaRules.firstIndex(where: { $0.id == id }) {
                        let currentStatus = self.personaRules[curIdx].status
                        self.personaRules[curIdx] = prev
                        Self.adjustRuleStatusMetrics(&self.personaMetrics, from: currentStatus, to: prev.status)
                    }
                    self.errorBanner = "更新习惯原则失败：\(err.localizedDescription)"
                    onResult?(false)
                }
            }
            await self?.refreshAll()
        }
    }

    public func deletePersonaRule(id: Int64, onResult: (@MainActor (Bool) -> Void)? = nil) {
        let prevIndex = personaRules.firstIndex(where: { $0.id == id })
        let prevRule = prevIndex.map { personaRules[$0] }

        let nextEpoch = (personaRuleMutationEpochs[id] ?? 0) &+ 1
        personaRuleMutationEpochs[id] = nextEpoch
        inFlightDeletedPersonaRuleIds.insert(id)
        inFlightPersonaRuleIds.remove(id)

        if let prevIndex {
            personaRules.remove(at: prevIndex)
            Self.adjustRuleStatusMetrics(&personaMetrics, from: prevRule?.status, to: nil)
        }

        let ipcSocket = config.global.ipcSocketPath
        let home = configStore.assistantHome
        let runner = cliRunner

        Task { [weak self] in
            let outcome: Result<String, Error> = await Task.detached(priority: .userInitiated) {
                let client = IPCClient(socketPath: ipcSocket, assistantHome: home, timeoutSeconds: 5)
                do {
                    _ = try await client.deletePersonaRule(id: id)
                    return .success("后台服务")
                } catch let ipcErr as IPCError {
                    switch ipcErr {
                    case .connectFailed:
                        break
                    case .invalidResponse(let msg) where msg.localizedCaseInsensitiveContains("unknown IPC command"):
                        break
                    default:
                        return .failure(ipcErr)
                    }
                } catch {
                    return .failure(error)
                }
                do {
                    try await runner.deletePersonaRule(id: id)
                    return .success("命令行工具")
                } catch {
                    return .failure(error)
                }
            }.value

            await MainActor.run {
                guard let self else { return }
                let isLatest = (self.personaRuleMutationEpochs[id] == nextEpoch)
                if isLatest {
                    self.inFlightDeletedPersonaRuleIds.remove(id)
                    self.personaRuleMutationEpochs.removeValue(forKey: id)
                }
                switch outcome {
                case .success:
                    self.statusBanner = "已删除习惯原则"
                    self.errorBanner = nil
                    onResult?(true)
                case .failure(let err):
                    if isLatest, let prev = prevRule, !self.personaRules.contains(where: { $0.id == id }) {
                        let insertAt = min(prevIndex ?? self.personaRules.count, self.personaRules.count)
                        self.personaRules.insert(prev, at: insertAt)
                        Self.adjustRuleStatusMetrics(&self.personaMetrics, from: nil, to: prev.status)
                    }
                    self.errorBanner = "删除习惯原则失败：\(err.localizedDescription)"
                    onResult?(false)
                }
            }
            await self?.refreshAll()
        }
    }

    public func deleteBehaviorEpisode(id: Int64, onResult: (@MainActor (Bool) -> Void)? = nil) {
        let prevIndex = behaviorEpisodes.firstIndex(where: { $0.id == id })
        let prevEpisode = prevIndex.map { behaviorEpisodes[$0] }

        let nextEpoch = (behaviorEpisodeMutationEpochs[id] ?? 0) &+ 1
        behaviorEpisodeMutationEpochs[id] = nextEpoch
        inFlightDeletedBehaviorEpisodeIds.insert(id)

        if let prevIndex {
            behaviorEpisodes.remove(at: prevIndex)
            if personaMetrics.totalEpisodes > 0 {
                personaMetrics.totalEpisodes -= 1
            }
        }

        let ipcSocket = config.global.ipcSocketPath
        let home = configStore.assistantHome
        let runner = cliRunner

        Task { [weak self] in
            let outcome: Result<String, Error> = await Task.detached(priority: .userInitiated) {
                let client = IPCClient(socketPath: ipcSocket, assistantHome: home, timeoutSeconds: 5)
                do {
                    _ = try await client.deleteBehaviorEpisode(id: id)
                    return .success("后台服务")
                } catch let ipcErr as IPCError {
                    switch ipcErr {
                    case .connectFailed:
                        break
                    case .invalidResponse(let msg) where msg.localizedCaseInsensitiveContains("unknown IPC command"):
                        break
                    default:
                        return .failure(ipcErr)
                    }
                } catch {
                    return .failure(error)
                }
                do {
                    try await runner.deleteBehaviorEpisode(id: id)
                    return .success("命令行工具")
                } catch {
                    return .failure(error)
                }
            }.value

            await MainActor.run {
                guard let self else { return }
                let isLatest = (self.behaviorEpisodeMutationEpochs[id] == nextEpoch)
                if isLatest {
                    self.inFlightDeletedBehaviorEpisodeIds.remove(id)
                    self.behaviorEpisodeMutationEpochs.removeValue(forKey: id)
                }
                switch outcome {
                case .success:
                    self.statusBanner = "已剔除误配样本"
                    self.errorBanner = nil
                    onResult?(true)
                case .failure(let err):
                    if isLatest, let prev = prevEpisode, !self.behaviorEpisodes.contains(where: { $0.id == id }) {
                        let insertAt = min(prevIndex ?? self.behaviorEpisodes.count, self.behaviorEpisodes.count)
                        self.behaviorEpisodes.insert(prev, at: insertAt)
                        self.personaMetrics.totalEpisodes += 1
                    }
                    self.errorBanner = "剔除样本失败：\(err.localizedDescription)"
                    onResult?(false)
                }
            }
            await self?.refreshAll()
        }
    }

    private static func adjustRuleStatusMetrics(
        _ metrics: inout PersonaMetricsSnapshot,
        from oldStatus: String?,
        to newStatus: String?
    ) {
        if oldStatus == newStatus { return }
        if oldStatus == "confirmed" {
            metrics.confirmedRulesCount = max(0, metrics.confirmedRulesCount - 1)
        } else if oldStatus == "candidate" {
            metrics.candidateRulesCount = max(0, metrics.candidateRulesCount - 1)
        }
        if newStatus == "confirmed" {
            metrics.confirmedRulesCount += 1
        } else if newStatus == "candidate" {
            metrics.candidateRulesCount += 1
        }
    }

    public func openFullDiskAccessSettings() {
        guard let url = URL(string: Self.fullDiskAccessSettingsURL) else { return }
        NSWorkspace.shared.open(url)
        statusBanner = "已打开系统设置 -> 完全磁盘访问权限 (TCC)"
    }

    public func cleanupOldLogsAndBackups(retentionDays: Int = 14) {
        guard !isCleaningUp else { return }
        isCleaningUp = true
        let home = configStore.assistantHome
        let safeDays = max(1, retentionDays)

        Task { [weak self] in
            let summary: Result<(deletedCount: Int, freedBytes: Int64), Error> = await Task.detached(priority: .utility) {
                let fm = FileManager.default
                let cutoff = Date().addingTimeInterval(-Double(safeDays) * 86_400.0)
                var deletedCount = 0
                var freedBytes: Int64 = 0

                func cleanDir(_ dirURL: URL, keepNewest: Int) throws {
                    guard fm.fileExists(atPath: dirURL.path) else { return }
                    let resolvedBase = dirURL.resolvingSymlinksInPath().standardizedFileURL.path
                    let basePrefix = resolvedBase.hasSuffix("/") ? resolvedBase : resolvedBase + "/"
                    let entries = try fm.contentsOfDirectory(
                        at: dirURL,
                        includingPropertiesForKeys: [.isRegularFileKey, .isSymbolicLinkKey, .contentModificationDateKey, .fileSizeKey],
                        options: [.skipsHiddenFiles]
                    )

                    var files: [(url: URL, mtime: Date, size: Int64)] = []
                    for entry in entries {
                        let vals = try entry.resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey, .contentModificationDateKey, .fileSizeKey])
                        if vals.isSymbolicLink == true || vals.isRegularFile != true {
                            continue
                        }
                        let resolvedEntry = entry.resolvingSymlinksInPath().standardizedFileURL.path
                        guard resolvedEntry.hasPrefix(basePrefix) else { continue }
                        files.append((entry, vals.contentModificationDate ?? .distantPast, Int64(vals.fileSize ?? 0)))
                    }

                    files.sort { $0.mtime > $1.mtime }
                    for (idx, item) in files.enumerated() {
                        if idx < keepNewest { continue }
                        if item.mtime < cutoff {
                            try fm.removeItem(at: item.url)
                            deletedCount += 1
                            freedBytes += item.size
                        }
                    }
                }

                do {
                    try cleanDir(home.appendingPathComponent("logs", isDirectory: true), keepNewest: 2)
                    try cleanDir(home.appendingPathComponent("backups", isDirectory: true), keepNewest: 3)
                    return .success((deletedCount, freedBytes))
                } catch {
                    return .failure(error)
                }
            }.value

            await MainActor.run {
                guard let self else { return }
                self.isCleaningUp = false
                switch summary {
                case .success(let (count, bytes)):
                    if count == 0 {
                        self.statusBanner = "无可清理的过期日志或备份（保留近 \(safeDays) 天及最新备份）"
                    } else {
                        let mb = Double(bytes) / (1024.0 * 1024.0)
                        self.statusBanner = String(format: "已清理 %d 个过期日志/备份文件，释放 %.2f MB", count, mb)
                    }
                    self.errorBanner = nil
                case .failure(let err):
                    self.errorBanner = "清理日志与备份失败：\(err.localizedDescription)"
                }
            }
            await self?.refreshAll()
        }
    }

    public func flushPendingQueue(itemId: Int64? = nil, force: Bool = true) {
        guard !isFlushingQueue else { return }
        isFlushingQueue = true
        let ipcSocket = config.global.ipcSocketPath
        let home = configStore.assistantHome
        let runner = cliRunner
        let isDryRun = config.global.dryRun

        Task { [weak self] in
            let outcome: Result<String, Error> = await Task.detached(priority: .userInitiated) {
                let client = IPCClient(socketPath: ipcSocket, assistantHome: home, timeoutSeconds: 15)
                do {
                    let resp = try client.flushPendingQueue(dryRun: isDryRun, force: force, id: itemId)
                    guard resp.ok else {
                        return .failure(IPCError.invalidResponse(resp.error ?? "后台发送积压提醒失败"))
                    }
                    let obj = resp.data?.objectValue ?? [:]
                    let flushedCount = obj["flushed_count"]?.intValue ?? 0
                    let floodCollapsed = obj["flood_collapsed"]?.boolValue ?? false
                    let skippedOutsideWindow = obj["skipped_outside_window"]?.boolValue ?? false
                    let effectiveDryRun = obj["dry_run"]?.boolValue ?? isDryRun
                    if skippedOutsideWindow {
                        return .success("当前处于静默时段，暂未发送")
                    }
                    if effectiveDryRun {
                        let suffix = floodCollapsed ? "（触发断网合并摘要）" : ""
                        return .success("预览完成：待发送 \(flushedCount) 条积压提醒\(suffix)")
                    }
                    if flushedCount == 0 {
                        return .success(itemId != nil ? "该条提醒不存在或已非待发送状态" : "当前无可发送的积压提醒")
                    }
                    if floodCollapsed {
                        return .success("已合并发送 \(flushedCount) 条积压提醒（断网合并摘要）")
                    }
                    return .success("已发送 \(flushedCount) 条积压提醒")
                } catch let ipcErr as IPCError {
                    guard case .connectFailed = ipcErr else {
                        // Daemon was reachable and may have already flushed; never double-flush via CLI tick.
                        return .failure(ipcErr)
                    }
                    if itemId != nil {
                        return .failure(IPCError.invalidResponse("后台服务未运行，暂无法单独发送该条提醒"))
                    }
                    do {
                        let args = isDryRun ? ["--dry-run", "tick"] : ["tick"]
                        let res = try await runner.run(arguments: args, timeoutSec: 60)
                        guard res.exitCode == 0 else {
                            throw CLIRunnerError.nonZeroExit(res.exitCode, res.stderr)
                        }
                        return .success(isDryRun ? "后台服务未运行，已执行队列预览" : "后台服务未运行，已触发积压提醒发送")
                    } catch {
                        return .failure(error)
                    }
                } catch {
                    return .failure(error)
                }
            }.value

            await MainActor.run {
                guard let self else { return }
                self.isFlushingQueue = false
                switch outcome {
                case .success(let msg):
                    self.statusBanner = msg
                    self.errorBanner = nil
                case .failure(let err):
                    self.errorBanner = "发送积压提醒失败：\(err.localizedDescription)"
                }
            }
            await self?.refreshAll()
        }
    }

    public func cancelPendingQueueItem(_ item: PendingQueueItem) {
        let itemId = item.id
        guard inFlightCancelQueueIds.insert(itemId).inserted else { return }
        let ipcSocket = config.global.ipcSocketPath
        let home = configStore.assistantHome

        Task { [weak self] in
            let outcome: Result<String, Error> = await Task.detached(priority: .userInitiated) {
                let client = IPCClient(socketPath: ipcSocket, assistantHome: home, timeoutSeconds: 5)
                do {
                    let resp = try client.send(cmd: "queue-cancel", args: ["id": .integer(itemId)])
                    guard resp.ok else {
                        let msg = resp.error ?? "不支持直接取消"
                        if msg.localizedCaseInsensitiveContains("unknown IPC command") {
                            return .failure(IPCError.invalidResponse("当前后台服务版本不支持单条取消，请前往飞书处理或等待静默窗口自动合并释放"))
                        }
                        return .failure(IPCError.invalidResponse(msg))
                    }
                    let cancelled = resp.data?.objectValue?["cancelled"]?.boolValue ?? false
                    if cancelled {
                        return .success("已取消队列项 #\(itemId)")
                    }
                    return .failure(IPCError.invalidResponse("队列项 #\(itemId) 不存在或已非待发送状态，未执行取消"))
                } catch let ipcErr as IPCError {
                    if case .connectFailed = ipcErr {
                        return .failure(IPCError.invalidResponse("后台服务未运行，无法取消队列项 #\(itemId)"))
                    }
                    return .failure(ipcErr)
                } catch {
                    return .failure(error)
                }
            }.value

            await MainActor.run {
                guard let self else { return }
                self.inFlightCancelQueueIds.remove(itemId)
                switch outcome {
                case .success(let msg):
                    self.statusBanner = msg
                    self.errorBanner = nil
                case .failure(let err):
                    self.errorBanner = err.localizedDescription
                }
            }
            await self?.refreshAll()
        }
    }

    // MARK: - WhatsApp Sessions & Audio Drop

    public func loadWhatsAppSessions() {
        guard !isLoadingWhatsAppSessions else { return }
        let dbPath = config.channels.whatsapp.dbPath
        guard !dbPath.isEmpty else {
            whatsappSessionError = "请先填写 WhatsApp 数据库文件路径"
            return
        }
        isLoadingWhatsAppSessions = true
        let cStore = configStore
        Task { [weak self] in
            let (response, mergedWaNames): (WhatsAppReadResponse, [String: String]) = await Task.detached(priority: .userInitiated) {
                let resp = WhatsAppReader.read(options: WhatsAppReadOptions(dbPath: dbPath, afterPk: 0, sessionsOnly: true))
                var mergedSubset: [String: String] = [:]
                if resp.ok && !resp.sessions.isEmpty {
                    var updates: [String: String] = [:]
                    for session in resp.sessions where WhatsAppReader.isGroupJid(session.jid) {
                        let cid = session.jid.trimmingCharacters(in: .whitespacesAndNewlines)
                        let cleanName = ConfigStore.sanitizeChatName(session.partnerName)
                        if !cid.isEmpty && !cleanName.isEmpty {
                            updates[cid] = cleanName
                        }
                    }
                    if !updates.isEmpty, let mergedAll = try? cStore.mergeChatNames(updates) {
                        for cid in updates.keys {
                            if let name = mergedAll[cid] {
                                mergedSubset[cid] = name
                            }
                        }
                    }
                }
                return (resp, mergedSubset)
            }.value

            await MainActor.run {
                guard let self else { return }
                self.isLoadingWhatsAppSessions = false
                if response.ok {
                    self.whatsappSessions = response.sessions
                    self.whatsappSessionError = nil
                    if !mergedWaNames.isEmpty {
                        let wasDirty = self.hasUnsavedEntitiesEdits
                        var persistedMap = self.persistedEntities.extraFields["chat_names"]?.objectValue ?? [:]
                        var currentMap = self.entities.extraFields["chat_names"]?.objectValue ?? [:]
                        for (cid, name) in mergedWaNames {
                            persistedMap[cid] = .string(name)
                            currentMap[cid] = .string(name)
                        }
                        self.persistedEntities.extraFields["chat_names"] = .object(persistedMap)
                        self.isApplyingLoadedEntities = true
                        self.entities.extraFields["chat_names"] = .object(currentMap)
                        self.isApplyingLoadedEntities = false
                        self.hasUnsavedEntitiesEdits = wasDirty && (self.entities != self.persistedEntities)
                    }
                } else {
                    self.whatsappSessions = []
                    self.whatsappSessionError = response.errorCode ?? "读取失败"
                }
            }
        }
    }

    public func handleAudioFileDrop(
        urls: [URL],
        autoTranscribe: Bool = false,
        onAutoTranscribeTriggered: (@MainActor () -> Void)? = nil
    ) {
        guard !urls.isEmpty else { return }
        let inboxDir = configStore.voiceInboxDirURL
        let allowed = Self.allowedAudioExtensions

        Task { [weak self] in
            let result: (copied: Int, skipped: Int, firstError: String?) = await Task.detached(priority: .userInitiated) {
                let fm = FileManager.default
                try? fm.createDirectory(at: inboxDir, withIntermediateDirectories: true)

                var copied = 0
                var skipped = 0
                var firstError: String?

                for srcURL in urls {
                    let ext = srcURL.pathExtension.lowercased()
                    guard allowed.contains(ext) else {
                        skipped += 1
                        continue
                    }
                    // Reject directories, symlinks, FIFOs, and special files before copying into voice_inbox/.
                    guard srcURL.isFileURL,
                          let resourceVals = try? srcURL.resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey]),
                          resourceVals.isRegularFile == true,
                          resourceVals.isSymbolicLink != true else {
                        skipped += 1
                        continue
                    }
                    var destURL = inboxDir.appendingPathComponent(srcURL.lastPathComponent)
                    if fm.fileExists(atPath: destURL.path) {
                        let stem = srcURL.deletingPathExtension().lastPathComponent
                        let stamp = Int(Date().timeIntervalSince1970)
                        let shortId = UUID().uuidString.prefix(6)
                        destURL = inboxDir.appendingPathComponent("\(stem)_\(stamp)_\(shortId).\(ext)")
                    }
                    let tmpURL = inboxDir.appendingPathComponent(".tmp.\(UUID().uuidString).\(ext)")
                    do {
                        try fm.copyItem(at: srcURL, to: tmpURL)
                        try fm.moveItem(at: tmpURL, to: destURL)
                        copied += 1
                    } catch {
                        try? fm.removeItem(at: tmpURL)
                        if firstError == nil {
                            firstError = error.localizedDescription
                        }
                    }
                }
                return (copied, skipped, firstError)
            }.value

            await MainActor.run {
                guard let self else { return }
                if let firstError = result.firstError {
                    self.errorBanner = "投递录音失败：\(firstError)"
                } else {
                    self.errorBanner = nil
                }
                if result.copied > 0 {
                    self.refreshPendingVoiceFiles()
                    if result.skipped > 0 {
                        self.statusBanner = "已投递 \(result.copied) 个录音文件到 voice_inbox/（跳过 \(result.skipped) 个不支持格式）"
                    } else {
                        self.statusBanner = "已投递 \(result.copied) 个录音文件到 voice_inbox/"
                    }
                    if autoTranscribe {
                        onAutoTranscribeTriggered?()
                        self.runTask(WorkbenchTaskID.pipelineVoice.rawValue)
                    }
                } else if result.firstError == nil {
                    self.statusBanner = "未检测到支持的音频格式 (.m4a/.mp3/.wav/.ogg/.opus/.flac/.aac)"
                }
            }
        }
    }

    // MARK: - Keychain & LLM Diagnostics (Off-MainActor)

    public func saveApiKey(_ rawKey: String) {
        guard !isMutatingConfigOrKeychain else { return }
        let validated: String
        do {
            validated = try KeychainStore.validateAPIKey(rawKey)
        } catch {
            errorBanner = error.localizedDescription
            return
        }
        let currentBaseUrl = config.llm.baseUrl
        guard let currentOrigin = KeychainStore.originKey(forBaseUrl: currentBaseUrl) else {
            errorBanner = "请先填写有效的接口地址后再存入 API Key"
            return
        }
        let persistedOrigin = KeychainStore.originKey(forBaseUrl: persistedConfig.llm.baseUrl)
        // F3: Only update the backend active slot when both origins are valid and identical.
        let updateActive = (persistedOrigin != nil && currentOrigin == persistedOrigin)
        let kc = keychainStore
        isMutatingConfigOrKeychain = true
        keychainMutationEpoch &+= 1
        let mutEpoch = keychainMutationEpoch

        Task { [weak self] in
            let outcome: Result<String, Error> = await Task.detached(priority: .userInitiated) {
                do {
                    try kc.saveAPIKey(validated, forBaseUrl: currentBaseUrl, updateActive: updateActive)
                    return .success(KeychainStore.maskSecret(validated))
                } catch {
                    return .failure(error)
                }
            }.value

            await MainActor.run {
                guard let self else { return }
                self.isMutatingConfigOrKeychain = false
                switch outcome {
                case .success(let masked):
                    if self.keychainMutationEpoch == mutEpoch && KeychainStore.originKey(forBaseUrl: self.config.llm.baseUrl) == currentOrigin {
                        self.maskedApiKey = masked
                    }
                    if self.llmApiKeyDraftOrigin == currentOrigin,
                       self.llmApiKeyDraft.trimmingCharacters(in: .whitespacesAndNewlines) == validated {
                        self.llmApiKeyDraft = ""
                        self.llmApiKeyDraftOrigin = nil
                    }
                    self.invalidateLlmProbeState()
                    self.statusBanner = updateActive
                        ? "API Key 已安全存入系统钥匙串"
                        : "已为该接口地址存入钥匙串（点击底部「保存配置」后正式切换生效）"
                    self.errorBanner = nil
                case .failure(let err):
                    self.errorBanner = err.localizedDescription
                }
            }
        }
    }

    public func clearApiKey() {
        guard !isMutatingConfigOrKeychain else { return }
        let currentBaseUrl = config.llm.baseUrl
        guard let currentOrigin = KeychainStore.originKey(forBaseUrl: currentBaseUrl) else {
            errorBanner = "接口地址无效，无法清除 API Key"
            return
        }
        let persistedOrigin = KeychainStore.originKey(forBaseUrl: persistedConfig.llm.baseUrl)
        // F3: Never delete active slot unless both origins are valid and equal.
        let deleteActive = (persistedOrigin != nil && currentOrigin == persistedOrigin)
        let kc = keychainStore
        isMutatingConfigOrKeychain = true
        keychainMutationEpoch &+= 1
        let mutEpoch = keychainMutationEpoch

        Task { [weak self] in
            let outcome: Result<String, Error> = await Task.detached(priority: .userInitiated) {
                do {
                    try kc.deleteAPIKey(forBaseUrl: currentBaseUrl, deleteActive: deleteActive)
                    return .success(kc.maskedDisplay(forBaseUrl: currentBaseUrl, preferActive: deleteActive))
                } catch {
                    return .failure(error)
                }
            }.value

            await MainActor.run {
                guard let self else { return }
                self.isMutatingConfigOrKeychain = false
                switch outcome {
                case .success(let masked):
                    if self.keychainMutationEpoch == mutEpoch && KeychainStore.originKey(forBaseUrl: self.config.llm.baseUrl) == currentOrigin {
                        self.maskedApiKey = masked
                    }
                    self.invalidateLlmProbeState()
                    self.statusBanner = deleteActive
                        ? "已从系统钥匙串清除当前 API Key"
                        : "已清除该接口地址缓存的 API Key"
                    self.errorBanner = nil
                case .failure(let err):
                    self.errorBanner = err.localizedDescription
                }
            }
        }
    }

    private func probeLlmEndpoint(epoch: UInt64, timeoutSec: TimeInterval = 10) async -> (Bool, String, [String], String?) {
        guard !isMutatingConfigOrKeychain else {
            return (false, "正在保存或切换配置，请稍后再试。", [], nil)
        }
        let baseUrl = config.llm.baseUrl
        guard let targetOrigin = KeychainStore.originKey(forBaseUrl: baseUrl) else {
            return (false, "接口地址无效，请检查格式（仅支持 http/https 且不含首尾空格或查询参数）", [], nil)
        }
        let host = URL(string: baseUrl.trimmingCharacters(in: .whitespacesAndNewlines))?.host?.lowercased() ?? ""
        let isLocalTarget = host == "localhost" || host == "127.0.0.1" || host == "::1" || host.hasSuffix(".local")
        if isOfflinePaused && !isLocalTarget {
            return (false, "当前无网络连接，请联网后再测试连通性。", [], nil)
        }
        let model = config.llm.defaultModel
        let allowLocal = config.llm.allowInsecureLocalTest
        // F2/F10: Use draft key ONLY when bound to `targetOrigin` and valid.
        let boundDraft = validatedPendingDraftForCurrentOrigin()
        if let boundDraft {
            do {
                _ = try KeychainStore.validateAPIKey(boundDraft)
            } catch {
                return (false, error.localizedDescription, [], nil)
            }
        }
        let persistedOrigin = KeychainStore.originKey(forBaseUrl: persistedConfig.llm.baseUrl)
        let preferActive = (persistedOrigin != nil && targetOrigin == persistedOrigin)
        let kc = keychainStore
        let runner = cliRunner
        let mutEpoch = keychainMutationEpoch

        // F5: Resolve key first, then re-verify epoch & mutation state on MainActor before sending network request.
        let keyResolution: Result<String?, Error> = await Task.detached(priority: .userInitiated) {
            if let boundDraft {
                return .success(boundDraft)
            }
            do {
                return .success(try kc.readAPIKey(forBaseUrl: baseUrl, preferActive: preferActive))
            } catch {
                return .failure(error)
            }
        }.value

        guard llmProbeEpoch == epoch && keychainMutationEpoch == mutEpoch && !isMutatingConfigOrKeychain else {
            return (false, "", [], nil)
        }
        let effectiveKey: String?
        switch keyResolution {
        case .success(let k): effectiveKey = k
        case .failure(let err): return (false, "读取钥匙串失败：\(err.localizedDescription)", [], nil)
        }

        return await Task.detached(priority: .userInitiated) {
            do {
                let res = try await ConfigStore.testLlmConnectivity(
                    baseUrl: baseUrl,
                    apiKey: effectiveKey,
                    allowInsecureLocalTest: allowLocal,
                    timeoutSec: timeoutSec,
                    model: model,
                    cliRunner: runner,
                    useExplicitApiKeyStdin: true
                )
                return ((200...299).contains(res.statusCode), res.message, res.models, res.modelsListError)
            } catch {
                return (false, "连接失败：\(error.localizedDescription)", [], nil)
            }
        }.value
    }

    public func testLlmConnectivity() async -> String {
        llmProbeEpoch &+= 1
        let epoch = llmProbeEpoch
        llmConnectivitySucceeded = nil
        llmConnectivityStatus = "测试中..."
        let (ok, message, models, listErr) = await probeLlmEndpoint(epoch: epoch, timeoutSec: 10)
        // F8: Discard stale probe results if baseUrl, draft key, or config changed mid-flight.
        guard llmProbeEpoch == epoch else { return llmConnectivityStatus }
        llmConnectivitySucceeded = ok
        if ok && !models.isEmpty {
            fetchedLlmModels = models
            llmModelsFetchMessage = "已获取 \(models.count) 个可用模型"
            llmConnectivityStatus = "\(message)（发现 \(models.count) 个模型）"
        } else {
            // F12: Clear stale models whenever probe fails OR returns empty/invalid list.
            fetchedLlmModels = []
            llmModelsFetchMessage = listErr ?? ""
            llmConnectivityStatus = message
        }
        return llmConnectivityStatus
    }

    public func fetchLlmModels() async {
        llmProbeEpoch &+= 1
        let epoch = llmProbeEpoch
        isFetchingLlmModels = true
        llmModelsFetchMessage = "获取中..."
        defer {
            if llmProbeEpoch == epoch {
                isFetchingLlmModels = false
            }
        }
        let (ok, message, models, listErr) = await probeLlmEndpoint(epoch: epoch, timeoutSec: 10)
        // F8/F11/F12: Discard stale results, never auto-fill `defaultModel`, and preserve truncation/format errors.
        guard llmProbeEpoch == epoch else { return }
        llmConnectivitySucceeded = ok
        if ok && !models.isEmpty {
            fetchedLlmModels = models
            llmModelsFetchMessage = "已获取 \(models.count) 个模型（点击左侧「选择」填入）"
        } else if ok {
            fetchedLlmModels = []
            llmModelsFetchMessage = listErr ?? "连接成功，但接口未返回模型列表（可直接手输）"
        } else {
            fetchedLlmModels = []
            llmModelsFetchMessage = message
        }
    }

    public func runRedactPreview(text: String) async -> Result<RedactTestResponse, Error> {
        let runner = cliRunner
        do {
            let resp = try await runner.redactTest(text: text)
            return .success(resp)
        } catch {
            return .failure(error)
        }
    }

    public func unlockInvoiceJob(jobId: Int64, resolution: String, approvalCode: String?) async -> Result<String, Error> {
        let runner = cliRunner
        do {
            let res = try await runner.invoiceUnlock(jobId: jobId, resolution: resolution, approvalCode: approvalCode)
            await refreshAll()
            return .success(res.stdout.isEmpty ? "解锁成功" : res.stdout)
        } catch {
            return .failure(error)
        }
    }

    public func snoozeItem(id: Int64, until: Date?, completion: ((Bool) -> Void)? = nil) {
        let isoValue: String
        if let until {
            let fmt = ISO8601DateFormatter()
            fmt.formatOptions = [.withInternetDateTime]
            fmt.timeZone = .current
            isoValue = fmt.string(from: until)
        } else {
            isoValue = ""
        }
        updateItem(id: id, status: nil, resolutionNote: nil, snoozedUntil: isoValue, allowUndo: false) { ok in
            completion?(ok)
        }
    }

    public func updatePersonaRuleText(id: Int64, ruleText: String, completion: ((Bool) -> Void)? = nil) {
        let trimmed = ruleText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            completion?(false)
            return
        }
        updatePersonaRule(id: id, status: nil, ruleText: trimmed) { ok in
            completion?(ok)
        }
    }

    public static func redactForClipboard(_ raw: String) -> String {
        RuntimeDisplayFormatter.redactForClipboard(raw)
    }

    public func copyRedactedDiagnostics(run: AssistantRun) {
        let summary = Self.redactForClipboard("""
        [Local AI Workbench Diagnostic]
        run_id: \(run.id)
        task_id: \(run.taskId)
        status: \(run.status) (exit=\(run.exitCode))
        started_at: \(run.startedAt)
        duration_ms: \(run.durationMs)
        coverage: \(run.coverageRange)
        counts: fetched=\(run.fetchedCount), inserted=\(run.insertedCount), skipped=\(run.skippedCount), redacted=\(run.redactedCount)
        llm: calls=\(run.llmCalls), est_tokens=\(run.estTokens)
        error_summary: \(run.errorSummary)
        """)
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(summary, forType: .string)
        statusBanner = "已复制已脱敏诊断摘要"
    }

    public func copyTextToClipboard(_ text: String, notice: String = "已复制到剪贴板") {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(text, forType: .string)
        statusBanner = notice
    }

    // MARK: - Launch at Login (SMAppService)

    public func refreshLaunchAtLoginStatus() {
        guard LocalNotifier.isBundledAppContext() else {
            launchAtLoginEnabled = false
            return
        }
        launchAtLoginEnabled = (SMAppService.mainApp.status == .enabled)
    }

    public func setLaunchAtLogin(_ enabled: Bool) {
        guard LocalNotifier.isBundledAppContext() else {
            statusBanner = "未打包为 .app 时不支持注册开机自启"
            launchAtLoginEnabled = false
            return
        }
        do {
            if enabled {
                try SMAppService.mainApp.register()
            } else {
                try SMAppService.mainApp.unregister()
            }
            refreshLaunchAtLoginStatus()
            statusBanner = enabled ? "已开启开机自启" : "已关闭开机自启"
        } catch {
            errorBanner = "SMAppService 设置失败：\(error.localizedDescription)"
            refreshLaunchAtLoginStatus()
        }
    }

    // MARK: - Private Helpers

    private nonisolated static func notifyDaemonReload(socketPath: String?, assistantHome: URL) -> DaemonReloadOutcome {
        let client = IPCClient(socketPath: socketPath, assistantHome: assistantHome, timeoutSeconds: 3)
        do {
            let resp = try client.send(cmd: "reload")
            if resp.ok {
                return .reloaded
            }
            return .failed(resp.error ?? "Daemon reload 返回失败")
        } catch let ipcErr as IPCError {
            if case .connectFailed = ipcErr {
                return .daemonOffline
            }
            return .failed(ipcErr.localizedDescription)
        } catch {
            return .failed(error.localizedDescription)
        }
    }

    private func applyLoadedConfig(_ loaded: MonitorConfig) {
        guard config != loaded || hasUnsavedConfigEdits else { return }
        let oldOrigin = KeychainStore.originKey(forBaseUrl: config.llm.baseUrl)
        let newOrigin = KeychainStore.originKey(forBaseUrl: loaded.llm.baseUrl)
        isApplyingLoadedConfig = true
        config = loaded
        isApplyingLoadedConfig = false
        hasUnsavedConfigEdits = false
        if oldOrigin != newOrigin {
            // F2/F8: Background reload changing origin must never carry an earlier origin's draft or probe results.
            if llmApiKeyDraftOrigin != newOrigin {
                llmApiKeyDraft = ""
                llmApiKeyDraftOrigin = nil
            }
            invalidateLlmProbeState()
            refreshMaskedApiKey(forBaseUrl: loaded.llm.baseUrl)
        }
    }

    private func applyLoadedEntities(_ loaded: EntitiesConfig) {
        guard entities != loaded || hasUnsavedEntitiesEdits else { return }
        isApplyingLoadedEntities = true
        entities = loaded
        isApplyingLoadedEntities = false
        hasUnsavedEntitiesEdits = false
    }

    private func reconcileRunningTasks() {
        let merged = daemonRunningTasks.union(localCliRunningTasks)
        let now = Date()
        for taskId in merged where runningTaskStartTimes[taskId] == nil {
            runningTaskStartTimes[taskId] = now
        }
        for existing in Array(runningTaskStartTimes.keys) where !merged.contains(existing) {
            runningTaskStartTimes.removeValue(forKey: existing)
        }
        runningTasks = merged
    }

    private func appendListDiff(_ label: String, old: [String], new: [String], into lines: inout [String]) {
        guard old != new else { return }
        let oldSet = Set(old)
        let newSet = Set(new)
        let added = newSet.subtracting(oldSet).count
        let removed = oldSet.subtracting(newSet).count
        var parts: [String] = []
        if added > 0 { parts.append("+\(added)") }
        if removed > 0 { parts.append("-\(removed)") }
        if parts.isEmpty {
            lines.append("\(label): 顺序变更")
        } else {
            lines.append("\(label): \(parts.joined(separator: " / "))")
        }
    }

    private static func ipcCommandLabel(_ cmd: String) -> String {
        switch cmd {
        case "lark-event-restart": return "重启飞书事件监听"
        case "kill": return "中止任务"
        case "run": return "立即执行任务"
        case "pause": return "全局暂停"
        case "resume": return "恢复运行"
        case "flush-queue": return "发送积压提醒"
        case "reload": return "重载配置"
        default: return cmd
        }
    }

    private func sendIPCAsync(cmd: String, args: [String: JSONValue] = [:]) {
        let sock = config.global.ipcSocketPath
        let home = configStore.assistantHome
        let actionLabel = Self.ipcCommandLabel(cmd)
        Task { [weak self] in
            do {
                let response = try await Task.detached(priority: .userInitiated) {
                    let client = IPCClient(socketPath: sock, assistantHome: home, timeoutSeconds: 5)
                    return try client.send(cmd: cmd, args: args)
                }.value

                await MainActor.run {
                    guard let self else { return }
                    if response.ok {
                        if cmd == "lark-event-restart",
                           case .object(let dict) = response.data,
                           case .bool(false) = dict["restarted"] {
                            if case .bool(true) = dict["dry_run"] {
                                self.statusBanner = "当前处于演练模式，未实际重启飞书事件监听"
                                self.errorBanner = nil
                            } else {
                                self.errorBanner = "重启飞书事件监听失败（后台未完成重启）"
                            }
                        } else if cmd == "kill" {
                            // daemon.rs returns {"killed": "<task_id>"} on kill and {"killed": false} when not running.
                            var killed = false
                            if case .object(let dict) = response.data {
                                if let b = dict["killed"]?.boolValue {
                                    killed = b
                                } else if let s = dict["killed"]?.stringValue, !s.isEmpty {
                                    killed = true
                                }
                            }
                            if killed {
                                self.statusBanner = "已执行：\(actionLabel)"
                                self.errorBanner = nil
                            } else {
                                self.errorBanner = "中止任务失败：目标任务当前未在后台运行"
                            }
                        } else {
                            self.statusBanner = "已执行：\(actionLabel)"
                            self.errorBanner = nil
                        }
                    } else {
                        self.errorBanner = response.error ?? "执行「\(actionLabel)」失败"
                    }
                }
            } catch {
                await MainActor.run {
                    let msg = error.localizedDescription
                    if msg.contains("errno 2") || msg.contains("errno 61") || msg.localizedCaseInsensitiveContains("no such file") || msg.localizedCaseInsensitiveContains("connection refused") {
                        self?.errorBanner = "后台常驻服务尚未启动，暂时无法执行「\(actionLabel)」。确认加载后台服务后即可使用。"
                    } else {
                        self?.errorBanner = "无法连接后台服务（\(actionLabel)）：\(msg)"
                    }
                }
            }
            await self?.refreshAll()
        }
    }

    /// Watches `$ASSISTANT_HOME/run/local_notifications/` when running as bundled `AI助理.app`
    /// so Rust-written fallback notification spool files appear immediately with the Squirrel AppIcon.
    private func startNotificationSpoolWatcherIfBundled() {
        guard LocalNotifier.isBundledAppContext(), spoolWatcher == nil else { return }
        let spoolDir = LocalNotifier.spoolDirectoryURL(assistantHome: configStore.assistantHome)
        let fm = FileManager.default
        if !fm.fileExists(atPath: spoolDir.path) {
            try? fm.createDirectory(
                at: spoolDir,
                withIntermediateDirectories: true,
                attributes: [.posixPermissions: 0o700]
            )
        }
        let fd = Darwin.open(spoolDir.path, O_EVTONLY)
        guard fd >= 0 else { return }

        let source = DispatchSource.makeFileSystemObjectSource(
            fileDescriptor: fd,
            eventMask: [.write, .rename, .extend, .link, .delete, .revoke],
            queue: DispatchQueue.global(qos: .utility)
        )
        source.setEventHandler { [weak self, weak source] in
            let flags = source?.data ?? []
            Task { @MainActor [weak self] in
                guard let self else { return }
                if flags.contains(.delete) || flags.contains(.revoke) {
                    if let watcher = self.spoolWatcher {
                        watcher.setEventHandler(handler: nil)
                        watcher.cancel()
                    }
                    self.spoolWatcher = nil
                }
                await self.drainLocalNotificationSpool()
            }
        }
        source.setCancelHandler {
            Darwin.close(fd)
        }
        spoolWatcher = source
        source.resume()
    }

    public func drainLocalNotificationSpool() async {
        guard LocalNotifier.isBundledAppContext() else { return }
        if spoolWatcher == nil {
            startNotificationSpoolWatcherIfBundled()
        }
        if isDrainingNotificationSpool {
            spoolDrainRequestedWhileBusy = true
            return
        }
        isDrainingNotificationSpool = true
        defer { isDrainingNotificationSpool = false }

        let home = configStore.assistantHome
        while true {
            spoolDrainRequestedWhileBusy = false
            let items: [LocalNotificationSpoolItem] = await Task.detached(priority: .utility) {
                LocalNotifier.consumeSpoolItems(assistantHome: home)
            }.value
            for item in items {
                let localizedTitle = item.title == "Local AI Workbench Watchdog Alert"
                    ? "AI助理 后台自检告警"
                    : item.title
                let localizedBody = RuntimeDisplayFormatter.humanizeError(item.body, chatNames: chatNameLookup)
                _ = await LocalNotifier.send(
                    title: localizedTitle,
                    body: localizedBody,
                    identifier: item.id,
                    userInfo: ["tab": ConsoleTab.logs.rawValue],
                    allowAppleScriptFallback: false
                )
            }
            if !spoolDrainRequestedWhileBusy {
                break
            }
        }
    }

    private func evaluateFallbackNotifications() async {
        var alertsToSend: [(title: String, body: String, identifier: String, tab: String)] = []

        for task in WorkbenchTaskID.allCases {
            let fails = sourceConsecutiveFails(task.rawValue)
            let key = "fail:\(task.rawValue)"
            if fails >= 2 {
                if !notifiedIncidents.contains(key) {
                    notifiedIncidents.insert(key)
                    alertsToSend.append((
                        title: "任务连续失败告警",
                        body: "\(task.shortName)已连续失败 \(fails) 次，请打开工作台查看执行记录。",
                        identifier: key,
                        tab: ConsoleTab.logs.rawValue
                    ))
                }
            } else {
                notifiedIncidents.remove(key)
            }
        }

        if !health.checks.dbIntegrityOk {
            let key = "db_integrity"
            if !notifiedIncidents.contains(key) {
                notifiedIncidents.insert(key)
                alertsToSend.append((
                    title: "数据库完整性异常",
                    body: "assistant.db 完整性校验未通过，请打开工作台排查。",
                    identifier: key,
                    tab: ConsoleTab.engine.rawValue
                ))
            }
        } else {
            notifiedIncidents.remove("db_integrity")
        }

        guard !alertsToSend.isEmpty, LocalNotifier.isBundledAppContext() else { return }
        await Task.detached(priority: .utility) {
            for alert in alertsToSend {
                _ = await LocalNotifier.send(
                    title: alert.title,
                    body: alert.body,
                    identifier: alert.identifier,
                    userInfo: ["tab": alert.tab],
                    allowAppleScriptFallback: false
                )
            }
        }.value
    }
}
