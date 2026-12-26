import SwiftUI
import UniformTypeIdentifiers
import WorkbenchBridge

// MARK: - Shared Workspace Theme & Helpers

enum WorkspaceTheme {
    static func priorityColor(_ priority: String) -> Color {
        switch priority.uppercased() {
        case "P0": return .red
        case "P1": return .orange
        case "P2": return .blue
        default: return .secondary
        }
    }

    static func localizedPriority(_ priority: String) -> String {
        switch priority.uppercased() {
        case "P0": return "紧急"
        case "P1": return "高优"
        case "P2": return "普通"
        case "P3": return "低优"
        default: return priority.isEmpty ? "普通" : priority
        }
    }

    static func snoozePresets(from now: Date = Date()) -> [(label: String, date: Date)] {
        let cal = Calendar.current
        let oneHour = now.addingTimeInterval(3600)

        let todayLater: Date = {
            var comps = cal.dateComponents([.year, .month, .day], from: now)
            comps.hour = 18
            comps.minute = 0
            comps.second = 0
            if let sixPM = cal.date(from: comps), sixPM > now.addingTimeInterval(1800) {
                return sixPM
            }
            return now.addingTimeInterval(2 * 3600)
        }()

        let tomorrowMorning: Date = {
            let tomorrow = cal.date(byAdding: .day, value: 1, to: cal.startOfDay(for: now)) ?? now.addingTimeInterval(86400)
            return cal.date(bySettingHour: 9, minute: 0, second: 0, of: tomorrow) ?? tomorrow
        }()

        let nextMondayMorning: Date = {
            var comps = DateComponents()
            comps.weekday = 2 // Monday
            comps.hour = 9
            comps.minute = 0
            comps.second = 0
            return cal.nextDate(after: now, matching: comps, matchingPolicy: .nextTime)
                ?? now.addingTimeInterval(7 * 86400)
        }()

        return [
            ("1 小时后", oneHour),
            ("今天晚些", todayLater),
            ("明天 09:00", tomorrowMorning),
            ("下周一 09:00", nextMondayMorning),
        ]
    }

    static func humanizedReportFilename(_ filename: String, kind: ReportKind) -> String {
        var stem = filename.trimmingCharacters(in: .whitespacesAndNewlines)
        if stem.lowercased().hasSuffix(".md") {
            stem = String(stem.dropLast(3))
        }
        for token in ["_daily", "_weekly", "_monthly", "daily_", "weekly_", "monthly_", "morning_", "digest_"] {
            if stem.lowercased().hasPrefix(token) {
                stem = String(stem.dropFirst(token.count))
            }
            if stem.lowercased().hasSuffix(token) {
                stem = String(stem.dropLast(token.count))
            }
        }
        stem = stem.trimmingCharacters(in: CharacterSet(charactersIn: "-_ "))
        if stem.isEmpty {
            return kind.title
        }
        return stem
    }

    static func localizedItemKind(_ kind: String) -> String {
        switch kind.lowercased() {
        case "action": return "行动项"
        case "decision": return "待拍板"
        case "risk": return "风险"
        case "reply": return "待回复"
        case "fyi", "info": return "知会"
        case "bug", "issue": return "问题"
        default: return kind.isEmpty ? "事项" : kind
        }
    }

    static func localizedItemStatus(_ status: String) -> String {
        switch status.lowercased() {
        case "open": return "待办"
        case "done": return "已完成"
        case "ignored": return "已忽略"
        default: return status
        }
    }

    static func localizedPromiseStatus(_ status: String) -> String {
        switch status.lowercased() {
        case "todo", "open": return "待办"
        case "doing": return "进行中"
        case "overdue": return "已逾期"
        case "done": return "已兑现"
        case "cancelled": return "已取消"
        default: return status
        }
    }

    static func promiseStatusColor(_ status: String) -> Color {
        switch status.lowercased() {
        case "done": return .green
        case "overdue": return .red
        case "doing": return .blue
        case "cancelled": return .secondary
        default: return .orange
        }
    }

    static func dueUrgencyColor(due: String, status: String) -> Color {
        let lower = status.lowercased()
        if lower == "done" || lower == "cancelled" || lower == "ignored" {
            return .secondary
        }
        if lower == "overdue" {
            return .red
        }
        let trimmed = due.trimmingCharacters(in: .whitespacesAndNewlines)
        guard trimmed.count >= 10 else { return .secondary }
        let dayPart = String(trimmed.prefix(10))
        guard let dueDate = dayFormatter.date(from: dayPart) else { return .secondary }
        let todayStart = Calendar.current.startOfDay(for: Date())
        let days = Calendar.current.dateComponents([.day], from: todayStart, to: dueDate).day ?? 99
        if days < 0 { return .red }
        if days <= 2 { return .orange }
        return .secondary
    }

    static func shortTimestamp(_ raw: String) -> String {
        RuntimeDisplayFormatter.humanRelativeTime(raw, allowJustNow: false)
    }

    static func humanRelativeTime(_ iso: String, now: Date = Date()) -> String {
        RuntimeDisplayFormatter.humanRelativeTime(iso, now: now, allowJustNow: true)
    }

    static func humanDuration(ms: Int64) -> String {
        RuntimeDisplayFormatter.humanDuration(ms: ms)
    }

    static func humanTokenCount(_ tokens: Int) -> String {
        RuntimeDisplayFormatter.humanTokenCount(tokens)
    }

    static func humanizeSample(_ raw: String) -> String {
        RuntimeDisplayFormatter.humanizeSample(raw)
    }

    private static let dayFormatter: DateFormatter = {
        let f = DateFormatter()
        f.locale = Locale(identifier: "en_US_POSIX")
        f.dateFormat = "yyyy-MM-dd"
        return f
    }()
}

// MARK: - Reusable Direct-Entry Numeric Setting Field (No Click-Heavy Steppers)

struct NumericSettingField: View {
    let label: String
    @Binding var value: Int
    let range: ClosedRange<Int>
    let unit: String
    var width: CGFloat = 78
    var labelWidth: CGFloat? = nil
    var helpText: String? = nil

    @State private var text: String
    @FocusState private var isFocused: Bool

    init(
        label: String,
        value: Binding<Int>,
        range: ClosedRange<Int>,
        unit: String = "",
        width: CGFloat = 78,
        labelWidth: CGFloat? = nil,
        helpText: String? = nil
    ) {
        self.label = label
        self._value = value
        self.range = range
        self.unit = unit
        self.width = width
        self.labelWidth = labelWidth
        self.helpText = helpText
        self._text = State(initialValue: String(value.wrappedValue))
    }

    static func bind<T: BinaryInteger>(_ source: Binding<T>) -> Binding<Int> {
        Binding<Int>(
            get: { Int(source.wrappedValue) },
            set: { source.wrappedValue = T(max(0, $0)) }
        )
    }

    var body: some View {
        HStack(spacing: 6) {
            if !label.isEmpty {
                if let labelWidth {
                    Text(label)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .frame(width: labelWidth, alignment: .trailing)
                } else {
                    Text(label)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }
            let parsedNow = Int(text)
            let isPendingInvalid = isFocused && (text.isEmpty || (parsedNow.map { !range.contains($0) } ?? true))
            TextField("", text: $text)
                .textFieldStyle(.roundedBorder)
                .multilineTextAlignment(.trailing)
                .font(.body.monospacedDigit())
                .frame(width: width)
                .overlay {
                    if isPendingInvalid {
                        RoundedRectangle(cornerRadius: 6, style: .continuous)
                            .strokeBorder(Color.orange.opacity(0.85), lineWidth: 1)
                            .allowsHitTesting(false)
                    }
                }
                .focused($isFocused)
                .onChange(of: text) { _, newValue in
                    let digits = newValue.filter(\.isNumber)
                    if digits != newValue {
                        text = digits
                    }
                    if let parsed = Int(digits), range.contains(parsed) {
                        value = parsed
                    }
                }
                .onSubmit {
                    commitAndClamp()
                }
                .onChange(of: isFocused) { _, focused in
                    if !focused {
                        commitAndClamp()
                    }
                }
                .onChange(of: value) { _, newValue in
                    if !isFocused {
                        text = String(newValue)
                    }
                }
                .onDisappear {
                    commitAndClamp()
                }
            if !unit.isEmpty {
                Text(unit)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize()
            }
        }
        .help(helpText ?? "\(label)（范围 \(range.lowerBound)–\(range.upperBound) \(unit)）")
    }

    private func commitAndClamp() {
        let digits = text.filter(\.isNumber)
        if let parsed = Int(digits) {
            let clamped = min(max(parsed, range.lowerBound), range.upperBound)
            value = clamped
            text = String(clamped)
        } else {
            text = String(value)
        }
    }
}

struct PriorityPill: View {
    let priority: String
    var compact: Bool = false

    var body: some View {
        let color = WorkspaceTheme.priorityColor(priority)
        let label = WorkspaceTheme.localizedPriority(priority)
        Text(label)
            .font(compact ? .caption2.weight(.semibold) : .caption.weight(.semibold))
            .padding(.horizontal, compact ? 5 : 7)
            .padding(.vertical, compact ? 1.5 : 2.5)
            .background(color.opacity(0.14))
            .foregroundStyle(color)
            .clipShape(Capsule())
            .fixedSize()
            .help("优先级：\(label)")
    }
}

struct UndoToastBar: View {
    let toast: UndoToastState
    let onUndo: () -> Void
    let onDismiss: () -> Void

    var body: some View {
        HStack(spacing: 10) {
            Image(systemName: "checkmark.circle.fill")
                .foregroundStyle(.green)
                .font(.subheadline)
            Text(toast.message)
                .font(.subheadline.weight(.medium))
                .lineLimit(1)
            Spacer(minLength: 8)
            Button("撤销", action: onUndo)
                .buttonStyle(.borderedProminent)
                .controlSize(.small)
            Button(action: onDismiss) {
                Image(systemName: "xmark")
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(.secondary)
                    .frame(width: 24, height: 24)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel("关闭提示")
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 10, style: .continuous)
                .strokeBorder(Color(nsColor: .separatorColor).opacity(0.55), lineWidth: 1)
        )
        .shadow(color: .black.opacity(0.12), radius: 8, y: 3)
    }
}

enum AudioDropHelper {
    @MainActor
    static func handleProviders(
        _ providers: [NSItemProvider],
        vm: WorkbenchViewModel,
        autoTranscribe: Bool = false,
        onAutoTranscribeTriggered: (@MainActor () -> Void)? = nil
    ) -> Bool {
        let fileProviders = providers.filter {
            $0.hasItemConformingToTypeIdentifier(UTType.fileURL.identifier)
        }
        guard !fileProviders.isEmpty else { return false }

        Task {
            var collected: [URL] = []
            for provider in fileProviders {
                if let url = await loadDroppedFileURL(from: provider) {
                    collected.append(url)
                }
            }
            if !collected.isEmpty {
                vm.handleAudioFileDrop(
                    urls: collected,
                    autoTranscribe: autoTranscribe,
                    onAutoTranscribeTriggered: onAutoTranscribeTriggered
                )
            }
        }
        return true
    }

    private static func loadDroppedFileURL(from provider: NSItemProvider) async -> URL? {
        await withCheckedContinuation { continuation in
            provider.loadItem(forTypeIdentifier: UTType.fileURL.identifier, options: nil) { item, _ in
                let url: URL?
                if let data = item as? Data {
                    url = URL(dataRepresentation: data, relativeTo: nil)
                } else if let rawUrl = item as? URL {
                    url = rawUrl
                } else {
                    url = nil
                }
                continuation.resume(returning: url)
            }
        }
    }
}

// MARK: - Overview Workspace View ("今日总览")

public struct OverviewWorkspaceView: View {
    @ObservedObject var vm: WorkbenchViewModel
    @State private var selectedReportKind: ReportKind = .daily

    public init(vm: WorkbenchViewModel) {
        self.vm = vm
    }

    private var activeReport: LatestDigestDocument? {
        switch selectedReportKind {
        case .daily: return vm.latestDigest
        case .weekly: return vm.latestWeeklyReport
        case .monthly: return vm.latestMonthlyReport
        }
    }

    private var urgentOpenItems: [ItemRecord] {
        Array(
            ItemRecord.myOpenItems(
                from: vm.items,
                selfAliases: vm.config.persona.selfAliases,
                priorities: ["P0", "P1"]
            ).prefix(6)
        )
    }

    public var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 20) {
                kpiStrip
                urgentItemsCard
                digestReaderCard
            }
            .padding(20)
            .frame(maxWidth: 1040, alignment: .leading)
            .frame(maxWidth: .infinity, alignment: .topLeading)
        }
        .background(Color(nsColor: .windowBackgroundColor))
    }

    // MARK: - 4 Clickable KPI Cards

    private var kpiStrip: some View {
        LazyVGrid(
            columns: Array(repeating: GridItem(.flexible(), spacing: 12), count: 4),
            spacing: 12
        ) {
            OverviewKPICard(
                title: "紧急待办",
                value: vm.urgentP0Count,
                subtitle: vm.allUrgentP0Count > vm.urgentP0Count
                    ? "含他人跟进共 \(vm.allUrgentP0Count) 项"
                    : (vm.urgentP0Count > 0 ? "建议优先拍板" : "当前无紧急告警"),
                systemImage: "exclamationmark.octagon.fill",
                tint: vm.urgentP0Count > 0 ? .red : .secondary
            ) {
                vm.itemPriorityQuickFilter = "P0"
                vm.selectedSection = .items
            }

            OverviewKPICard(
                title: "待办事项",
                value: vm.myOpenItemsCount,
                subtitle: vm.openItemsCount > vm.myOpenItemsCount
                    ? "含他人跟进共 \(vm.openItemsCount) 项"
                    : "全部未结事项",
                systemImage: "checklist",
                tint: .blue
            ) {
                vm.openItemsWorkspaceClearingFilters()
            }

            OverviewKPICard(
                title: "待办承诺",
                value: vm.openPromisesCount,
                subtitle: "我承诺对方 / 对方承诺我",
                systemImage: "person.2.fill",
                tint: .orange
            ) {
                vm.selectedSection = .promises
            }

            OverviewKPICard(
                title: "待办发票",
                value: vm.invoiceSummary.totalActive,
                subtitle: vm.invoiceSummary.pendingSubmit > 0 ? "含 \(vm.invoiceSummary.pendingSubmit) 张待核对卡单" : "发票与报销流水",
                systemImage: "doc.text.fill",
                tint: vm.invoiceSummary.pendingSubmit > 0 ? .orange : .green
            ) {
                vm.selectedSection = .invoices
            }
        }
    }

    // MARK: - Urgent P0/P1 Quick-Action Strip

    private var urgentItemsCard: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Label("紧急与高优聚焦", systemImage: "bolt.circle.fill")
                    .font(.headline)
                    .foregroundStyle(.primary)
                Spacer()
                Button("查看全部待办") {
                    vm.openItemsWorkspaceClearingFilters()
                }
                .buttonStyle(.link)
                .font(.subheadline)
            }

            if urgentOpenItems.isEmpty {
                HStack(spacing: 10) {
                    Image(systemName: "checkmark.seal.fill")
                        .foregroundStyle(.green)
                        .font(.title3)
                    Text("当前没有待处理的紧急或高优事项，保持清爽节奏。")
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                    Spacer()
                }
                .padding(14)
                .background(Color(nsColor: .controlBackgroundColor))
                .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .strokeBorder(Color(nsColor: .separatorColor).opacity(0.45), lineWidth: 1)
                )
            } else {
                VStack(spacing: 0) {
                    ForEach(Array(urgentOpenItems.enumerated()), id: \.element.id) { index, item in
                        urgentItemRow(item)
                        if index < urgentOpenItems.count - 1 {
                            Divider()
                                .padding(.leading, 40)
                        }
                    }
                }
                .background(Color(nsColor: .controlBackgroundColor))
                .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .strokeBorder(Color(nsColor: .separatorColor).opacity(0.45), lineWidth: 1)
                )
            }
        }
    }

    private func urgentItemRow(_ item: ItemRecord) -> some View {
        let source = vm.readableSourceName(channel: item.channel, chatId: item.chatId, sourceRef: item.sourceRef)
        let meta = [item.entity, item.owner, source]
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty && $0 != "—" }
            .joined(separator: " · ")

        return HStack(spacing: 10) {
            Button {
                vm.updateItem(id: item.id, status: "done", allowUndo: true)
            } label: {
                Image(systemName: "circle")
                    .font(.system(size: 16, weight: .regular))
                    .foregroundStyle(.secondary)
                    .frame(width: 24, height: 24)
            }
            .buttonStyle(.plain)
            .help("标记完成")
            .accessibilityLabel("标记「\(item.title)」完成")

            PriorityPill(priority: item.priority, compact: true)

            VStack(alignment: .leading, spacing: 2) {
                Text(item.title)
                    .font(.subheadline.weight(.medium))
                    .lineLimit(1)
                if !meta.isEmpty {
                    Text(meta)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }
            }

            Spacer(minLength: 8)

            if let snoozeTime = item.snoozeTimeText() {
                HStack(spacing: 3) {
                    Image(systemName: "alarm")
                        .font(.caption2)
                    Text(snoozeTime)
                        .font(.caption2.monospacedDigit())
                }
                .padding(.horizontal, 6)
                .padding(.vertical, 2)
                .background(Color.orange.opacity(0.12))
                .foregroundStyle(.orange)
                .clipShape(Capsule())
                .fixedSize()
                .help("已暂缓至 \(snoozeTime)")
            }

            if !item.due.isEmpty {
                Text(item.due)
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(WorkspaceTheme.dueUrgencyColor(due: item.due, status: item.status))
            }

            Menu {
                ForEach(WorkspaceTheme.snoozePresets(), id: \.label) { preset in
                    Button(preset.label) {
                        vm.snoozeItem(id: item.id, until: preset.date)
                    }
                }
                if item.isActivelySnoozed() {
                    Divider()
                    Button("解除暂缓") {
                        vm.snoozeItem(id: item.id, until: nil)
                    }
                }
            } label: {
                Image(systemName: "alarm")
                    .font(.caption)
            }
            .menuStyle(.borderlessButton)
            .fixedSize()
            .help("暂缓提醒")
            .accessibilityLabel("暂缓「\(item.title)」")

            Button {
                vm.updateItem(id: item.id, status: "ignored", allowUndo: true)
            } label: {
                Image(systemName: "eye.slash")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            .buttonStyle(.borderless)
            .help("忽略此事项")
            .accessibilityLabel("忽略「\(item.title)」")

            Button("详情") {
                vm.selectedItemId = item.id
                vm.selectedSection = .items
            }
            .controlSize(.small)
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 9)
        .contentShape(Rectangle())
    }

    // MARK: - Built-in Report Reader (Daily / Weekly / Monthly)

    private var digestReaderCard: some View {
        let report = activeReport
        return VStack(alignment: .leading, spacing: 12) {
            HStack(alignment: .center, spacing: 10) {
                Label(selectedReportKind.title, systemImage: "newspaper.fill")
                    .font(.headline)

                Picker("报告类型", selection: $selectedReportKind) {
                    ForEach(ReportKind.allCases) { kind in
                        Text(kind.rawValue).tag(kind)
                    }
                }
                .labelsHidden()
                .pickerStyle(.segmented)
                .fixedSize()

                if let report {
                    Text(WorkspaceTheme.humanizedReportFilename(report.filename, kind: selectedReportKind))
                        .font(.caption.monospacedDigit())
                        .foregroundStyle(.secondary)
                        .padding(.horizontal, 7)
                        .padding(.vertical, 2)
                        .background(Color.secondary.opacity(0.10))
                        .clipShape(Capsule())
                        .help(report.filename)
                }
                Spacer()
                let isDigestRunning = vm.runningTasks.contains(WorkbenchTaskID.jobDigestAndHealth.rawValue)
                Button {
                    if selectedReportKind == .daily {
                        vm.regenerateDailyDigest()
                    } else {
                        vm.runInspectionNow()
                    }
                } label: {
                    Label(
                        isDigestRunning
                            ? "生成中..."
                            : (selectedReportKind == .daily ? "重新生成晨报" : "刷新\(selectedReportKind.rawValue)"),
                        systemImage: "arrow.triangle.2.circlepath"
                    )
                }
                .disabled(isDigestRunning)
                .controlSize(.small)
                .help("通过「晨报与巡检 (job_digest_and_health)」任务刷新生成")

                Button {
                    vm.openReportInFinder(report, kind: selectedReportKind)
                } label: {
                    Label("在访达中显示", systemImage: "folder")
                }
                .disabled(report == nil)
                .controlSize(.small)

                Button {
                    vm.openReportExternally(report, kind: selectedReportKind)
                } label: {
                    Label("用默认应用打开", systemImage: "arrow.up.forward.square")
                }
                .disabled(report == nil)
                .controlSize(.small)
            }

            if selectedReportKind != .daily {
                Text("说明：\(selectedReportKind.rawValue)由后台「晨报与巡检 (job_digest_and_health)」任务汇总生成。")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            if let report, !report.markdown.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                VStack(alignment: .leading, spacing: 10) {
                    if report.truncated {
                        Label("\(selectedReportKind.rawValue)正文超过 256 KB，窗口仅展示前段内容，可点击「用默认应用打开」查看完整文件。", systemImage: "info.circle")
                            .font(.caption)
                            .foregroundStyle(.orange)
                    }
                    DigestMarkdownView(markdown: report.markdown)
                        .textSelection(.enabled)
                }
                .padding(18)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(Color(nsColor: .controlBackgroundColor))
                .clipShape(RoundedRectangle(cornerRadius: 12, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 12, style: .continuous)
                        .strokeBorder(Color(nsColor: .separatorColor).opacity(0.45), lineWidth: 1)
                )
            } else {
                VStack(spacing: 10) {
                    Image(systemName: "doc.text.magnifyingglass")
                        .font(.largeTitle)
                        .foregroundStyle(.secondary)
                    Text("尚未生成\(selectedReportKind.title)")
                        .font(.headline)
                    Text(
                        selectedReportKind == .daily
                            ? "点击「重新生成晨报」或等待后台定时巡检完成后，晨报内容将直接在此呈现。"
                            : "由「晨报与巡检 (job_digest_and_health)」任务汇总生成\(selectedReportKind.rawValue)后，内容将直接在此呈现。"
                    )
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    let isDigestRunning = vm.runningTasks.contains(WorkbenchTaskID.jobDigestAndHealth.rawValue)
                    if selectedReportKind == .daily {
                        Button(isDigestRunning ? "生成中..." : "立即生成晨报") {
                            vm.regenerateDailyDigest()
                        }
                        .buttonStyle(.borderedProminent)
                        .disabled(isDigestRunning)
                        .controlSize(.regular)
                        .padding(.top, 4)
                    } else {
                        Button(isDigestRunning ? "生成中..." : "运行汇总任务") {
                            vm.runInspectionNow()
                        }
                        .buttonStyle(.bordered)
                        .disabled(isDigestRunning)
                        .controlSize(.regular)
                        .padding(.top, 4)
                        .help("触发「晨报与巡检 (job_digest_and_health)」任务")
                    }
                }
                .frame(maxWidth: .infinity)
                .padding(32)
                .background(Color(nsColor: .controlBackgroundColor))
                .clipShape(RoundedRectangle(cornerRadius: 12, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 12, style: .continuous)
                        .strokeBorder(Color(nsColor: .separatorColor).opacity(0.45), lineWidth: 1)
                )
            }
        }
    }
}

private struct OverviewKPICard: View {
    let title: String
    let value: Int
    let subtitle: String
    let systemImage: String
    let tint: Color
    let action: () -> Void

    @State private var isHovered: Bool = false

    var body: some View {
        Button(action: action) {
            VStack(alignment: .leading, spacing: 8) {
                HStack {
                    Text(title)
                        .font(.subheadline.weight(.medium))
                        .foregroundStyle(.secondary)
                    Spacer()
                    Image(systemName: systemImage)
                        .font(.subheadline)
                        .foregroundStyle(tint)
                }
                Text("\(value)")
                    .font(.system(size: 28, weight: .semibold, design: .rounded))
                    .monospacedDigit()
                    .foregroundStyle(value > 0 && tint == .red ? .red : .primary)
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

// MARK: - Native SwiftUI Daily Digest Markdown Renderer

struct DigestMarkdownView: View {
    let markdown: String

    @State private var cachedBlocks: [Block]
    @State private var cachedMarkdown: String

    init(markdown: String) {
        self.markdown = markdown
        if markdown.utf8.count <= 16_384 {
            self._cachedBlocks = State(initialValue: Self.parseBlocks(markdown))
            self._cachedMarkdown = State(initialValue: markdown)
        } else {
            self._cachedBlocks = State(initialValue: [])
            self._cachedMarkdown = State(initialValue: "")
        }
    }

    private enum ColumnAlignment: Sendable {
        case leading, center, trailing

        var horizontalAlignment: HorizontalAlignment {
            switch self {
            case .leading: return .leading
            case .center: return .center
            case .trailing: return .trailing
            }
        }

        var textAlignment: TextAlignment {
            switch self {
            case .leading: return .leading
            case .center: return .center
            case .trailing: return .trailing
            }
        }
    }

    private enum Block: Identifiable, Sendable {
        case h1(Int, AttributedString)
        case h2(Int, AttributedString)
        case h3(Int, AttributedString)
        case bullet(Int, AttributedString, Int)
        case ordered(Int, String, AttributedString, Int)
        case checkbox(Int, Bool, AttributedString, Int)
        case codeBlock(Int, String, String)
        case table(Int, [AttributedString], [[AttributedString]], [ColumnAlignment])
        case quote(Int, [AttributedString?])
        case divider(Int)
        case paragraph(Int, AttributedString)

        var id: Int {
            switch self {
            case .h1(let i, _), .h2(let i, _), .h3(let i, _),
                 .bullet(let i, _, _), .ordered(let i, _, _, _), .checkbox(let i, _, _, _),
                 .codeBlock(let i, _, _), .table(let i, _, _, _),
                 .quote(let i, _), .divider(let i), .paragraph(let i, _):
                return i
            }
        }
    }

    nonisolated private static func parseBlocks(_ markdown: String) -> [Block] {
        var result: [Block] = []
        var pendingQuote: [AttributedString?] = []
        var idx = 0

        let lines = markdown.components(separatedBy: .newlines)
        var lineIndex = 0

        func flushQuote() {
            guard !pendingQuote.isEmpty else { return }
            result.append(.quote(idx, pendingQuote))
            pendingQuote.removeAll(keepingCapacity: true)
            idx += 1
        }

        while lineIndex < lines.count {
            let raw = lines[lineIndex]
            let trimmed = raw.trimmingCharacters(in: .whitespaces)

            // Fenced code blocks (``` or ~~~)
            if let fence = codeFencePrefix(for: trimmed) {
                flushQuote()
                let language = String(trimmed.dropFirst(fence.count)).trimmingCharacters(in: .whitespaces)
                var codeLines: [String] = []
                lineIndex += 1
                while lineIndex < lines.count {
                    let candidate = lines[lineIndex]
                    let candidateTrimmed = candidate.trimmingCharacters(in: .whitespaces)
                    if candidateTrimmed.hasPrefix(fence),
                       candidateTrimmed.dropFirst(fence.count).trimmingCharacters(in: .whitespaces).isEmpty {
                        lineIndex += 1
                        break
                    }
                    codeLines.append(candidate)
                    lineIndex += 1
                }
                result.append(.codeBlock(idx, language, codeLines.joined(separator: "\n")))
                idx += 1
                continue
            }

            if trimmed.isEmpty {
                flushQuote()
                lineIndex += 1
                continue
            }

            // Markdown table: header row + delimiter row (| --- | --- |)
            if trimmed.contains("|"), lineIndex + 1 < lines.count {
                let nextTrimmed = lines[lineIndex + 1].trimmingCharacters(in: .whitespaces)
                if let alignments = parseTableDelimiterRow(nextTrimmed) {
                    flushQuote()
                    let headers = splitTableCells(trimmed)
                    let colCount = max(headers.count, alignments.count)
                    let normalizedHeaders = padCells(headers, to: colCount).map(buildInlineAttributed)
                    let normalizedAlignments = padAlignments(alignments, to: colCount)
                    var rows: [[AttributedString]] = []
                    lineIndex += 2
                    while lineIndex < lines.count {
                        let rowTrimmed = lines[lineIndex].trimmingCharacters(in: .whitespaces)
                        if rowTrimmed.isEmpty || !rowTrimmed.contains("|") {
                            break
                        }
                        rows.append(padCells(splitTableCells(rowTrimmed), to: colCount).map(buildInlineAttributed))
                        lineIndex += 1
                    }
                    result.append(.table(idx, normalizedHeaders, rows, normalizedAlignments))
                    idx += 1
                    continue
                }
            }

            if trimmed.hasPrefix(">") {
                let after = trimmed.dropFirst()
                let content = after.hasPrefix(" ") ? String(after.dropFirst()) : String(after)
                pendingQuote.append(content.isEmpty ? nil : buildInlineAttributed(content))
                lineIndex += 1
                continue
            }
            flushQuote()

            let leadingCols = raw.prefix(while: { $0 == " " || $0 == "\t" })
                .reduce(0) { $0 + ($1 == "\t" ? 4 : 1) }
            let indentLevel = min(max(leadingCols / 2, 0), 4)

            if trimmed == "---" || trimmed == "***" || trimmed == "___" {
                result.append(.divider(idx))
            } else if trimmed.hasPrefix("### ") {
                result.append(.h3(idx, buildInlineAttributed(String(trimmed.dropFirst(4)))))
            } else if trimmed.hasPrefix("## ") {
                result.append(.h2(idx, buildInlineAttributed(String(trimmed.dropFirst(3)))))
            } else if trimmed.hasPrefix("# ") {
                result.append(.h1(idx, buildInlineAttributed(String(trimmed.dropFirst(2)))))
            } else if let checkbox = parseCheckboxItem(trimmed) {
                result.append(.checkbox(idx, checkbox.checked, buildInlineAttributed(checkbox.text), indentLevel))
            } else if let ordered = parseOrderedListItem(trimmed) {
                result.append(.ordered(idx, ordered.marker, buildInlineAttributed(ordered.text), indentLevel))
            } else if trimmed.hasPrefix("- ") || trimmed.hasPrefix("* ") {
                result.append(.bullet(idx, buildInlineAttributed(String(trimmed.dropFirst(2))), indentLevel))
            } else {
                result.append(.paragraph(idx, buildInlineAttributed(trimmed)))
            }
            idx += 1
            lineIndex += 1
        }
        flushQuote()
        return result
    }

    nonisolated private static func codeFencePrefix(for trimmed: String) -> String? {
        for ch in [Character("`"), Character("~")] {
            let count = trimmed.prefix(while: { $0 == ch }).count
            if count >= 3 {
                return String(repeating: ch, count: count)
            }
        }
        return nil
    }

    nonisolated private static func parseCheckboxItem(_ trimmed: String) -> (checked: Bool, text: String)? {
        guard trimmed.hasPrefix("- ") || trimmed.hasPrefix("* ") else { return nil }
        let rest = String(trimmed.dropFirst(2))
        if rest.hasPrefix("[ ] ") || rest == "[ ]" {
            return (false, rest.count >= 4 ? String(rest.dropFirst(4)) : "")
        }
        if rest.hasPrefix("[x] ") || rest.hasPrefix("[X] ") || rest == "[x]" || rest == "[X]" {
            return (true, rest.count >= 4 ? String(rest.dropFirst(4)) : "")
        }
        return nil
    }

    nonisolated private static func parseOrderedListItem(_ trimmed: String) -> (marker: String, text: String)? {
        let digits = trimmed.prefix(while: { $0.isASCII && $0.isNumber })
        guard !digits.isEmpty else { return nil }
        let afterDigits = trimmed.dropFirst(digits.count)
        guard let delim = afterDigits.first, delim == "." || delim == ")" else { return nil }
        let afterDelim = afterDigits.dropFirst()
        guard afterDelim.first == " " else { return nil }
        return ("\(digits)\(delim)", String(afterDelim.dropFirst()))
    }

    nonisolated private static func splitTableCells(_ line: String) -> [String] {
        var trimmed = line.trimmingCharacters(in: .whitespaces)
        if trimmed.hasPrefix("|") { trimmed.removeFirst() }
        if trimmed.hasSuffix("|") && !trimmed.hasSuffix("\\|") { trimmed.removeLast() }
        var cells: [String] = []
        var current = ""
        var escaped = false
        for ch in trimmed {
            if escaped {
                current.append(ch)
                escaped = false
            } else if ch == "\\" {
                escaped = true
            } else if ch == "|" {
                cells.append(current.trimmingCharacters(in: .whitespaces))
                current = ""
            } else {
                current.append(ch)
            }
        }
        if escaped { current.append("\\") }
        cells.append(current.trimmingCharacters(in: .whitespaces))
        return cells
    }

    nonisolated private static func parseTableDelimiterRow(_ line: String) -> [ColumnAlignment]? {
        guard line.contains("|") && line.contains("-") else { return nil }
        let cells = splitTableCells(line)
        guard !cells.isEmpty else { return nil }
        var alignments: [ColumnAlignment] = []
        for cell in cells {
            guard !cell.isEmpty else { return nil }
            let startsColon = cell.hasPrefix(":")
            let endsColon = cell.hasSuffix(":")
            let inner = cell.trimmingCharacters(in: CharacterSet(charactersIn: ":"))
            guard !inner.isEmpty, inner.allSatisfy({ $0 == "-" }) else { return nil }
            if startsColon && endsColon {
                alignments.append(.center)
            } else if endsColon {
                alignments.append(.trailing)
            } else {
                alignments.append(.leading)
            }
        }
        return alignments
    }

    nonisolated private static func padCells(_ cells: [String], to count: Int) -> [String] {
        if cells.count >= count { return Array(cells.prefix(count)) }
        return cells + Array(repeating: "", count: count - cells.count)
    }

    nonisolated private static func padAlignments(_ alignments: [ColumnAlignment], to count: Int) -> [ColumnAlignment] {
        if alignments.count >= count { return Array(alignments.prefix(count)) }
        return alignments + Array(repeating: .leading, count: count - alignments.count)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            ForEach(cachedBlocks) { block in
                switch block {
                case .h1(let id, let text):
                    Text(text)
                        .font(.title2.bold())
                        .padding(.top, id == 0 ? 0 : 6)
                        .padding(.bottom, 2)
                case .h2(let id, let text):
                    VStack(alignment: .leading, spacing: 6) {
                        Text(text)
                            .font(.title3.weight(.semibold))
                            .padding(.top, id == 0 ? 0 : 12)
                        Divider()
                    }
                    .padding(.bottom, 2)
                case .h3(let id, let text):
                    HStack(spacing: 7) {
                        RoundedRectangle(cornerRadius: 1.5, style: .continuous)
                            .fill(Color.accentColor.opacity(0.75))
                            .frame(width: 3, height: 14)
                        Text(text)
                            .font(.system(size: 14, weight: .semibold))
                            .foregroundStyle(.primary)
                    }
                    .padding(.top, id == 0 ? 0 : 10)
                    .padding(.bottom, 1)
                case .bullet(_, let text, let indentLevel):
                    HStack(alignment: .firstTextBaseline, spacing: 8) {
                        Text(indentLevel > 0 ? "◦" : "•")
                            .foregroundStyle(.secondary)
                            .font(indentLevel > 0 ? .caption : .body)
                        Text(text)
                            .font(.body)
                            .lineSpacing(3.5)
                    }
                    .padding(.leading, CGFloat(indentLevel) * 16 + 8)
                case .ordered(_, let marker, let text, let indentLevel):
                    HStack(alignment: .firstTextBaseline, spacing: 7) {
                        Text(marker)
                            .font(.body.monospacedDigit())
                            .foregroundStyle(.secondary)
                            .frame(minWidth: 18, alignment: .trailing)
                        Text(text)
                            .font(.body)
                            .lineSpacing(3.5)
                    }
                    .padding(.leading, CGFloat(indentLevel) * 16 + 6)
                case .checkbox(_, let checked, let text, let indentLevel):
                    HStack(alignment: .firstTextBaseline, spacing: 7) {
                        Image(systemName: checked ? "checkmark.square.fill" : "square")
                            .font(.subheadline)
                            .foregroundStyle(checked ? .green : .secondary)
                        Text(text)
                            .font(.body)
                            .strikethrough(checked)
                            .foregroundStyle(checked ? .secondary : .primary)
                            .lineSpacing(3.5)
                    }
                    .padding(.leading, CGFloat(indentLevel) * 16 + 8)
                case .codeBlock(_, let language, let code):
                    VStack(alignment: .leading, spacing: 4) {
                        if !language.isEmpty {
                            Text(language)
                                .font(.caption2.monospaced())
                                .foregroundStyle(.secondary)
                        }
                        ScrollView(.horizontal, showsIndicators: true) {
                            Text(code)
                                .font(.system(.callout, design: .monospaced))
                                .foregroundStyle(.primary)
                                .frame(maxWidth: .infinity, alignment: .leading)
                        }
                    }
                    .padding(10)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(Color.secondary.opacity(0.08))
                    .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: 8, style: .continuous)
                            .strokeBorder(Color(nsColor: .separatorColor).opacity(0.35), lineWidth: 1)
                    )
                    .padding(.vertical, 3)
                case .table(_, let headers, let rows, let alignments):
                    ScrollView(.horizontal, showsIndicators: true) {
                        Grid(alignment: .leading, horizontalSpacing: 0, verticalSpacing: 0) {
                            GridRow {
                                ForEach(Array(headers.enumerated()), id: \.offset) { col, cell in
                                    let align = alignments[col]
                                    Text(cell)
                                        .font(.callout.weight(.semibold))
                                        .multilineTextAlignment(align.textAlignment)
                                        .frame(maxWidth: .infinity, alignment: Alignment(horizontal: align.horizontalAlignment, vertical: .center))
                                        .padding(.horizontal, 10)
                                        .padding(.vertical, 7)
                                }
                            }
                            .background(Color.secondary.opacity(0.10))

                            Divider()

                            ForEach(Array(rows.enumerated()), id: \.offset) { rowIdx, row in
                                GridRow {
                                    ForEach(Array(row.enumerated()), id: \.offset) { col, cell in
                                        let align = alignments[col]
                                        Text(cell)
                                            .font(.callout)
                                            .multilineTextAlignment(align.textAlignment)
                                            .frame(maxWidth: .infinity, alignment: Alignment(horizontal: align.horizontalAlignment, vertical: .center))
                                            .padding(.horizontal, 10)
                                            .padding(.vertical, 6)
                                    }
                                }
                                .background(rowIdx.isMultiple(of: 2) ? Color.clear : Color.secondary.opacity(0.04))
                                if rowIdx < rows.count - 1 {
                                    Divider()
                                }
                            }
                        }
                        .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: 8, style: .continuous)
                                .strokeBorder(Color(nsColor: .separatorColor).opacity(0.45), lineWidth: 1)
                        )
                    }
                    .padding(.vertical, 4)
                case .quote(_, let lines):
                    VStack(alignment: .leading, spacing: 4) {
                        ForEach(Array(lines.enumerated()), id: \.offset) { _, line in
                            if let line {
                                Text(line)
                                    .font(.callout)
                                    .foregroundStyle(.primary.opacity(0.84))
                                    .lineSpacing(3)
                            } else {
                                Spacer().frame(height: 2)
                            }
                        }
                    }
                    .padding(.vertical, 8)
                    .padding(.leading, 13)
                    .padding(.trailing, 12)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(Color.accentColor.opacity(0.06))
                    .overlay(alignment: .leading) {
                        Rectangle()
                            .fill(Color.accentColor.opacity(0.7))
                            .frame(width: 3)
                    }
                    .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
                    .padding(.vertical, 3)
                case .divider:
                    Divider()
                        .padding(.vertical, 6)
                case .paragraph(_, let text):
                    Text(text)
                        .font(.body)
                        .lineSpacing(3.5)
                }
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .task(id: markdown) {
            guard cachedMarkdown != markdown else { return }
            let source = markdown
            let parsed = await Task.detached(priority: .userInitiated) {
                Self.parseBlocks(source)
            }.value
            guard !Task.isCancelled else { return }
            cachedMarkdown = source
            cachedBlocks = parsed
        }
    }

    nonisolated static func isSafeWebURL(_ url: URL) -> Bool {
        guard let scheme = url.scheme?.lowercased(),
              scheme == "http" || scheme == "https",
              let host = url.host,
              !host.isEmpty,
              url.user == nil,
              url.password == nil else {
            return false
        }
        return true
    }

    nonisolated static func sanitizeLinks(in input: AttributedString) -> AttributedString {
        var result = input
        let unsafeRanges: [Range<AttributedString.Index>] = result.runs.compactMap { run in
            guard let url = run.link else { return nil }
            return isSafeWebURL(url) ? nil : run.range
        }
        for range in unsafeRanges {
            result[range].link = nil
        }
        return result
    }

    nonisolated private static func buildInlineAttributed(_ raw: String) -> AttributedString {
        if let attributed = try? AttributedString(
            markdown: raw,
            options: AttributedString.MarkdownParsingOptions(
                interpretedSyntax: .inlineOnlyPreservingWhitespace
            )
        ) {
            return sanitizeLinks(in: attributed)
        }
        return AttributedString(raw)
    }
}
