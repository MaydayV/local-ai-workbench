import SwiftUI
import WorkbenchBridge

public struct EngineHealthView: View {
    @ObservedObject var vm: WorkbenchViewModel
    let showHeader: Bool

    @State private var apiKeyDraft: String = ""
    @State private var connectivityStatus: String = ""
    @State private var isTestingConnectivity: Bool = false
    @State private var redactSampleInput: String = "联系示例客户（13800138000），税号 91310000123456789A，对公账户 6222021234567890123，验证码 482910"
    @State private var redactPreviewOutput: String = ""
    @State private var showClearApiKeyConfirm: Bool = false
    @State private var redactCountsSummary: String = ""
    @State private var selectedSnapshot: String = ""
    @State private var showRollbackConfirm: Bool = false
    @State private var showCleanupConfirm: Bool = false
    @State private var showReloginGuide: Bool = false
    @State private var showTaskModelOverrides: Bool = false
    @State private var showRedactionTester: Bool = false
    @State private var showDaemonTechDetails: Bool = false

    public init(vm: WorkbenchViewModel, showHeader: Bool = true) {
        self.vm = vm
        self.showHeader = showHeader
    }

    public var body: some View {
        VStack(spacing: 0) {
            if showHeader {
                HStack {
                    Picker("AI 与诊断", selection: $vm.selectedEngineSubTab) {
                        ForEach(WorkbenchViewModel.EngineSubTab.allCases) { tab in
                            Text(tab.rawValue).tag(tab)
                        }
                    }
                    .pickerStyle(.segmented)
                    .labelsHidden()
                    .fixedSize()
                    Spacer()
                }
                .padding(.horizontal, 18)
                .padding(.top, 12)
                .padding(.bottom, 8)

                Divider()
            }

            Form {
                switch vm.selectedEngineSubTab {
                case .model:
                    llmEngineSections
                case .diagnostics:
                    healthLightsAndDaemonSection
                    maintenanceAndRollbackSection
                    redactionPreviewSection
                }
            }
            .formStyle(.grouped)
            .id(vm.selectedEngineSubTab)
        }
        .confirmationDialog(
            "确认还原所选配置备份？",
            isPresented: $showRollbackConfirm,
            titleVisibility: .visible
        ) {
            Button("确认还原到 \(selectedSnapshot)", role: .destructive) {
                if !selectedSnapshot.isEmpty {
                    vm.rollbackSnapshot(selectedSnapshot)
                }
            }
            Button("取消", role: .cancel) {}
        } message: {
            Text("将恢复所选历史配置备份（后台服务未运行时也支持安全还原），并放弃当前未保存的修改。")
        }
        .confirmationDialog(
            "确认清理过期日志与旧备份？",
            isPresented: $showCleanupConfirm,
            titleVisibility: .visible
        ) {
            Button("清理 14 天前旧日志与备份（保留最新备份）", role: .destructive) {
                vm.cleanupOldLogsAndBackups(retentionDays: 14)
            }
            Button("取消", role: .cancel) {}
        } message: {
            Text("仅清理数据目录下超过 14 天的常规日志与旧备份文件，始终保留最新 3 份数据库备份。")
        }
        .sheet(isPresented: $showReloginGuide) {
            CLIReloginGuideSheet(vm: vm)
        }
    }

    // MARK: - 1. AI Model, Quota, Output Length & Reading Scope

    @ViewBuilder
    private var llmEngineSections: some View {
        Section("模型连接") {
            LabeledContent("接口地址") {
                TextField("", text: $vm.config.llm.baseUrl, prompt: Text("https://api.example.com/v1"))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .multilineTextAlignment(.leading)
                    .frame(minWidth: 260, maxWidth: 420)
                    .accessibilityLabel("接口地址")
            }

            LabeledContent("常用预设") {
                HStack(spacing: 8) {
                    Button("DeepSeek") {
                        vm.config.llm.baseUrl = "https://api.deepseek.com/v1"
                        vm.config.llm.defaultModel = "deepseek-reasoner"
                        vm.config.llm.allowInsecureLocalTest = false
                    }
                    Button("OpenAI") {
                        vm.config.llm.baseUrl = "https://api.openai.com/v1"
                        vm.config.llm.defaultModel = "gpt-4o-mini"
                        vm.config.llm.allowInsecureLocalTest = false
                    }
                    Button("本机 Ollama") {
                        vm.config.llm.baseUrl = "http://127.0.0.1:11434/v1"
                        vm.config.llm.defaultModel = "qwen2.5:14b"
                        vm.config.llm.allowInsecureLocalTest = true
                    }
                }
            }

            Toggle("允许本机模型网关 (127.0.0.1)", isOn: $vm.config.llm.allowInsecureLocalTest)

            LabeledContent("默认模型") {
                TextField("", text: $vm.config.llm.defaultModel, prompt: Text("输入默认模型名称"))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .multilineTextAlignment(.leading)
                    .frame(minWidth: 260, maxWidth: 420)
                    .accessibilityLabel("默认模型")
            }
        }

        Section("调用额度限制") {
            LabeledContent("额度状态") {
                llmQuotaBadge
            }

            LabeledContent("每日调用上限") {
                NumericSettingField(
                    label: "",
                    value: NumericSettingField.bind($vm.config.llm.dailyCallCap),
                    range: 10...50_000,
                    unit: "次/天",
                    width: 82,
                    helpText: "每日调用上限（范围 10–50000 次/天）"
                )
            }

            LabeledContent("今日已用") {
                HStack(spacing: 8) {
                    Text("\(vm.dailyLlmCalls) / \(vm.config.llm.dailyCallCap)")
                        .font(.body.monospacedDigit())
                        .foregroundStyle(.secondary)
                    ProgressView(
                        value: Double(min(vm.dailyLlmCalls, Int(max(1, vm.config.llm.dailyCallCap)))),
                        total: Double(max(1, vm.config.llm.dailyCallCap))
                    )
                    .frame(width: 120)
                }
            }

            LabeledContent("每月调用上限") {
                NumericSettingField(
                    label: "",
                    value: NumericSettingField.bind($vm.config.llm.monthlyCallCap),
                    range: 100...1_000_000,
                    unit: "次/月",
                    width: 92,
                    helpText: "每月调用上限（范围 100–1000000 次/月）"
                )
            }

            LabeledContent("本月已用") {
                HStack(spacing: 8) {
                    Text("\(vm.monthlyLlmCalls) / \(vm.config.llm.monthlyCallCap)")
                        .font(.body.monospacedDigit())
                        .foregroundStyle(.secondary)
                    ProgressView(
                        value: Double(min(vm.monthlyLlmCalls, Int(max(1, vm.config.llm.monthlyCallCap)))),
                        total: Double(max(1, vm.config.llm.monthlyCallCap))
                    )
                    .frame(width: 120)
                }
            }
        }

        Section {
            LabeledContent("单次请求超时") {
                NumericSettingField(
                    label: "",
                    value: NumericSettingField.bind($vm.config.llm.timeoutSec),
                    range: 5...600,
                    unit: "秒",
                    width: 72,
                    helpText: "单次请求最长等待秒数（默认 180 秒，大窗口或思考模型建议 ≥ 180 秒）"
                )
            }

            Toggle(
                "AI 最大回复长度自动使用模型上限",
                isOn: Binding(
                    get: { vm.config.llm.maxOutputTokens == 0 },
                    set: { isAuto in
                        vm.config.llm.maxOutputTokens = isAuto ? 0 : 65_536
                    }
                )
            )

            if vm.config.llm.maxOutputTokens > 0 {
                LabeledContent("最大回复长度") {
                    NumericSettingField(
                        label: "",
                        value: NumericSettingField.bind($vm.config.llm.maxOutputTokens),
                        range: 256...131_072,
                        unit: "Token",
                        width: 86,
                        helpText: "范围 256–131072 Token（默认 65536）"
                    )
                }
            }
        } header: {
            Text("回复长度与超时")
        } footer: {
            Text("DeepSeek 等思考模型的推理过程会占用回复长度，推荐填写 65536 或开启“自动使用模型上限”。")
        }

        Section {
            LabeledContent("单群最大阅读量") {
                HStack(spacing: 8) {
                    Text(String(format: "≈ %.1f 万汉字", Double(vm.config.llm.triagePromptMaxBytes) / 30_000.0))
                        .font(.caption.monospacedDigit())
                        .foregroundStyle(.secondary)
                    NumericSettingField(
                        label: "",
                        value: Binding<Int>(
                            get: { max(2, Int((Double(vm.config.llm.triagePromptMaxBytes) / 1000.0).rounded())) },
                            set: { kb in
                                let clampedKb = min(max(kb, 2), 4_000)
                                vm.config.llm.triagePromptMaxBytes = max(2_048, min(4_000_000, clampedKb * 1000))
                            }
                        ),
                        range: 2...4_000,
                        unit: "KB",
                        width: 76,
                        helpText: "单群最大阅读量（范围 2–4000 KB）"
                    )
                }
            }

            LabeledContent("参考历史消息") {
                NumericSettingField(
                    label: "",
                    value: $vm.config.llm.triageHistLimitPerChat,
                    range: 1...500,
                    unit: "条/群",
                    width: 68,
                    helpText: "参考历史消息（范围 1–500 条/群）"
                )
            }

            LabeledContent("单批新消息上限") {
                NumericSettingField(
                    label: "",
                    value: $vm.config.llm.triageNewEventsPerGroup,
                    range: 1...500,
                    unit: "条/群",
                    width: 68,
                    helpText: "单批新消息上限（范围 1–500 条/群）"
                )
            }

            LabeledContent("单次响应体积上限") {
                NumericSettingField(
                    label: "",
                    value: Binding<Int>(
                        get: { max(1, vm.config.llm.maxResponseBytes / 1_048_576) },
                        set: { mb in
                            let clampedMb = min(max(mb, 1), 32)
                            vm.config.llm.maxResponseBytes = clampedMb * 1_048_576
                        }
                    ),
                    range: 1...32,
                    unit: "MB",
                    width: 64,
                    helpText: "单次响应体积上限（范围 1–32 MB）"
                )
            }
        } header: {
            Text("每次分析阅读范围")
        } footer: {
            Text("单次分析一个群时最多读取的文字量与消息条数；数值越大上下文越全，但耗时也会略有增加。")
        }

        Section("访问密钥与连通性") {
            LabeledContent("当前状态") {
                if vm.maskedApiKey == "未配置" && vm.isKeylessLoopbackLlm {
                    Text("本机直连（免密钥）")
                        .font(.caption.weight(.semibold))
                        .padding(.horizontal, 8)
                        .padding(.vertical, 3)
                        .background(Color.green.opacity(0.14))
                        .foregroundStyle(.green)
                        .clipShape(Capsule())
                } else {
                    Text(vm.maskedApiKey)
                        .font(.system(.body, design: .monospaced))
                        .foregroundStyle(.secondary)
                }
            }

            LabeledContent("访问密钥") {
                HStack(spacing: 8) {
                    SecureField(
                        "",
                        text: $apiKeyDraft,
                        prompt: Text(vm.isKeylessLoopbackLlm ? "本机网关无需密钥（如需鉴权可在此存入）" : "输入新的接口密钥（加密保存于系统钥匙串）")
                    )
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .multilineTextAlignment(.leading)
                    .accessibilityLabel("访问密钥")
                    Button("存入钥匙串") {
                        vm.saveApiKey(apiKeyDraft)
                        apiKeyDraft = ""
                    }
                    .fixedSize()
                    .disabled(apiKeyDraft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    Button("清除") {
                        showClearApiKeyConfirm = true
                    }
                    .fixedSize()
                    .disabled(vm.maskedApiKey == "未配置")
                    .confirmationDialog(
                        "确定清除已保存的访问密钥？",
                        isPresented: $showClearApiKeyConfirm,
                        titleVisibility: .visible
                    ) {
                        Button("清除密钥", role: .destructive) {
                            vm.clearApiKey()
                        }
                        Button("取消", role: .cancel) {}
                    } message: {
                        Text("将从系统钥匙串删除当前大模型接口密钥，非本机免密网关将无法调用模型。")
                    }
                }
            }

            LabeledContent("连通性测试") {
                HStack(spacing: 8) {
                    if !connectivityStatus.isEmpty {
                        HStack(spacing: 5) {
                            if isTestingConnectivity {
                                ProgressView()
                                    .controlSize(.mini)
                            } else if let ok = vm.llmConnectivitySucceeded {
                                Image(systemName: ok ? "checkmark.circle.fill" : "xmark.circle.fill")
                                    .foregroundStyle(ok ? .green : .red)
                            }
                            Text(connectivityStatus)
                                .font(.caption)
                                .foregroundStyle(vm.llmConnectivitySucceeded == false ? .red : .secondary)
                        }
                    }
                    Button("连通性测试") {
                        Task {
                            isTestingConnectivity = true
                            connectivityStatus = "测试中..."
                            connectivityStatus = await vm.testLlmConnectivity()
                            isTestingConnectivity = false
                        }
                    }
                    .disabled(isTestingConnectivity)
                }
            }
        }

        Section("高级") {
            DisclosureGroup("按功能单独指定模型（默认共用上方模型）", isExpanded: $showTaskModelOverrides) {
                VStack(spacing: 8) {
                    ForEach(WorkbenchTaskID.allCases) { task in
                        LabeledContent(task.shortName) {
                            TextField(
                                "",
                                text: Binding(
                                    get: { vm.config.llm.taskModels[task.rawValue] ?? "" },
                                    set: { val in
                                        if val.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                                            vm.config.llm.taskModels.removeValue(forKey: task.rawValue)
                                        } else {
                                            vm.config.llm.taskModels[task.rawValue] = val
                                        }
                                    }
                                ),
                                prompt: Text("默认使用 \(vm.config.llm.defaultModel)")
                            )
                            .labelsHidden()
                            .textFieldStyle(.roundedBorder)
                            .multilineTextAlignment(.leading)
                            .frame(minWidth: 260, maxWidth: 420)
                            .accessibilityLabel("\(task.shortName) 模型")
                        }
                    }
                }
                .padding(.top, 6)
            }
        }
    }

    @ViewBuilder
    private var llmQuotaBadge: some View {
        let dailyCap = max(1, Int(vm.config.llm.dailyCallCap))
        let monthlyCap = max(1, Int(vm.config.llm.monthlyCallCap))
        let dailyRatio = Double(vm.dailyLlmCalls) / Double(dailyCap)
        let monthlyRatio = Double(vm.monthlyLlmCalls) / Double(monthlyCap)

        if vm.isLlmCircuitBreakerTripped {
            Label("已达上限暂停", systemImage: "bolt.slash.fill")
                .font(.caption.bold())
                .padding(.horizontal, 8)
                .padding(.vertical, 3)
                .background(Color.red.opacity(0.15))
                .foregroundStyle(.red)
                .clipShape(Capsule())
        } else if dailyRatio >= 0.8 || monthlyRatio >= 0.8 {
            Label("接近上限 (≥80%)", systemImage: "exclamationmark.triangle.fill")
                .font(.caption.bold())
                .padding(.horizontal, 8)
                .padding(.vertical, 3)
                .background(Color.orange.opacity(0.15))
                .foregroundStyle(.orange)
                .clipShape(Capsule())
        } else {
            Label("额度正常", systemImage: "checkmark.shield.fill")
                .font(.caption.bold())
                .padding(.horizontal, 8)
                .padding(.vertical, 3)
                .background(Color.green.opacity(0.15))
                .foregroundStyle(.green)
                .clipShape(Capsule())
        }
    }

    // MARK: - 2. Collapsible Redaction Tester

    private var redactionPreviewSection: some View {
        Section("隐私打码测试") {
            DisclosureGroup("本地自动打码效果测试（手机号/税号/银行账户/验证码）", isExpanded: $showRedactionTester) {
                VStack(alignment: .leading, spacing: 8) {
                    HStack(spacing: 8) {
                        TextField("", text: $redactSampleInput, prompt: Text("输入示例文本验证本地自动打码效果"))
                            .labelsHidden()
                            .textFieldStyle(.roundedBorder)
                            .multilineTextAlignment(.leading)
                            .accessibilityLabel("示例文本")
                        Button("测试打码") {
                            Task {
                                let res = await vm.runRedactPreview(text: redactSampleInput)
                                switch res {
                                case .success(let payload):
                                    redactPreviewOutput = payload.redacted
                                    redactCountsSummary = "总替换 \(payload.totalReplacements) 处（手机号 \(payload.counts.phone)、税号 \(payload.counts.taxId)、银行卡 \(payload.counts.bankAcct)、验证码 \(payload.counts.otp)、证件号 \(payload.counts.idCard)、地址 \(payload.counts.address)）"
                                case .failure(let err):
                                    redactPreviewOutput = "调用失败: \(err.localizedDescription)"
                                    redactCountsSummary = ""
                                }
                            }
                        }
                    }
                    if !redactPreviewOutput.isEmpty {
                        Text("打码结果：\(redactPreviewOutput)")
                            .font(.system(.caption, design: .monospaced))
                            .textSelection(.enabled)
                        if !redactCountsSummary.isEmpty {
                            Text(redactCountsSummary)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                    }
                }
                .padding(.top, 8)
            }
        }
    }

    // MARK: - 3. System Permissions & Connection Self-Check

    private var healthLightsAndDaemonSection: some View {
        Section {
            LazyVGrid(columns: [GridItem(.adaptive(minimum: 185), spacing: 12)], alignment: .leading, spacing: 10) {
                clickableHealthLight("WhatsApp 磁盘权限", ok: vm.health.checks.tccWhatsappOk) {
                    vm.openFullDiskAccessSettings()
                }
                clickableHealthLight("微信本地连接", ok: vm.health.checks.wechatMcpOk) {
                    vm.selectedSettingsPane = .scope
                }
                clickableHealthLight("飞书工具授权", ok: vm.health.checks.larkCliOk) {
                    showReloginGuide = true
                }
                clickableHealthLight("GitHub 工具授权", ok: vm.health.checks.ghOk) {
                    showReloginGuide = true
                }
                clickableHealthLight("语音识别模型", ok: vm.health.checks.whisperModelOk) {
                    vm.selectedSettingsPane = .voice
                }
                clickableHealthLight("本地数据库完整", ok: vm.health.checks.dbIntegrityOk) {
                    showDaemonTechDetails = true
                }
                diskLight(freeGb: vm.health.checks.diskFreeGb)
                feishuEventLight
            }
            .padding(.vertical, 4)

            HStack(spacing: 8) {
                Button("重启飞书连接") {
                    vm.restartLarkEvent()
                }
                .disabled(!vm.isDaemonAlive)
                .help(vm.isDaemonAlive ? "通知后台服务重连飞书事件监听" : "后台服务未启动，启动后可用")

                Button("清理旧日志与备份") {
                    showCleanupConfirm = true
                }
                .disabled(vm.isCleaningUp)

                Button("授权指引") {
                    showReloginGuide = true
                }

                Button("打开磁盘权限") {
                    vm.openFullDiskAccessSettings()
                }

                Spacer()
            }

            DisclosureGroup("查看后台技术详情", isExpanded: $showDaemonTechDetails) {
                LazyVGrid(
                    columns: [GridItem(.adaptive(minimum: 160), spacing: 12)],
                    alignment: .leading,
                    spacing: 6
                ) {
                    Text("后台进程号：\(vm.health.daemon.pid.flatMap { $0 > 0 ? String($0) : nil } ?? "—")")
                    Text(String(format: "内存占用：%.1f MB", vm.health.daemon.rssMb))
                        .foregroundStyle(vm.health.daemon.rssMb > 512.0 ? .orange : .primary)
                    Text("打开文件数：\(vm.health.daemon.fdCount)")
                        .foregroundStyle(vm.health.daemon.fdCount > 512 ? .orange : .primary)
                    Text("事件进程号：\(vm.health.daemon.larkEventPid.flatMap { $0 > 0 ? String($0) : nil } ?? "—")")
                    Text("在线时长：\(vm.health.daemon.larkEventUptimeSec) 秒")
                    Text("上次重连：\(vm.health.daemon.lastReconnectAt.isEmpty ? "—" : WorkspaceTheme.humanRelativeTime(vm.health.daemon.lastReconnectAt))")
                }
                .font(.caption.monospacedDigit())
                .foregroundStyle(.secondary)
                .padding(.top, 6)
            }
        } header: {
            Text("系统权限与连接自检")
        } footer: {
            if !vm.health.updatedAt.isEmpty {
                Text("最近巡检：\(WorkspaceTheme.humanRelativeTime(vm.health.updatedAt))")
            }
        }
    }

    // MARK: - 4. Config Backup & Restore (No Duplicate Launch-at-Login Toggle)

    private var maintenanceAndRollbackSection: some View {
        Section {
            Picker("历史配置备份", selection: $selectedSnapshot) {
                Text("选择历史备份…").tag("")
                ForEach(vm.snapshots) { snap in
                    Text(formatSnapshotLabel(snap)).tag(snap.filename)
                }
            }

            HStack {
                Spacer()
                Button("还原选中备份") {
                    if !selectedSnapshot.isEmpty {
                        showRollbackConfirm = true
                    }
                }
                .disabled(selectedSnapshot.isEmpty)
            }
        } header: {
            Text("配置备份与还原")
        } footer: {
            Text(
                vm.snapshots.isEmpty
                    ? "尚无历史配置备份（每次保存或重载配置时会自动留存备份，最多保留 10 份）。"
                    : "每次保存或重载配置时会自动留存备份（最多保留 10 份），支持随时一键还原。"
            )
        }
    }

    // MARK: - Helpers

    @ViewBuilder
    private var feishuEventLight: some View {
        let subs = vm.health.daemon.larkEventSubscribers
        let total = subs.isEmpty ? 3 : subs.count
        let connected = subs.values.filter { $0 }.count
        if !vm.isDaemonAlive {
            HStack(spacing: 6) {
                HealthStatusIndicator(state: .idle)
                Text("飞书实时监听（后台未启）")
                    .font(.body)
                    .foregroundStyle(.secondary)
            }
        } else if vm.health.daemon.larkEventConnected {
            HStack(spacing: 6) {
                HealthStatusIndicator(state: .ok)
                Text("飞书实时监听（\(total)/\(total)）")
                    .font(.body)
            }
        } else if connected > 0 {
            let approvalPending = subs["approval_status"] == false
            HStack(spacing: 6) {
                HealthStatusIndicator(state: .warn)
                Text(approvalPending ? "飞书实时监听（\(connected)/\(total)，审批待授权）" : "飞书实时监听（\(connected)/\(total)）")
                    .font(.body)
            }
        } else {
            healthLight("飞书实时监听", ok: false)
        }
    }

    @ViewBuilder
    private func clickableHealthLight(_ title: String, ok: Bool, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            HStack(spacing: 6) {
                HealthStatusIndicator(state: ok ? .ok : .error)
                Text(title)
                    .font(.body)
                    .foregroundStyle(.primary)
            }
        }
        .buttonStyle(.plain)
        .help(ok ? "\(title)正常，点击可查看相关设置" : "\(title)异常，点击前往排查")
    }

    @ViewBuilder
    private func healthLight(_ title: String, ok: Bool) -> some View {
        HStack(spacing: 6) {
            HealthStatusIndicator(state: ok ? .ok : .error)
            Text(title)
                .font(.body)
        }
    }

    private func diskLight(freeGb: Double) -> some View {
        let state: HealthLightState
        if freeGb <= 0 {
            state = .idle
        } else if freeGb < 2.0 {
            state = .error
        } else if freeGb < 10.0 {
            state = .warn
        } else {
            state = .ok
        }
        return HStack(spacing: 6) {
            HealthStatusIndicator(state: state)
            Text("磁盘剩余 \(freeGb > 0 ? String(format: "%.1f GB", freeGb) : "待巡检")")
                .font(.body.monospacedDigit())
        }
    }
}

private struct CLIReloginGuideSheet: View {
    @ObservedObject var vm: WorkbenchViewModel
    @Environment(\.dismiss) private var dismiss

    private let steps: [(title: String, cmd: String, desc: String)] = [
        (
            "1. 飞书命令行重新授权",
            "lark-cli auth login",
            "在终端重新完成飞书用户与机器人授权后，点击工作台「刷新」确认飞书自检灯变绿。"
        ),
        (
            "2. GitHub 命令行重新授权",
            "gh auth login",
            "按提示完成 GitHub 登录，用于研发动态与代码仓库巡检。"
        ),
        (
            "3. 验证 WhatsApp 完全磁盘访问权限",
            "workbench-helper whatsapp-read --db \"$HOME/Library/Group Containers/group.net.whatsapp.WhatsApp.shared/ChatStorage.sqlite\" --after-pk 0 --sessions-only",
            "若提示权限拒绝，请点击「打开完全磁盘访问权限」并勾选本应用与内置辅助程序。"
        )
    ]

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack {
                Text("命令行重新授权与权限排查指引")
                    .font(.title3.bold())
                Spacer()
                Button("打开完全磁盘访问权限") {
                    vm.openFullDiskAccessSettings()
                }
                Button("关闭") { dismiss() }
            }

            Text("出于安全合规原则，本应用不会读取 ~/.lark-cli/ 或 ~/.mcp-auth/ 凭证文件；如遇授权过期，请在终端执行对应命令：")
                .font(.caption)
                .foregroundStyle(.secondary)

            ForEach(steps, id: \.title) { step in
                VStack(alignment: .leading, spacing: 6) {
                    Text(step.title)
                        .font(.subheadline.bold())
                    HStack {
                        Text(step.cmd)
                            .font(.system(.caption, design: .monospaced))
                            .textSelection(.enabled)
                            .padding(8)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .background(Color.secondary.opacity(0.10))
                            .clipShape(RoundedRectangle(cornerRadius: 6))
                        Button("复制") {
                            vm.copyTextToClipboard(step.cmd, notice: "已复制命令：\(step.title)")
                        }
                    }
                    Text(step.desc)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
            }
        }
        .padding(18)
        .frame(width: 660)
    }
}
