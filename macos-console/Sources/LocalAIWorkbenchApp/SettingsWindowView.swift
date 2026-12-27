import SwiftUI
import WorkbenchBridge

public struct SettingsWindowView: View {
    @ObservedObject var vm: WorkbenchViewModel

    @State private var newVoiceSensitiveKw: String = ""
    @State private var newVoiceExcludedTopic: String = ""
    @State private var newHotwordBlacklist: String = ""
    @State private var newHotwordPromptItem: String = ""
    @State private var newAliasCanonical: String = ""
    @State private var newAliasVariants: String = ""
    @State private var newSelfAlias: String = ""
    @State private var scopeSubTab: ScopeSettingsSubTab = .wechat
    @State private var rulesSubTab: RulesSettingsSubTab = .alerts
    @State private var voiceSubTab: VoiceSettingsSubTab = .engine
    @State private var showCustomModelPaths: Bool = false
    @State private var voiceLiveUnlockTarget: LiveUnlockTarget?
    @State private var editingVoiceprintId: Int64?
    @State private var voiceprintPendingDelete: VoiceprintRecord?
    @State private var editingVoiceprintName: String = ""
    @State private var showChannelSchedules: Bool = false

    private enum ScopeSettingsSubTab: String, CaseIterable, Identifiable {
        case wechat = "微信"
        case feishu = "飞书"
        case whatsapp = "WhatsApp"
        case dev = "研发与 Git"
        var id: String { rawValue }

        var whitelistTab: WhitelistDictionaryView.WhitelistTab {
            switch self {
            case .wechat: return .wechat
            case .feishu: return .feishu
            case .whatsapp: return .whatsapp
            case .dev: return .dev
            }
        }
    }

    private enum RulesSettingsSubTab: String, CaseIterable, Identifiable {
        case alerts = "告警与路由"
        case entities = "实体与分工"
        var id: String { rawValue }
    }

    private enum VoiceSettingsSubTab: String, CaseIterable, Identifiable {
        case engine = "引擎与模型"
        case hotwords = "热词与规则"
        case voiceprints = "声纹名录"
        var id: String { rawValue }
    }

    public init(vm: WorkbenchViewModel) {
        self.vm = vm
    }

    public var body: some View {
        HStack(spacing: 0) {
            // Fixed macOS System Settings–style full-height sidebar (no NavigationSplitView toolbar glitches)
            VStack(alignment: .leading, spacing: 2) {
                Text("偏好设置")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                    .padding(.horizontal, 12)
                    .padding(.top, 14)
                    .padding(.bottom, 6)

                ForEach(SettingsPane.allCases) { pane in
                    settingsSidebarRow(pane)
                }

                Spacer()
            }
            .padding(.horizontal, 8)
            .frame(width: 192)
            .frame(maxHeight: .infinity, alignment: .topLeading)
            .background(Color(nsColor: .controlBackgroundColor))

            Divider()

            // Right detail column: unified header + grouped Form + scoped banners/footer
            VStack(spacing: 0) {
                settingsHeaderBar

                Divider()

                Group {
                    switch vm.selectedSettingsPane {
                    case .general:
                        generalPane
                    case .scope:
                        scopePane
                    case .rules:
                        rulesPane
                    case .invoices:
                        invoicesPane
                    case .voice:
                        voicePane
                    case .engine:
                        enginePane
                    }
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
                .background(Color(nsColor: .windowBackgroundColor))

                if let err = vm.errorBanner, !err.isEmpty {
                    Divider()
                    HStack(spacing: 8) {
                        Image(systemName: "exclamationmark.triangle.fill")
                            .foregroundStyle(.red)
                        Text(RuntimeDisplayFormatter.humanizeError(err, chatNames: vm.chatNameLookup))
                            .font(.caption)
                            .foregroundStyle(.red)
                            .lineLimit(2)
                            .textSelection(.enabled)
                        Spacer(minLength: 8)
                        Button("关闭") { vm.errorBanner = nil }
                            .controlSize(.mini)
                    }
                    .padding(.horizontal, 18)
                    .padding(.vertical, 8)
                    .background(Color.red.opacity(0.08))
                } else if let status = vm.statusBanner, !status.isEmpty {
                    Divider()
                    HStack(spacing: 8) {
                        Image(systemName: "checkmark.circle.fill")
                            .foregroundStyle(.green)
                        Text(status)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .lineLimit(2)
                        Spacer(minLength: 8)
                        Button("关闭") { vm.statusBanner = nil }
                            .controlSize(.mini)
                    }
                    .padding(.horizontal, 18)
                    .padding(.vertical, 8)
                    .background(Color.green.opacity(0.06))
                }

                if vm.hasUnsavedConfigOrKeyEdits || vm.hasUnsavedEntitiesEdits {
                    Divider()
                    unsavedFooterBar
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
        .navigationTitle("偏好设置")
        .frame(minWidth: 840, idealWidth: 940, minHeight: 580, idealHeight: 680)
        .sheet(item: $voiceLiveUnlockTarget) { target in
            LiveModeUnlockSheet(vm: vm, target: target)
        }
    }

    private func settingsPaneColor(_ pane: SettingsPane) -> Color {
        switch pane {
        case .general: return .gray
        case .scope: return .teal
        case .rules: return .orange
        case .invoices: return .green
        case .voice: return .pink.opacity(0.85)
        case .engine: return .purple
        }
    }

    private func settingsSidebarRow(_ pane: SettingsPane) -> some View {
        let isSelected = vm.selectedSettingsPane == pane
        return Button {
            vm.selectedSettingsPane = pane
        } label: {
            HStack(spacing: 9) {
                RoundedRectangle(cornerRadius: 5, style: .continuous)
                    .fill(settingsPaneColor(pane).gradient)
                    .frame(width: 22, height: 22)
                    .overlay(
                        Image(systemName: pane.systemImage)
                            .font(.system(size: 11, weight: .semibold))
                            .foregroundStyle(.white)
                    )
                Text(pane.rawValue)
                    .font(.system(size: 13, weight: isSelected ? .semibold : .regular))
                    .foregroundStyle(isSelected ? Color.accentColor : Color.primary)
                Spacer(minLength: 0)
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 6)
            .background(
                RoundedRectangle(cornerRadius: 6, style: .continuous)
                    .fill(isSelected ? Color.accentColor.opacity(0.14) : Color.clear)
            )
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }

    private var settingsHeaderBar: some View {
        let pane = vm.selectedSettingsPane
        return HStack(spacing: 12) {
            Text(pane.rawValue)
                .font(.title3.weight(.semibold))

            Spacer(minLength: 12)

            switch pane {
            case .scope:
                Picker("监测范围", selection: $scopeSubTab) {
                    ForEach(ScopeSettingsSubTab.allCases) { tab in
                        Text(tab.rawValue).tag(tab)
                    }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .fixedSize()
            case .rules:
                Picker("规则与词典", selection: $rulesSubTab) {
                    ForEach(RulesSettingsSubTab.allCases) { tab in
                        Text(tab.rawValue).tag(tab)
                    }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .fixedSize()
            case .voice:
                Picker("录音纪要设置", selection: $voiceSubTab) {
                    ForEach(VoiceSettingsSubTab.allCases) { tab in
                        Text(tab.rawValue).tag(tab)
                    }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .fixedSize()
            case .engine:
                Picker("AI 与诊断", selection: $vm.selectedEngineSubTab) {
                    ForEach(WorkbenchViewModel.EngineSubTab.allCases) { tab in
                        Text(tab.rawValue).tag(tab)
                    }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .fixedSize()
            case .general, .invoices:
                EmptyView()
            }
        }
        .padding(.horizontal, 20)
        .frame(height: 50)
        .background(Color(nsColor: .windowBackgroundColor))
    }

    // MARK: - 1. General Pane

    private var generalPane: some View {
        Form {
            ChannelsSettingsView(vm: vm, mode: .generalOnly, embedded: true)

            Section {
                LabeledContent("工作台文档目录") {
                    HStack(spacing: 8) {
                        TextField("", text: $vm.config.global.workspaceDir, prompt: Text("留空则默认读取应用配置目录"))
                            .labelsHidden()
                            .textFieldStyle(.roundedBorder)
                            .multilineTextAlignment(.leading)
                            .accessibilityLabel("工作台文档目录")
                        FinderPathPickerButton(
                            title: "选择工作台文档目录",
                            mode: .directory,
                            assistantHome: vm.configStore.assistantHome
                        ) { selected in
                            vm.config.global.workspaceDir = selected
                        }
                    }
                    .frame(minWidth: 240, maxWidth: 420)
                }

                Toggle("启用 AI 分身学习", isOn: $vm.config.persona.enabled)

                LabeledContent("提炼候选原则所需证据") {
                    NumericSettingField(
                        label: "",
                        value: NumericSettingField.bind($vm.config.persona.evidenceThreshold),
                        range: 1...20,
                        unit: "次",
                        width: 64,
                        helpText: "同类行为累计达到此次数后自动提炼候选习惯原则（默认 3 次，范围 1–20）"
                    )
                }

                ChipTokenEditor(
                    title: "本人别名（用于识别聊天/邮件中提到的自己）",
                    placeholder: "输入英文名、昵称或常用称呼（可逗号批量粘贴）",
                    draft: $newSelfAlias,
                    items: vm.config.persona.selfAliases,
                    tint: .indigo,
                    emptyText: "尚未添加本人别名",
                    onAdd: { vm.config.persona.selfAliases.append($0) },
                    onDelete: { alias in vm.config.persona.selfAliases.removeAll { $0 == alias } }
                )
            } header: {
                Text("工作台与 AI 分身")
            } footer: {
                Text("工作台文档目录指向包含「全局/当前事项.md」的目录；留空则默认读取应用配置目录。")
            }

            Section("启动与巡检") {
                Toggle(
                    "开机自动启动菜单栏控制台",
                    isOn: Binding(
                        get: { vm.launchAtLoginEnabled },
                        set: { vm.setLaunchAtLogin($0) }
                    )
                )

                LabeledContent("后台服务状态") {
                    HStack(spacing: 10) {
                        HStack(spacing: 6) {
                            HealthStatusIndicator(state: vm.isDaemonAlive ? .ok : .idle)
                            Text(
                                vm.isDaemonAlive
                                    ? String(format: "运行中（%.1f MB）", vm.health.daemon.rssMb)
                                    : "未启动"
                            )
                            .font(.body.monospacedDigit())
                            .foregroundStyle(vm.isDaemonAlive ? .green : .secondary)
                        }
                        Button("前往诊断") {
                            vm.selectedEngineSubTab = .diagnostics
                            vm.selectedSettingsPane = .engine
                        }
                    }
                }
            }

            Section("高级") {
                DisclosureGroup("7 通道巡检频率与超时", isExpanded: $showChannelSchedules) {
                    VStack(alignment: .leading, spacing: 10) {
                        Text("调整各通道后台自动拉取的间隔时间与单次最长等待时长，保存后自动生效。")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .padding(.top, 4)

                        ForEach(WorkbenchTaskID.allCases) { task in
                            let key = task.rawValue
                            let taskCfg = vm.config.tasks[key] ?? TaskConfig()
                            LabeledContent(task.shortName) {
                                HStack(spacing: 10) {
                                    Text("(\(formatReadableDuration(Int(taskCfg.intervalSec))))")
                                        .font(.caption.monospacedDigit())
                                        .foregroundStyle(.secondary)
                                    NumericSettingField(
                                        label: "间隔",
                                        value: Binding(
                                            get: { Int(taskCfg.intervalSec) },
                                            set: { val in
                                                var updated = vm.config.tasks[key] ?? TaskConfig()
                                                updated.intervalSec = UInt64(max(60, val))
                                                vm.config.tasks[key] = updated
                                            }
                                        ),
                                        range: 60...86_400,
                                        unit: "秒",
                                        width: 72,
                                        helpText: "\(task.shortName) 巡检间隔（60–86400 秒）"
                                    )
                                    NumericSettingField(
                                        label: "超时",
                                        value: Binding(
                                            get: { Int(taskCfg.timeoutSec) },
                                            set: { val in
                                                var updated = vm.config.tasks[key] ?? TaskConfig()
                                                updated.timeoutSec = UInt64(max(15, val))
                                                vm.config.tasks[key] = updated
                                            }
                                        ),
                                        range: 15...900,
                                        unit: "秒",
                                        width: 64,
                                        helpText: "\(task.shortName) 单次超时（15–900 秒）"
                                    )
                                }
                            }
                        }
                    }
                    .padding(.top, 4)
                }
            }
        }
        .formStyle(.grouped)
    }

    // MARK: - 2. Scope Pane (WeChat / Feishu / WhatsApp / Dev & Git)

    private var scopePane: some View {
        WhitelistDictionaryView(
            vm: vm,
            mode: .scopeOnly,
            embedded: true,
            externalTab: scopeSubTab.whitelistTab
        )
    }

    // MARK: - 3. Rules & Dictionary Pane (2 Sub-Tabs)

    private var rulesPane: some View {
        VStack(spacing: 0) {
            HStack(spacing: 8) {
                Image(systemName: "info.circle.fill")
                    .foregroundStyle(rulesSubTab == .alerts ? Color.secondary : Color.accentColor)
                Text(
                    rulesSubTab == .alerts
                        ? "以下修改随窗口底部「保存配置 ⌘S」统一生效"
                        : "以下修改立即写入本地词典（公司名称随底部「保存词典」生效）"
                )
                .font(.caption)
                .foregroundStyle(.secondary)
                Spacer()
            }
            .padding(.horizontal, 20)
            .padding(.vertical, 8)
            .background(rulesSubTab == .alerts ? Color.secondary.opacity(0.06) : Color.accentColor.opacity(0.06))

            Divider()

            Form {
                if rulesSubTab == .alerts {
                    ChannelsSettingsView(vm: vm, mode: .keywordsOnly, embedded: true)
                } else {
                    WhitelistDictionaryView(vm: vm, mode: .dictionaryOnly, embedded: true)
                }
            }
            .formStyle(.grouped)
            .id(rulesSubTab)
        }
    }

    // MARK: - 4. Invoices Pane

    private var invoicesPane: some View {
        Form {
            ChannelsSettingsView(vm: vm, mode: .invoiceOnly, embedded: true)
        }
        .formStyle(.grouped)
    }

    // MARK: - 5. Voice Pane (3 Sub-Tabs)

    private var voicePane: some View {
        Form {
            switch voiceSubTab {
            case .engine:
                voiceEngineSections
            case .hotwords:
                voiceHotwordsAndRulesSections
            case .voiceprints:
                voiceDiarizationSections
            }
        }
        .formStyle(.grouped)
        .id(voiceSubTab)
        .onAppear {
            vm.scanLocalVoiceModels()
        }
        .confirmationDialog(
            "确认删除这条声纹记录？",
            isPresented: Binding(
                get: { voiceprintPendingDelete != nil },
                set: { if !$0 { voiceprintPendingDelete = nil } }
            ),
            titleVisibility: .visible,
            presenting: voiceprintPendingDelete
        ) { target in
            Button("删除声纹", role: .destructive) {
                voiceprintPendingDelete = nil
                vm.deleteVoiceprint(id: target.id)
            }
            Button("取消", role: .cancel) {
                voiceprintPendingDelete = nil
            }
        } message: { target in
            Text("删除「\(target.displayName)」后，后续录音将不再自动匹配该声纹，无法撤销。")
        }
    }

    @ViewBuilder
    private var voiceEngineSections: some View {
        Section {
            LabeledContent("运行模式") {
                Picker("运行模式", selection: Binding(
                    get: { vm.config.global.dryRun || (vm.config.tasks[WorkbenchTaskID.pipelineVoice.rawValue]?.dryRun ?? true) },
                    set: { newVal in
                        if vm.config.global.dryRun { return }
                        if newVal {
                            vm.setTaskDryRun(taskId: WorkbenchTaskID.pipelineVoice.rawValue, dryRun: true)
                        } else {
                            voiceLiveUnlockTarget = .task(WorkbenchTaskID.pipelineVoice.rawValue)
                        }
                    }
                )) {
                    Text("正式运行").tag(false)
                    Text("仅预览").tag(true)
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .fixedSize()
                .disabled(vm.config.global.dryRun)
            }

            Picker("识别引擎", selection: $vm.config.channels.voice.engine) {
                Text("快速多语 · SenseVoiceSmall（推荐）").tag("sense_voice")
                Text("高精度备选 · whisper.cpp").tag("whisper_cpp")
            }

            Picker("识别语言", selection: $vm.config.channels.voice.language) {
                Text("自动识别").tag("auto")
                Text("中文").tag("zh")
                Text("英文").tag("en")
                Text("粤语").tag("yue")
                Text("日语").tag("ja")
                Text("韩语").tag("ko")
            }

            Toggle("优先复用飞书妙记已有转写", isOn: $vm.config.channels.voice.priorityFeishuMinutes)
        } header: {
            Text("基础参数")
        } footer: {
            if vm.config.global.dryRun {
                Text("当前有效模式为「仅预览」（全局演练模式已开启）。")
                    .foregroundStyle(.orange)
            } else if vm.config.tasks[WorkbenchTaskID.pipelineVoice.rawValue]?.dryRun ?? true {
                Text("当前处于「仅预览」模式，不会写入处理记录。")
            }
        }

        Section("模型就绪清单") {
            if let readiness = vm.voiceModelReadiness {
                ForEach(readiness.all) { item in
                    LabeledContent {
                        Text(item.formattedSize)
                            .font(.body.monospacedDigit())
                            .foregroundStyle(item.exists ? Color.secondary : Color.orange)
                    } label: {
                        Label {
                            Text(item.label)
                                .font(.body)
                        } icon: {
                            Image(systemName: item.exists ? "checkmark.circle.fill" : "exclamationmark.triangle.fill")
                                .foregroundStyle(item.exists ? .green : .orange)
                        }
                    }
                }
            } else {
                Text("正在扫描本地模型目录…")
                    .font(.body)
                    .foregroundStyle(.secondary)
            }

            if vm.config.channels.voice.engine == "sense_voice" {
                let senseBinding = normalizedModelPickerBinding(
                    rawPath: $vm.config.channels.voice.senseVoiceModelDir,
                    candidates: vm.availableSenseVoiceDirs
                )
                let matchedSense = matchingScannedModelPath(
                    for: vm.config.channels.voice.senseVoiceModelDir,
                    in: vm.availableSenseVoiceDirs
                )
                Picker("SenseVoice 模型", selection: senseBinding) {
                    if vm.availableSenseVoiceDirs.isEmpty {
                        Text("未扫描到本地模型（可点下方打开目录）").tag(vm.config.channels.voice.senseVoiceModelDir)
                    } else {
                        ForEach(vm.availableSenseVoiceDirs, id: \.self) { dir in
                            Text((dir as NSString).lastPathComponent).tag(dir)
                        }
                        if matchedSense == nil {
                            Text("自定义：\((vm.config.channels.voice.senseVoiceModelDir as NSString).lastPathComponent)")
                                .tag(vm.config.channels.voice.senseVoiceModelDir)
                        }
                    }
                }
            } else {
                let ggmlBinding = normalizedModelPickerBinding(
                    rawPath: $vm.config.channels.voice.whisperModelPath,
                    candidates: vm.availableGgmlModels
                )
                let matchedGgml = matchingScannedModelPath(
                    for: vm.config.channels.voice.whisperModelPath,
                    in: vm.availableGgmlModels
                )
                Picker("Whisper 模型", selection: ggmlBinding) {
                    if vm.availableGgmlModels.isEmpty {
                        Text("未扫描到本地 ggml 模型").tag(vm.config.channels.voice.whisperModelPath)
                    } else {
                        ForEach(vm.availableGgmlModels, id: \.self) { path in
                            Text((path as NSString).lastPathComponent).tag(path)
                        }
                        if !vm.config.channels.voice.whisperModelPath.isEmpty && matchedGgml == nil {
                            Text("自定义：\((vm.config.channels.voice.whisperModelPath as NSString).lastPathComponent)")
                                .tag(vm.config.channels.voice.whisperModelPath)
                        }
                    }
                }
            }

            HStack(spacing: 8) {
                Spacer()
                Button("刷新") { vm.scanLocalVoiceModels() }
                Button("打开模型目录") { vm.openModelsDirInFinder() }
            }
        }

        Section("高级") {
            DisclosureGroup("高级路径", isExpanded: $showCustomModelPaths) {
                VStack(spacing: 10) {
                    LabeledContent("语音收件箱目录") {
                        HStack(spacing: 8) {
                            Text(vm.configStore.voiceInboxDirURL.path)
                                .font(.system(.caption, design: .monospaced))
                                .foregroundStyle(.secondary)
                                .textSelection(.enabled)
                                .lineLimit(1)
                                .truncationMode(.middle)
                                .frame(maxWidth: .infinity, alignment: .leading)
                            Button("打开") { vm.openVoiceInboxInFinder() }
                                .fixedSize()
                        }
                        .frame(minWidth: 260, maxWidth: 420)
                    }
                    LabeledContent("SenseVoice 目录") {
                        TextField("", text: $vm.config.channels.voice.senseVoiceModelDir, prompt: Text("$ASSISTANT_HOME/models/..."))
                            .labelsHidden()
                            .textFieldStyle(.roundedBorder)
                            .multilineTextAlignment(.leading)
                            .frame(minWidth: 260, maxWidth: 420)
                            .accessibilityLabel("SenseVoice 目录")
                    }
                    LabeledContent("Whisper 模型路径") {
                        TextField("", text: $vm.config.channels.voice.whisperModelPath, prompt: Text("$ASSISTANT_HOME/models/ggml-medium.bin"))
                            .labelsHidden()
                            .textFieldStyle(.roundedBorder)
                            .multilineTextAlignment(.leading)
                            .frame(minWidth: 260, maxWidth: 420)
                            .accessibilityLabel("Whisper 模型路径")
                    }
                    LabeledContent("sherpa-onnx 目录") {
                        TextField("", text: $vm.config.channels.integrations.sherpaOnnxBinDir, prompt: Text("$ASSISTANT_HOME/sherpa-onnx/bin"))
                            .labelsHidden()
                            .textFieldStyle(.roundedBorder)
                            .multilineTextAlignment(.leading)
                            .frame(minWidth: 260, maxWidth: 420)
                            .accessibilityLabel("sherpa-onnx 目录")
                    }
                    LabeledContent("pyannote 模型") {
                        TextField("", text: $vm.config.channels.voice.segmentationModelPath, prompt: Text("$ASSISTANT_HOME/models/..."))
                            .labelsHidden()
                            .textFieldStyle(.roundedBorder)
                            .multilineTextAlignment(.leading)
                            .frame(minWidth: 260, maxWidth: 420)
                            .accessibilityLabel("pyannote 模型")
                    }
                    LabeledContent("CAM++ 声纹模型") {
                        TextField("", text: $vm.config.channels.voice.speakerEmbeddingModelPath, prompt: Text("$ASSISTANT_HOME/models/..."))
                            .labelsHidden()
                            .textFieldStyle(.roundedBorder)
                            .multilineTextAlignment(.leading)
                            .frame(minWidth: 260, maxWidth: 420)
                            .accessibilityLabel("CAM++ 声纹模型")
                    }
                }
                .padding(.top, 6)
            }
        }
    }

    @ViewBuilder
    private var voiceDiarizationSections: some View {
        Section {
            Toggle("说话人分离与跨会议声纹认人", isOn: $vm.config.channels.voice.diarizationEnabled)

            LabeledContent("匹配阈值") {
                NumericSettingField(
                    label: "",
                    value: Binding(
                        get: { Int((vm.config.channels.voice.voiceprintMatchThreshold * 100.0).rounded()) },
                        set: { pct in
                            let clamped = min(max(pct, 30), 95)
                            vm.config.channels.voice.voiceprintMatchThreshold = Double(clamped) / 100.0
                        }
                    ),
                    range: 30...95,
                    unit: "%",
                    width: 64,
                    helpText: "默认 62%，越低越容易匹配已有声纹，越高越严格"
                )
            }
        } header: {
            Text("说话人分离与声纹认人")
        } footer: {
            Text("名录重命名与删除会立即生效；修改匹配阈值需点击窗口底部「保存配置」。")
        }

        Section("已保存声纹名录 (\(vm.voiceprints.count))") {
            if vm.voiceprints.isEmpty {
                Text("暂无已保存声纹。在「录音纪要 → 处理记录」详情顶部的「本场说话人」中点击命名即可自动归档。")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } else {
                ForEach(vm.voiceprints) { vp in
                    HStack(spacing: 8) {
                        if editingVoiceprintId == vp.id {
                            let trimmedName = editingVoiceprintName.trimmingCharacters(in: .whitespacesAndNewlines)
                            let isSaving = vm.isVoiceprintInFlight(vp.id)
                            TextField("", text: $editingVoiceprintName, prompt: Text("声纹名称"))
                                .labelsHidden()
                                .textFieldStyle(.roundedBorder)
                                .multilineTextAlignment(.leading)
                                .accessibilityLabel("声纹名称")
                                .onSubmit {
                                    guard !trimmedName.isEmpty, !isSaving else { return }
                                    vm.renameVoiceprint(id: vp.id, displayName: trimmedName) { ok in
                                        if ok { editingVoiceprintId = nil }
                                    }
                                }
                            Button("保存") {
                                vm.renameVoiceprint(id: vp.id, displayName: trimmedName) { ok in
                                    if ok { editingVoiceprintId = nil }
                                }
                            }
                            .buttonStyle(.borderedProminent)
                            .disabled(trimmedName.isEmpty || isSaving)
                            Button("取消") { editingVoiceprintId = nil }
                                .disabled(isSaving)
                        } else {
                            Text(vp.displayName)
                                .font(.body)
                            Spacer()
                            Text("样本 \(vp.sampleCount) 条")
                                .font(.caption.monospacedDigit())
                                .foregroundStyle(.secondary)
                            Button("重命名") {
                                editingVoiceprintId = vp.id
                                editingVoiceprintName = vp.displayName
                            }
                            Button("删除", role: .destructive) {
                                voiceprintPendingDelete = vp
                            }
                        }
                    }
                }
            }
        }
    }

    private func canonicalLocalPath(_ raw: String) -> String {
        let resolved = LocalVoiceModelScanner.resolveTemplatePath(raw, assistantHome: vm.configStore.assistantHome)
        guard !resolved.isEmpty else { return "" }
        return URL(fileURLWithPath: resolved).resolvingSymlinksInPath().path
    }

    private func matchingScannedModelPath(for raw: String, in candidates: [String]) -> String? {
        let target = canonicalLocalPath(raw)
        guard !target.isEmpty else { return nil }
        return candidates.first { canonicalLocalPath($0) == target }
    }

    private func normalizedModelPickerBinding(rawPath: Binding<String>, candidates: [String]) -> Binding<String> {
        Binding(
            get: {
                matchingScannedModelPath(for: rawPath.wrappedValue, in: candidates) ?? rawPath.wrappedValue
            },
            set: { selected in
                let homeCanonical = vm.configStore.assistantHome.resolvingSymlinksInPath().path
                let selCanonical = URL(fileURLWithPath: selected).resolvingSymlinksInPath().path
                if !homeCanonical.isEmpty && selCanonical.hasPrefix(homeCanonical + "/") {
                    let rel = String(selCanonical.dropFirst(homeCanonical.count))
                    rawPath.wrappedValue = "$ASSISTANT_HOME\(rel)"
                } else {
                    rawPath.wrappedValue = selected
                }
            }
        )
    }

    private var parsedHotwordList: [String] {
        ChipTokenEditor.splitTerms(vm.config.channels.voice.hotwordsPrompt)
    }

    private func setHotwordList(_ terms: [String]) {
        vm.config.channels.voice.hotwordsPrompt = terms.joined(separator: ", ")
    }

    @ViewBuilder
    private var voiceHotwordsAndRulesSections: some View {
        Section("业务热词") {
            ChipTokenEditor(
                title: "业务热词（支持批量粘贴逗号/分号分隔词表）",
                placeholder: "新增专有名词、产品型号或术语",
                draft: $newHotwordPromptItem,
                items: parsedHotwordList,
                tint: .accentColor,
                onAdd: { word in
                    var list = parsedHotwordList
                    if !list.contains(word) {
                        list.append(word)
                        setHotwordList(list)
                    }
                },
                onDelete: { word in
                    var list = parsedHotwordList
                    list.removeAll { $0 == word }
                    setHotwordList(list)
                }
            )
        }

        Section {
            HStack(spacing: 6) {
                TextField("", text: $newAliasVariants, prompt: Text("常见误识词（逗号分隔）"))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .multilineTextAlignment(.leading)
                    .accessibilityLabel("常见误识词")
                Text("→")
                    .font(.body)
                    .foregroundStyle(.secondary)
                TextField("", text: $newAliasCanonical, prompt: Text("正确写法（如 Model-X）"))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .multilineTextAlignment(.leading)
                    .frame(width: 170)
                    .accessibilityLabel("正确写法")
                Button("添加") {
                    let canonical = newAliasCanonical.trimmingCharacters(in: .whitespacesAndNewlines)
                    let canonicalLower = canonical.lowercased()
                    let variants = ChipTokenEditor.splitTerms(newAliasVariants)
                        .filter { $0.count >= 2 && $0.lowercased() != canonicalLower }
                    guard canonical.count >= 2, !variants.isEmpty else { return }
                    var existing = vm.config.channels.voice.hotwordAliases[canonical] ?? []
                    var existingLower = Set(existing.map { $0.lowercased() })
                    for v in variants where existingLower.insert(v.lowercased()).inserted {
                        existing.append(v)
                    }
                    vm.config.channels.voice.hotwordAliases[canonical] = existing
                    newAliasCanonical = ""
                    newAliasVariants = ""
                }
                .disabled({
                    let canonical = newAliasCanonical.trimmingCharacters(in: .whitespacesAndNewlines)
                    guard canonical.count >= 2 else { return true }
                    let canonicalLower = canonical.lowercased()
                    let validVariants = ChipTokenEditor.splitTerms(newAliasVariants)
                        .filter { $0.count >= 2 && $0.lowercased() != canonicalLower }
                    return validVariants.isEmpty
                }())
            }

            if vm.config.channels.voice.hotwordAliases.isEmpty {
                Text("暂无映射规则。添加后命中误识词会直接修正为正确写法。")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } else {
                let keys = vm.config.channels.voice.hotwordAliases.keys.sorted()
                ForEach(keys, id: \.self) { canonical in
                    let aliases = vm.config.channels.voice.hotwordAliases[canonical] ?? []
                    LabeledContent {
                        Text(canonical)
                            .font(.body.weight(.semibold))
                    } label: {
                        HStack(spacing: 8) {
                            ChipFlowLayout(spacing: 5, lineSpacing: 5) {
                                ForEach(aliases, id: \.self) { alias in
                                    HStack(spacing: 3) {
                                        Text(alias).font(.caption)
                                        Button {
                                            var next = aliases
                                            next.removeAll { $0 == alias }
                                            if next.isEmpty {
                                                vm.config.channels.voice.hotwordAliases.removeValue(forKey: canonical)
                                            } else {
                                                vm.config.channels.voice.hotwordAliases[canonical] = next
                                            }
                                        } label: {
                                            Image(systemName: "xmark.circle.fill")
                                                .font(.caption2)
                                        }
                                        .buttonStyle(.plain)
                                        .help("移除别名「\(alias)」")
                                        .accessibilityLabel("移除别名 \(alias)")
                                    }
                                    .padding(.horizontal, 7)
                                    .padding(.vertical, 2)
                                    .background(Color.purple.opacity(0.12))
                                    .foregroundStyle(.purple)
                                    .clipShape(Capsule())
                                }
                            }
                            Text("→")
                                .foregroundStyle(.secondary)
                        }
                    }
                }
            }
        } header: {
            Text("同音别名映射（错词 → 正词） (\(vm.config.channels.voice.hotwordAliases.count))")
        }

        Section("热词纠错黑名单") {
            ChipTokenEditor(
                title: "热词纠错黑名单（避免误替换常见词）",
                placeholder: "新增不自动替换的词",
                draft: $newHotwordBlacklist,
                items: vm.config.channels.voice.hotwordBlacklist,
                tint: .blue,
                onAdd: { vm.config.channels.voice.hotwordBlacklist.append($0) },
                onDelete: { word in vm.config.channels.voice.hotwordBlacklist.removeAll { $0 == word } }
            )
        }

        Section {
            LabeledContent("直接纠错阈值") {
                NumericSettingField(
                    label: "",
                    value: Binding(
                        get: { Int((vm.config.channels.voice.hotwordReplaceThreshold * 100.0).rounded()) },
                        set: { pct in
                            let clamped = min(max(pct, 60), 99)
                            let newReplace = Double(clamped) / 100.0
                            vm.config.channels.voice.hotwordReplaceThreshold = newReplace
                            if vm.config.channels.voice.hotwordHintThreshold > newReplace {
                                vm.config.channels.voice.hotwordHintThreshold = newReplace
                            }
                        }
                    ),
                    range: 60...99,
                    unit: "%",
                    width: 64,
                    helpText: "默认 85%（60–99%）直接替换"
                )
            }

            LabeledContent("提示词参考阈值") {
                NumericSettingField(
                    label: "",
                    value: Binding(
                        get: { Int((vm.config.channels.voice.hotwordHintThreshold * 100.0).rounded()) },
                        set: { pct in
                            let maxAllowed = min(95, Int((vm.config.channels.voice.hotwordReplaceThreshold * 100.0).rounded()))
                            let clamped = min(max(pct, 40), max(40, maxAllowed))
                            vm.config.channels.voice.hotwordHintThreshold = Double(clamped) / 100.0
                        }
                    ),
                    range: 40...95,
                    unit: "%",
                    width: 64,
                    helpText: "默认 60%（40–95% 且 ≤ 纠错阈值）仅作上下文参考"
                )
            }

            LabeledContent("长录音自动分段") {
                NumericSettingField(
                    label: "",
                    value: $vm.config.channels.voice.segmentThresholdSec,
                    range: 300...7200,
                    unit: "秒",
                    width: 76,
                    helpText: "超长录音按分段时长切分转写（范围 300–7200 秒）"
                )
            }

            LabeledContent("碎片语音时长上限") {
                NumericSettingField(
                    label: "",
                    value: $vm.config.channels.voice.shortThresholdSec,
                    range: 10...600,
                    unit: "秒",
                    width: 68,
                    helpText: "短于此时长的录音记为灵感碎片（范围 10–600 秒）"
                )
            }

            LabeledContent("碎片语音字数上限") {
                NumericSettingField(
                    label: "",
                    value: $vm.config.channels.voice.shortThresholdChars,
                    range: 20...1000,
                    unit: "字",
                    width: 68,
                    helpText: "少于此字数的录音记为灵感碎片（范围 20–1000 字）"
                )
            }
        } header: {
            Text("纠错阈值与时长规则")
        } footer: {
            Text("默认纠错 85% 直接替换，提示 60% 仅作上下文参考；短于碎片阈值的录音记为灵感碎片，长录音自动生成完整会议纪要。")
        }

        Section("安全与过滤") {
            HStack(alignment: .top, spacing: 16) {
                ChipTokenEditor(
                    title: "敏感关键词（触发人工确认）",
                    placeholder: "新增敏感词",
                    draft: $newVoiceSensitiveKw,
                    items: vm.config.channels.voice.sensitiveKeywords,
                    tint: .orange,
                    onAdd: { vm.config.channels.voice.sensitiveKeywords.append($0) },
                    onDelete: { kw in vm.config.channels.voice.sensitiveKeywords.removeAll { $0 == kw } }
                )

                ChipTokenEditor(
                    title: "排除主题（自动跳过纪要）",
                    placeholder: "新增排除主题",
                    draft: $newVoiceExcludedTopic,
                    items: vm.config.channels.voice.excludedTopics,
                    tint: .secondary,
                    onAdd: { vm.config.channels.voice.excludedTopics.append($0) },
                    onDelete: { topic in vm.config.channels.voice.excludedTopics.removeAll { $0 == topic } }
                )
            }
        }
    }

    // MARK: - 5. AI Engine Pane

    private var enginePane: some View {
        EngineHealthView(vm: vm, showHeader: false)
    }

    // MARK: - Persistent Save / Discard Footer

    private var unsavedFooterBar: some View {
        HStack(spacing: 10) {
            Image(systemName: "pencil.circle.fill")
                .foregroundStyle(.orange)
            VStack(alignment: .leading, spacing: 1) {
                let hasConfigOrKeyEdits = vm.hasUnsavedConfigOrKeyEdits
                if hasConfigOrKeyEdits && vm.hasUnsavedEntitiesEdits {
                    Text("有未保存的配置及词典/实体更改")
                        .font(.caption.bold())
                } else if vm.hasUnsavedEntitiesEdits {
                    Text("有未保存的词典/实体更改")
                        .font(.caption.bold())
                } else {
                    Text("有未保存的配置更改")
                        .font(.caption.bold())
                }
                if hasConfigOrKeyEdits {
                    Text(vm.unsavedConfigDiffSummary.joined(separator: " · "))
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }
            }
            Spacer(minLength: 8)
            if vm.hasUnsavedEntitiesEdits {
                Button("保存词典") {
                    vm.saveEntities()
                }
                .disabled(vm.entitiesLoadError != nil)
            }
            if vm.hasUnsavedConfigOrKeyEdits {
                Button("放弃修改") {
                    vm.resetUnsavedConfigEdits()
                }
                .disabled(vm.isMutatingConfigOrKeychain)
                Button("保存配置") {
                    vm.saveConfig()
                }
                .buttonStyle(.borderedProminent)
                .keyboardShortcut("s", modifiers: .command)
                .disabled(vm.isMutatingConfigOrKeychain)
            }
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 10)
        .background(.bar)
    }
}
