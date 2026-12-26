import SwiftUI
import WorkbenchBridge

public struct PersonaWorkspaceView: View {
    @ObservedObject var vm: WorkbenchViewModel
    @Environment(\.openSettings) private var openSettings

    @State private var activeTab: PersonaTab = .rules
    @State private var ruleFilter: RuleFilter = .candidate
    @State private var episodeBucketFilter: String = ""
    @State private var episodeSearchText: String = ""

    @State private var newRuleBucket: AudienceBucket = .internalTeam
    @State private var newRuleCategory: RuleCategory = .decision
    @State private var newRuleText: String = ""
    @State private var isAddingRule: Bool = false
    @State private var editingRuleId: Int64?
    @State private var editingRuleDraft: String = ""
    @State private var savingRuleIds: Set<Int64> = []
    @State private var rulePendingDelete: PersonaRuleRecord?
    @State private var episodePendingDelete: BehaviorEpisodeRecord?
    @State private var localPersonaFiles: [LocalPersonaFile] = []
    @State private var isLoadingPersonaFiles: Bool = false

    private struct LocalPersonaFile: Identifiable, Equatable, Sendable {
        let name: String
        let sizeBytes: Int64
        let url: URL
        var id: String { name }
    }

    public enum PersonaTab: String, CaseIterable, Identifiable {
        case rules = "习惯原则"
        case episodes = "学习样本"
        case files = "本地画像文件"

        public var id: String { rawValue }
    }

    public enum RuleFilter: String, CaseIterable, Identifiable {
        case candidate = "待确认候选"
        case confirmed = "已生效"
        case inactive = "已停用或拒绝"
        case all = "全部"

        public var id: String { rawValue }
    }

    public enum RuleCategory: String, CaseIterable, Identifiable {
        case decision = "decision"
        case style = "style"

        public var id: String { rawValue }

        var label: String {
            switch self {
            case .decision: return "决策思路"
            case .style: return "表达风格"
            }
        }

        static func label(for raw: String) -> String {
            RuleCategory(rawValue: raw.lowercased())?.label ?? (raw.isEmpty ? "决策思路" : raw)
        }
    }

    public init(vm: WorkbenchViewModel) {
        self.vm = vm
    }

    public var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 18) {
                kpiStrip
                audienceSummaryStrip
                tabSwitcher
                activeTabContent
            }
            .padding(20)
            .frame(maxWidth: 1040, alignment: .leading)
            .frame(maxWidth: .infinity, alignment: .topLeading)
        }
        .background(Color(nsColor: .windowBackgroundColor))
        .confirmationDialog(
            "确认删除这条习惯原则？",
            isPresented: Binding(
                get: { rulePendingDelete != nil },
                set: { if !$0 { rulePendingDelete = nil } }
            ),
            titleVisibility: .visible,
            presenting: rulePendingDelete
        ) { target in
            Button("删除", role: .destructive) {
                let targetId = target.id
                rulePendingDelete = nil
                vm.deletePersonaRule(id: targetId)
            }
            Button("取消", role: .cancel) {
                rulePendingDelete = nil
            }
        } message: { target in
            Text("删除「\(String(target.ruleText.prefix(24)))」后无法撤销。")
        }
        .confirmationDialog(
            "确认剔除这条学习样本？",
            isPresented: Binding(
                get: { episodePendingDelete != nil },
                set: { if !$0 { episodePendingDelete = nil } }
            ),
            titleVisibility: .visible,
            presenting: episodePendingDelete
        ) { target in
            Button("剔除样本", role: .destructive) {
                let targetId = target.id
                episodePendingDelete = nil
                vm.deleteBehaviorEpisode(id: targetId)
            }
            Button("取消", role: .cancel) {
                episodePendingDelete = nil
            }
        } message: { target in
            let preview = target.userReply.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                ? target.contextSummary
                : target.userReply
            Text("剔除「\(String(preview.prefix(28)))」后无法撤销，该样本将不再参与分身规则提炼。")
        }
        .task(id: activeTab) {
            if activeTab == .files {
                await loadLocalPersonaFiles()
            }
        }
    }

    // MARK: - Top 4 KPI Cards

    private var kpiStrip: some View {
        let m = vm.personaMetrics
        let adoptPercent = m.draftReplyCount > 0 ? String(format: "%.0f%%", m.directAdoptRate * 100.0) : "—"
        let editPercent = m.editDistanceSampleCount > 0 ? String(format: "%.0f%%", m.avgEditDistanceRatio * 100.0) : "—"

        return LazyVGrid(
            columns: Array(repeating: GridItem(.flexible(), spacing: 12), count: 4),
            spacing: 12
        ) {
            PersonaKPICard(
                title: "已积累行为样本",
                value: "\(m.totalEpisodes)",
                subtitle: "覆盖 5 类沟通对象",
                systemImage: "sparkles.rectangle.stack",
                tint: .blue
            ) {
                episodeBucketFilter = ""
                activeTab = .episodes
            }
            PersonaKPICard(
                title: "草稿直接采纳率",
                value: adoptPercent,
                subtitle: m.draftReplyCount > 0 ? "共 \(m.directAdoptCount)/\(m.draftReplyCount) 次直接发送" : "等待首次草稿对比",
                systemImage: "checkmark.bubble.fill",
                tint: .green
            ) {
                episodeBucketFilter = ""
                activeTab = .episodes
            }
            PersonaKPICard(
                title: "平均改稿率",
                value: editPercent,
                subtitle: m.editDistanceSampleCount > 0 ? "基于 \(m.editDistanceSampleCount) 条对比样本" : "越低越贴近你的风格",
                systemImage: "pencil.and.outline",
                tint: .orange
            ) {
                episodeBucketFilter = ""
                activeTab = .episodes
            }
            PersonaKPICard(
                title: "已生效习惯原则",
                value: "\(m.confirmedRulesCount)",
                subtitle: m.candidateRulesCount > 0 ? "另有 \(m.candidateRulesCount) 条待确认候选" : "当前无待确认候选",
                systemImage: "brain.head.profile",
                tint: .purple,
                badgeCount: m.candidateRulesCount
            ) {
                ruleFilter = m.candidateRulesCount > 0 ? .candidate : .confirmed
                activeTab = .rules
            }
        }
    }

    // MARK: - 5-Bucket Audience Summary Strip

    private var audienceSummaryStrip: some View {
        HStack(spacing: 10) {
            ForEach(AudienceBucket.concreteCases) { bucket in
                let count = vm.personaMetrics.episodesByBucket[bucket.rawValue] ?? 0
                let isSelected = activeTab == .episodes && episodeBucketFilter == bucket.rawValue
                Button {
                    if isSelected {
                        episodeBucketFilter = ""
                    } else {
                        episodeBucketFilter = bucket.rawValue
                        activeTab = .episodes
                    }
                } label: {
                    VStack(alignment: .leading, spacing: 3) {
                        Text(bucket.label)
                            .font(.caption.weight(.medium))
                            .foregroundStyle(isSelected ? Color.accentColor : .secondary)
                            .lineLimit(1)
                        Text("\(count) 条")
                            .font(.subheadline.weight(.semibold).monospacedDigit())
                            .foregroundStyle(.primary)
                    }
                    .padding(.horizontal, 12)
                    .padding(.vertical, 8)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(isSelected ? Color.accentColor.opacity(0.10) : Color(nsColor: .controlBackgroundColor))
                    .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: 8, style: .continuous)
                            .strokeBorder(
                                isSelected ? Color.accentColor.opacity(0.45) : Color(nsColor: .separatorColor).opacity(0.4),
                                lineWidth: 1
                            )
                    )
                }
                .buttonStyle(.plain)
            }
        }
    }

    // MARK: - Segmented Tab Switcher

    private var tabSwitcher: some View {
        HStack {
            Picker("视图", selection: $activeTab) {
                ForEach(PersonaTab.allCases) { tab in
                    Text(tabLabel(tab)).tag(tab)
                }
            }
            .labelsHidden()
            .pickerStyle(.segmented)
            .fixedSize()

            Spacer()

            Button {
                vm.selectedSettingsPane = .general
                NSApp.activate(ignoringOtherApps: true)
                openSettings()
            } label: {
                HStack(spacing: 4) {
                    Text(vm.config.persona.enabled ? "自动学习已开启（满 \(vm.config.persona.evidenceThreshold) 次提炼候选）" : "自动学习已暂停")
                        .foregroundStyle(.secondary)
                    Text("去调整")
                        .foregroundStyle(Color.accentColor)
                }
                .font(.caption)
            }
            .buttonStyle(.plain)
            .help("打开偏好设置 → 通用，调整 AI 分身开关与证据次数")
        }
    }

    private func tabLabel(_ tab: PersonaTab) -> String {
        switch tab {
        case .rules:
            let pending = vm.personaMetrics.candidateRulesCount
            return pending > 0 ? "习惯原则 (\(pending))" : "习惯原则"
        case .episodes:
            return vm.behaviorEpisodes.isEmpty ? "学习样本" : "学习样本 (\(vm.behaviorEpisodes.count))"
        case .files:
            return "本地画像文件"
        }
    }

    @ViewBuilder
    private var activeTabContent: some View {
        switch activeTab {
        case .rules:
            rulesTabView
        case .episodes:
            episodesTabView
        case .files:
            filesTabView
        }
    }

    // MARK: - Tab 1: Persona Rules

    private var filteredRules: [PersonaRuleRecord] {
        vm.personaRules.filter { rule in
            switch ruleFilter {
            case .candidate: return rule.status == "candidate"
            case .confirmed: return rule.status == "confirmed"
            case .inactive: return rule.status == "disabled" || rule.status == "rejected"
            case .all: return true
            }
        }
    }

    private var rulesTabView: some View {
        VStack(alignment: .leading, spacing: 14) {
            // Quick Add Form
            GroupBox("新增习惯原则") {
                HStack(spacing: 10) {
                    Picker("沟通对象", selection: $newRuleBucket) {
                        ForEach(AudienceBucket.allCases) { bucket in
                            Text(bucket.label).tag(bucket)
                        }
                    }
                    .labelsHidden()
                    .frame(width: 132)

                    Picker("类型", selection: $newRuleCategory) {
                        ForEach(RuleCategory.allCases) { cat in
                            Text(cat.label).tag(cat)
                        }
                    }
                    .labelsHidden()
                    .frame(width: 100)

                    TextField("输入你的决策偏好或回复风格（例如：给海外客户报价前先确认交期）", text: $newRuleText)
                        .textFieldStyle(.roundedBorder)
                        .onSubmit {
                            submitNewRule()
                        }

                    Button(isAddingRule ? "添加中..." : "添加") {
                        submitNewRule()
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(isAddingRule || newRuleText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    .fixedSize()
                }
                .padding(6)
            }

            HStack {
                Picker("状态筛选", selection: $ruleFilter) {
                    ForEach(RuleFilter.allCases) { filter in
                        Text(filter.rawValue).tag(filter)
                    }
                }
                .labelsHidden()
                .pickerStyle(.menu)
                .controlSize(.small)
                .frame(width: 112)

                Spacer()

                let totalRulesEstimate = vm.personaMetrics.confirmedRulesCount + vm.personaMetrics.candidateRulesCount
                let isRulesCapped = vm.personaRules.count >= 300 || totalRulesEstimate > vm.personaRules.count
                Text(isRulesCapped ? "当前显示 \(filteredRules.count) 条（仅展示前 \(vm.personaRules.count) 条）" : "当前显示 \(filteredRules.count) 条")
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(.secondary)
            }

            if filteredRules.isEmpty {
                ContentUnavailableView(
                    "暂无匹配的习惯原则",
                    systemImage: "brain.head.profile",
                    description: Text(
                        ruleFilter == .candidate
                            ? "当你累计处理足够多的同类沟通后，系统会自动提炼候选习惯原则并在此等待你的确认。"
                            : "可在上方直接添加你的决策思路或表达风格，AI 起草回复时会优先遵循。"
                    )
                )
                .frame(maxWidth: .infinity)
                .padding(.vertical, 36)
                .background(Color(nsColor: .controlBackgroundColor))
                .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
            } else {
                LazyVStack(alignment: .leading, spacing: 10) {
                    ForEach(filteredRules) { rule in
                        ruleCard(rule)
                    }
                }
            }
        }
    }

    private func ruleCard(_ rule: PersonaRuleRecord) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                ruleStatusBadge(rule.status)

                Text(AudienceBucket.label(for: rule.audienceBucket))
                    .font(.caption.weight(.medium))
                    .padding(.horizontal, 7)
                    .padding(.vertical, 2.5)
                    .background(Color.blue.opacity(0.12))
                    .foregroundStyle(.blue)
                    .clipShape(Capsule())
                    .fixedSize()

                Text(RuleCategory.label(for: rule.category))
                    .font(.caption)
                    .padding(.horizontal, 7)
                    .padding(.vertical, 2.5)
                    .background(Color.secondary.opacity(0.12))
                    .foregroundStyle(.secondary)
                    .clipShape(Capsule())
                    .fixedSize()

                Text("证据 \(rule.evidenceCount) 次")
                    .font(.caption.monospacedDigit())
                    .padding(.horizontal, 7)
                    .padding(.vertical, 2.5)
                    .background(Color.purple.opacity(0.12))
                    .foregroundStyle(.purple)
                    .clipShape(Capsule())
                    .fixedSize()

                Spacer()

                if !rule.updatedAt.isEmpty {
                    Text(WorkspaceTheme.humanRelativeTime(rule.updatedAt))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }

            if editingRuleId == rule.id {
                let trimmedEdit = editingRuleDraft.trimmingCharacters(in: .whitespacesAndNewlines)
                let isSaving = savingRuleIds.contains(rule.id)
                let unchanged = trimmedEdit == rule.ruleText.trimmingCharacters(in: .whitespacesAndNewlines)
                VStack(alignment: .leading, spacing: 8) {
                    TextField("修改习惯原则内容", text: $editingRuleDraft)
                        .textFieldStyle(.roundedBorder)
                        .onSubmit {
                            if !trimmedEdit.isEmpty && !unchanged && !isSaving {
                                commitRuleEdit(rule: rule, newText: trimmedEdit)
                            }
                        }
                    HStack(spacing: 8) {
                        Spacer()
                        Button("取消") {
                            editingRuleId = nil
                            editingRuleDraft = ""
                        }
                        .controlSize(.small)
                        .disabled(isSaving)
                        Button(isSaving ? "保存中..." : "保存") {
                            commitRuleEdit(rule: rule, newText: trimmedEdit)
                        }
                        .buttonStyle(.borderedProminent)
                        .controlSize(.small)
                        .disabled(trimmedEdit.isEmpty || unchanged || isSaving)
                    }
                }
            } else {
                Text(rule.ruleText)
                    .font(.body)
                    .textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
            }

            HStack(spacing: 8) {
                if !rule.sourceNote.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    Text("来源：\(rule.sourceNote)")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }
                Spacer()

                if editingRuleId != rule.id {
                    Button("编辑") {
                        editingRuleId = rule.id
                        editingRuleDraft = rule.ruleText
                    }
                    .controlSize(.small)
                }

                if rule.status == "candidate" {
                    Button("纳入画像") {
                        vm.updatePersonaRule(id: rule.id, status: "confirmed")
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.small)

                    Button("拒绝") {
                        vm.updatePersonaRule(id: rule.id, status: "rejected")
                    }
                    .controlSize(.small)
                } else if rule.status == "confirmed" {
                    Button("停用") {
                        vm.updatePersonaRule(id: rule.id, status: "disabled")
                    }
                    .controlSize(.small)
                } else {
                    Button("重新启用") {
                        vm.updatePersonaRule(id: rule.id, status: "confirmed")
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
                }

                Button("删除") {
                    rulePendingDelete = rule
                }
                .foregroundStyle(.red)
                .controlSize(.small)
            }
        }
        .padding(14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color(nsColor: .controlBackgroundColor))
        .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 10, style: .continuous)
                .strokeBorder(Color(nsColor: .separatorColor).opacity(0.45), lineWidth: 1)
        )
    }

    private func ruleStatusBadge(_ status: String) -> some View {
        let (label, tint): (String, Color) = {
            switch status.lowercased() {
            case "confirmed": return ("已生效", .green)
            case "candidate": return ("待确认", .orange)
            case "disabled": return ("已停用", .secondary)
            case "rejected": return ("已拒绝", .red)
            default: return (status, .secondary)
            }
        }()
        return Text(label)
            .font(.caption.bold())
            .padding(.horizontal, 7)
            .padding(.vertical, 2.5)
            .background(tint.opacity(0.15))
            .foregroundStyle(tint)
            .clipShape(Capsule())
            .fixedSize()
    }

    // MARK: - Tab 2: Behavior Episodes

    private var filteredEpisodes: [BehaviorEpisodeRecord] {
        let query = episodeSearchText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return vm.behaviorEpisodes.filter { ep in
            if !episodeBucketFilter.isEmpty && ep.audienceBucket.lowercased() != episodeBucketFilter.lowercased() {
                return false
            }
            if query.isEmpty { return true }
            let source = vm.readableSourceName(channel: ep.channel, chatId: ep.chatId, sourceRef: ep.sourceRef).lowercased()
            return ep.contextSummary.lowercased().contains(query)
                || ep.aiDraft.lowercased().contains(query)
                || ep.userReply.lowercased().contains(query)
                || ep.topicBucket.lowercased().contains(query)
                || ep.delegateTo.lowercased().contains(query)
                || source.contains(query)
        }
    }

    private var episodesTabView: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 10) {
                HStack(spacing: 6) {
                    Image(systemName: "magnifyingglass")
                        .foregroundStyle(.secondary)
                    TextField("搜索场景、草稿、实际回复或来源...", text: $episodeSearchText)
                        .textFieldStyle(.plain)
                    if !episodeSearchText.isEmpty {
                        Button {
                            episodeSearchText = ""
                        } label: {
                            Image(systemName: "xmark.circle.fill")
                                .foregroundStyle(.secondary)
                        }
                        .buttonStyle(.plain)
                        .accessibilityLabel("清除搜索")
                    }
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 6)
                .frame(maxWidth: 320)
                .background(Color(nsColor: .textBackgroundColor))
                .clipShape(RoundedRectangle(cornerRadius: 7, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 7, style: .continuous)
                        .strokeBorder(Color(nsColor: .separatorColor).opacity(0.6), lineWidth: 1)
                )

                Picker("沟通对象", selection: $episodeBucketFilter) {
                    Text("全部沟通对象").tag("")
                    ForEach(AudienceBucket.concreteCases) { bucket in
                        Text(bucket.label).tag(bucket.rawValue)
                    }
                }
                .labelsHidden()
                .frame(width: 150)

                Spacer()

                let isEpisodesCapped = vm.behaviorEpisodes.count >= 300 || vm.personaMetrics.totalEpisodes > vm.behaviorEpisodes.count
                Text(isEpisodesCapped ? "共 \(filteredEpisodes.count) 条（已加载 \(vm.behaviorEpisodes.count) / 共 \(vm.personaMetrics.totalEpisodes) 条）" : "共 \(filteredEpisodes.count) 条样本")
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(.secondary)
            }

            if filteredEpisodes.isEmpty {
                ContentUnavailableView(
                    "暂无学习样本",
                    systemImage: "text.bubble",
                    description: Text("当你对 AI 草稿做出回复、改稿、转派、延后或忽略操作时，本地会自动记录脱敏后的行为样本。")
                )
                .frame(maxWidth: .infinity)
                .padding(.vertical, 36)
                .background(Color(nsColor: .controlBackgroundColor))
                .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
            } else {
                LazyVStack(alignment: .leading, spacing: 10) {
                    ForEach(filteredEpisodes) { ep in
                        episodeCard(ep)
                    }
                }
            }
        }
    }

    private func episodeCard(_ ep: BehaviorEpisodeRecord) -> some View {
        let source = vm.readableSourceName(channel: ep.channel, chatId: ep.chatId, sourceRef: ep.sourceRef)
        let (actionLabel, actionTint) = localizedEpisodeAction(ep.userAction)
        let hasDraft = !ep.aiDraft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        let hasReply = !ep.userReply.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty

        return VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                Text(AudienceBucket.label(for: ep.audienceBucket))
                    .font(.caption.weight(.medium))
                    .padding(.horizontal, 7)
                    .padding(.vertical, 2.5)
                    .background(Color.blue.opacity(0.12))
                    .foregroundStyle(.blue)
                    .clipShape(Capsule())
                    .fixedSize()

                Text(actionLabel)
                    .font(.caption.bold())
                    .padding(.horizontal, 7)
                    .padding(.vertical, 2.5)
                    .background(actionTint.opacity(0.14))
                    .foregroundStyle(actionTint)
                    .clipShape(Capsule())
                    .fixedSize()

                if hasDraft, let ratio = ep.editDistanceRatio {
                    let pct = Int((min(max(ratio, 0), 1) * 100.0).rounded())
                    Text("改稿 \(pct)%")
                        .font(.caption.monospacedDigit())
                        .padding(.horizontal, 7)
                        .padding(.vertical, 2.5)
                        .background((pct <= 10 ? Color.green : (pct <= 40 ? Color.orange : Color.red)).opacity(0.12))
                        .foregroundStyle(pct <= 10 ? .green : (pct <= 40 ? .orange : .red))
                        .clipShape(Capsule())
                        .fixedSize()
                } else if !hasDraft {
                    Text("被动观察")
                        .font(.caption)
                        .padding(.horizontal, 7)
                        .padding(.vertical, 2.5)
                        .background(Color.secondary.opacity(0.12))
                        .foregroundStyle(.secondary)
                        .clipShape(Capsule())
                        .fixedSize()
                }

                if !ep.delegateTo.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    Text("转派给：\(ep.delegateTo)")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }

                Spacer()

                if source != "—" {
                    Text(source)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }
                if !ep.createdAt.isEmpty {
                    Text(WorkspaceTheme.humanRelativeTime(ep.createdAt))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                Button {
                    episodePendingDelete = ep
                } label: {
                    Label("剔除", systemImage: "trash")
                        .font(.caption)
                }
                .buttonStyle(.borderless)
                .foregroundStyle(.red.opacity(0.85))
                .help("剔除这条误配样本，避免污染分身学习")
            }

            if !ep.contextSummary.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                Text(ep.contextSummary)
                    .font(.subheadline.weight(.medium))
                    .textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
            }

            if hasDraft {
                HStack(alignment: .top, spacing: 10) {
                    VStack(alignment: .leading, spacing: 4) {
                        Text("AI 初稿")
                            .font(.caption2.bold())
                            .foregroundStyle(.secondary)
                        Text(ep.aiDraft)
                            .font(.caption)
                            .foregroundStyle(.primary)
                            .textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    .padding(10)
                    .background(Color.secondary.opacity(0.06))
                    .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))

                    VStack(alignment: .leading, spacing: 4) {
                        Text("你的实际回复")
                            .font(.caption2.bold())
                            .foregroundStyle(.green)
                        Text(hasReply ? ep.userReply : "（未记录回复正文）")
                            .font(.caption)
                            .foregroundStyle(hasReply ? .primary : .tertiary)
                            .textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    .padding(10)
                    .background(Color.green.opacity(0.06))
                    .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
                }
            } else if hasReply {
                VStack(alignment: .leading, spacing: 4) {
                    Text("你的实际回复")
                        .font(.caption2.bold())
                        .foregroundStyle(.green)
                    Text(ep.userReply)
                        .font(.caption)
                        .foregroundStyle(.primary)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
                .padding(10)
                .background(Color.green.opacity(0.06))
                .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
            }
        }
        .padding(14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color(nsColor: .controlBackgroundColor))
        .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 10, style: .continuous)
                .strokeBorder(Color(nsColor: .separatorColor).opacity(0.45), lineWidth: 1)
        )
    }

    private func localizedEpisodeAction(_ raw: String) -> (String, Color) {
        switch raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
        case "reply": return ("回复", .green)
        case "delegate": return ("转派", .blue)
        case "defer": return ("延后", .orange)
        case "ignore": return ("忽略", .secondary)
        case "reject": return ("已拒绝", .red)
        default: return (raw.isEmpty ? "记录" : raw, .secondary)
        }
    }

    private func submitNewRule() {
        let draft = newRuleText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !isAddingRule, !draft.isEmpty else { return }
        let bucket = newRuleBucket.rawValue
        let cat = newRuleCategory.rawValue
        isAddingRule = true
        vm.upsertPersonaRule(
            audienceBucket: bucket,
            category: cat,
            ruleText: draft,
            status: "confirmed",
            sourceNote: "手动添加"
        ) { ok in
            isAddingRule = false
            if ok {
                newRuleText = ""
                ruleFilter = .confirmed
            }
        }
    }

    private func commitRuleEdit(rule: PersonaRuleRecord, newText: String) {
        guard !savingRuleIds.contains(rule.id) else { return }
        savingRuleIds.insert(rule.id)
        vm.updatePersonaRuleText(id: rule.id, ruleText: newText) { ok in
            savingRuleIds.remove(rule.id)
            if ok && editingRuleId == rule.id {
                editingRuleId = nil
                editingRuleDraft = ""
            }
        }
    }

    // MARK: - Tab 3: Local Persona Files

    private func loadLocalPersonaFiles() async {
        let dir = vm.configStore.personaDirURL
        isLoadingPersonaFiles = true
        let loaded: [LocalPersonaFile] = await Task.detached(priority: .utility) {
            let fm = FileManager.default
            guard let urls = try? fm.contentsOfDirectory(
                at: dir,
                includingPropertiesForKeys: [.isRegularFileKey, .isSymbolicLinkKey, .fileSizeKey],
                options: [.skipsHiddenFiles]
            ) else {
                return []
            }
            return urls.compactMap { url -> LocalPersonaFile? in
                guard let vals = try? url.resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey, .fileSizeKey]),
                      vals.isRegularFile == true,
                      vals.isSymbolicLink != true else {
                    return nil
                }
                return LocalPersonaFile(
                    name: url.lastPathComponent,
                    sizeBytes: Int64(vals.fileSize ?? 0),
                    url: url
                )
            }
            .sorted { $0.name < $1.name }
        }.value
        localPersonaFiles = loaded
        isLoadingPersonaFiles = false
    }

    private func revealPersonaFileInFinder(_ file: LocalPersonaFile) {
        let canonicalHome = vm.configStore.assistantHome.resolvingSymlinksInPath().path
        let canonicalDir = vm.configStore.personaDirURL.resolvingSymlinksInPath().path
        let homePrefix = canonicalHome.hasSuffix("/") ? canonicalHome : canonicalHome + "/"
        guard canonicalDir == canonicalHome || canonicalDir.hasPrefix(homePrefix) else {
            vm.errorBanner = "安全拦截：画像目录超出工作台根目录，已拒绝打开"
            return
        }
        var dirSt = stat()
        guard lstat(canonicalDir, &dirSt) == 0,
              (dirSt.st_mode & S_IFMT) == S_IFDIR else {
            vm.errorBanner = "安全拦截：画像目录异常或不是常规目录，已拒绝打开"
            return
        }
        let canonicalFileURL = file.url.resolvingSymlinksInPath()
        let canonicalFile = canonicalFileURL.path
        let requiredPrefix = canonicalDir.hasSuffix("/") ? canonicalDir : canonicalDir + "/"
        guard canonicalFile.hasPrefix(requiredPrefix) else {
            vm.errorBanner = "安全拦截：文件路径超出画像目录，已拒绝打开"
            return
        }
        var st = stat()
        guard lstat(file.url.path, &st) == 0,
              (st.st_mode & S_IFMT) == S_IFREG,
              lstat(canonicalFile, &st) == 0,
              (st.st_mode & S_IFMT) == S_IFREG else {
            vm.openPersonaDirInFinder()
            return
        }
        NSWorkspace.shared.activateFileViewerSelecting([canonicalFileURL])
    }

    private var filesTabView: some View {
        let files = localPersonaFiles
        return VStack(alignment: .leading, spacing: 14) {
            HStack(alignment: .top, spacing: 10) {
                Image(systemName: "lock.shield.fill")
                    .foregroundStyle(.green)
                    .font(.title3)
                VStack(alignment: .leading, spacing: 3) {
                    Text("仅本机私密保存（仅本人账号可读），不上传第三方或代码仓")
                        .font(.subheadline.weight(.semibold))
                    Text("你的习惯原则、分桶表达模板与历史反馈仅保存在本机专属目录中，仅供本地工作台生成草稿参考。")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                Spacer()
                Button {
                    vm.openPersonaDirInFinder()
                } label: {
                    Label("在访达中打开画像目录", systemImage: "folder")
                }
                .buttonStyle(.borderedProminent)
                .controlSize(.small)
            }
            .padding(14)
            .background(Color.green.opacity(0.08))
            .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
            .overlay(
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .strokeBorder(Color.green.opacity(0.25), lineWidth: 1)
            )

            GroupBox("画像目录文件清单") {
                VStack(alignment: .leading, spacing: 8) {
                    HStack {
                        Text("目录位置：")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                        Text(vm.configStore.personaDirURL.path)
                            .font(.system(.caption, design: .monospaced))
                            .textSelection(.enabled)
                        Spacer()
                        Button {
                            Task { await loadLocalPersonaFiles() }
                        } label: {
                            Image(systemName: "arrow.clockwise")
                        }
                        .buttonStyle(.borderless)
                        .controlSize(.small)
                        .help("刷新画像文件清单")
                        .accessibilityLabel("刷新画像文件清单")
                    }
                    Divider()
                    if isLoadingPersonaFiles && files.isEmpty {
                        HStack(spacing: 8) {
                            ProgressView().controlSize(.small)
                            Text("正在读取本地画像目录…")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        .padding(.vertical, 8)
                    } else if files.isEmpty {
                        Text("本地画像目录暂无文件。确认习惯原则或积累足够样本后会自动生成。")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .padding(.vertical, 8)
                    } else {
                        ForEach(Array(files.enumerated()), id: \.element.id) { idx, item in
                            Button {
                                revealPersonaFileInFinder(item)
                            } label: {
                                HStack {
                                    Image(systemName: "doc.text")
                                        .foregroundStyle(.secondary)
                                    Text(item.name)
                                        .font(.subheadline)
                                        .foregroundStyle(.primary)
                                    Spacer()
                                    Text(ByteCountFormatter.string(fromByteCount: item.sizeBytes, countStyle: .file))
                                        .font(.caption.monospacedDigit())
                                        .foregroundStyle(.secondary)
                                    Image(systemName: "folder")
                                        .font(.caption2)
                                        .foregroundStyle(.tertiary)
                                }
                                .padding(.vertical, 3)
                                .contentShape(Rectangle())
                            }
                            .buttonStyle(.plain)
                            .help("在访达中显示「\(item.name)」")
                            if idx < files.count - 1 {
                                Divider()
                            }
                        }
                    }
                }
                .padding(6)
            }
        }
    }
}

private struct PersonaKPICard: View {
    let title: String
    let value: String
    let subtitle: String
    let systemImage: String
    let tint: Color
    var badgeCount: Int = 0
    let action: () -> Void

    @State private var isHovered: Bool = false

    var body: some View {
        Button(action: action) {
            VStack(alignment: .leading, spacing: 8) {
                HStack {
                    Text(title)
                        .font(.subheadline.weight(.medium))
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                    Spacer()
                    if badgeCount > 0 {
                        Text("待确认 \(badgeCount)")
                            .font(.caption2.bold())
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(Color.orange.opacity(0.16))
                            .foregroundStyle(.orange)
                            .clipShape(Capsule())
                            .fixedSize()
                    } else {
                        Image(systemName: systemImage)
                            .font(.subheadline)
                            .foregroundStyle(tint)
                    }
                }
                Text(value)
                    .font(.system(size: 28, weight: .semibold, design: .rounded))
                    .monospacedDigit()
                    .foregroundStyle(.primary)
                Text(subtitle)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
            .padding(14)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(Color(nsColor: .controlBackgroundColor))
            .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
            .overlay(
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .strokeBorder(
                        isHovered ? tint.opacity(0.55) : Color(nsColor: .separatorColor).opacity(0.45),
                        lineWidth: isHovered ? 1.25 : 1
                    )
            )
        }
        .buttonStyle(.plain)
        .onHover { hovering in
            isHovered = hovering
        }
    }
}
