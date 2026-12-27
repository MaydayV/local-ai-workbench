import SwiftUI
import WorkbenchBridge

public struct ExecutionLogsView: View {
    @ObservedObject var vm: WorkbenchViewModel
    let includeInvoicesTab: Bool
    let compactHeader: Bool
    let externalSection: LogSection?

    @State private var selectedSection: LogSection = .runs
    @State private var selectedRunForDetail: AssistantRun?
    @State private var selectedPendingForDetail: PendingQueueItem?
    @State private var pendingStatusFilter: String = ""
    @State private var pendingConfirm: LogDestructiveConfirm?

    private enum LogDestructiveConfirm {
        case flushAll
        case flushOne(PendingQueueItem)
        case cancelOne(PendingQueueItem)
        case killTask(String)

        var title: String {
            switch self {
            case .flushAll: return "确定立即发送全部积压提醒？"
            case .flushOne(let item): return "确定立即发送「\(item.title)」？"
            case .cancelOne(let item): return "确定取消积压提醒「\(item.title)」？"
            case .killTask(let id):
                let name = WorkbenchTaskID(rawValue: id)?.shortName ?? id
                return "确定中止运行中的「\(name)」？"
            }
        }

        var message: String {
            switch self {
            case .flushAll, .flushOne: return "将忽略静默时段立即向飞书私聊发送提醒。"
            case .cancelOne: return "取消后该条积压提醒将不再推送。"
            case .killTask: return "将强制终止该任务当前执行。"
            }
        }

        var actionLabel: String {
            switch self {
            case .flushAll, .flushOne: return "立即发送"
            case .cancelOne: return "确认取消"
            case .killTask: return "中止任务"
            }
        }
    }

    public enum LogSection: String, CaseIterable, Identifiable {
        case runs = "执行历史"
        case pending = "静默积压队列"
        case notifications = "通知防重"

        public var id: String { rawValue }
    }

    private var visibleSections: [LogSection] {
        LogSection.allCases
    }

    private var activeSection: LogSection {
        externalSection ?? selectedSection
    }

    public init(
        vm: WorkbenchViewModel,
        includeInvoicesTab: Bool = true,
        compactHeader: Bool = false,
        externalSection: LogSection? = nil
    ) {
        self.vm = vm
        self.includeInvoicesTab = includeInvoicesTab
        self.compactHeader = compactHeader
        self.externalSection = externalSection
    }

    public var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            if externalSection == nil {
                // Top bar: section selector + badges
                HStack(spacing: 12) {
                    Picker("视图", selection: $selectedSection) {
                        ForEach(visibleSections) { section in
                            Text(sectionTitle(section)).tag(section)
                        }
                    }
                    .labelsHidden()
                    .pickerStyle(.segmented)
                    .fixedSize()

                    Spacer(minLength: 12)

                    if vm.queuedPendingCount > 0 {
                        metricBadge(title: "积压待发", value: vm.queuedPendingCount, tint: .orange)
                            .fixedSize()
                    }
                }
            } else if activeSection == .pending && vm.queuedPendingCount > 0 {
                HStack {
                    metricBadge(title: "积压待发", value: vm.queuedPendingCount, tint: .orange)
                        .fixedSize()
                    Spacer()
                }
            }

            // Live elapsed timer bar when any task is actively running
            if !vm.runningTasks.isEmpty {
                TimelineView(.periodic(from: .now, by: 1)) { context in
                    runningTasksBar(now: context.date)
                }
            }

            Group {
                switch activeSection {
                case .runs:
                    runsSection
                case .pending:
                    pendingQueueSection
                case .notifications:
                    notificationsSection
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        }
        .padding(compactHeader ? 0 : 16)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .onAppear {
            if activeSection == .notifications {
                Task { await vm.loadNotifications() }
            }
        }
        .onChange(of: activeSection) { _, newSection in
            if newSection == .notifications {
                Task { await vm.loadNotifications() }
            }
        }
        .sheet(item: $selectedRunForDetail) { run in
            RunDetailSheet(run: run, vm: vm)
        }
        .sheet(item: $selectedPendingForDetail) { item in
            PendingQueueDetailSheet(item: item, vm: vm)
        }
        .confirmationDialog(
            pendingConfirm?.title ?? "确认操作",
            isPresented: Binding(
                get: { pendingConfirm != nil },
                set: { if !$0 { pendingConfirm = nil } }
            ),
            titleVisibility: .visible
        ) {
            if let action = pendingConfirm {
                Button(action.actionLabel, role: .destructive) {
                    pendingConfirm = nil
                    switch action {
                    case .flushAll:
                        vm.flushPendingQueue(itemId: nil, force: true)
                    case .flushOne(let item):
                        vm.flushPendingQueue(itemId: item.id, force: true)
                    case .cancelOne(let item):
                        vm.cancelPendingQueueItem(item)
                    case .killTask(let id):
                        vm.killTask(id)
                    }
                }
            }
            Button("返回", role: .cancel) { pendingConfirm = nil }
        } message: {
            Text(pendingConfirm?.message ?? "")
        }
    }

    private func sectionTitle(_ section: LogSection) -> String {
        switch section {
        case .runs:
            return "执行历史"
        case .pending:
            return vm.queuedPendingCount > 0 ? "静默积压 (\(vm.queuedPendingCount))" : "静默积压"
        case .notifications:
            return "通知防重"
        }
    }

    private func metricBadge(title: String, value: Int, tint: Color) -> some View {
        HStack(spacing: 4) {
            Text(title)
                .font(.caption2)
                .foregroundStyle(.secondary)
            Text("\(value)")
                .font(.caption.bold())
                .foregroundStyle(tint)
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 3)
        .background(tint.opacity(0.10))
        .clipShape(Capsule())
    }

    @ViewBuilder
    private func runningTasksBar(now: Date) -> some View {
        HStack(spacing: 10) {
            ProgressView()
                .controlSize(.small)
            Text("运行中任务:")
                .font(.caption.bold())
            ForEach(Array(vm.runningTasks).sorted(), id: \.self) { taskId in
                HStack(spacing: 6) {
                    Text(WorkbenchTaskID(rawValue: taskId)?.shortName ?? taskId)
                        .font(.caption.bold())
                    Text(vm.elapsedDurationText(for: taskId, at: now))
                        .font(.system(.caption, design: .monospaced))
                        .foregroundStyle(.blue)
                    Button("中止") {
                        pendingConfirm = .killTask(taskId)
                    }
                    .font(.caption2)
                    .tint(.red)
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 3)
                .background(Color.blue.opacity(0.10))
                .clipShape(Capsule())
            }
            Spacer()
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 6)
        .background(Color.blue.opacity(0.06))
        .clipShape(RoundedRectangle(cornerRadius: 8))
    }

    // MARK: - Runs Section

    private var runsSection: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 12) {
                Picker("通道", selection: $vm.filterTaskId) {
                    Text("全部通道").tag("")
                    ForEach(WorkbenchTaskID.allCases) { task in
                        Text(task.shortName).tag(task.rawValue)
                    }
                }
                .frame(width: 190)
                .onChange(of: vm.filterTaskId) { _, _ in
                    vm.runsPage = 0
                    Task { await vm.loadFilteredRuns() }
                }

                Picker("状态", selection: $vm.filterRunStatus) {
                    Text("全部状态").tag("")
                    Text("正常").tag("ok")
                    Text("部分成功").tag("partial")
                    Text("失败").tag("fail")
                    Text("仅预览").tag("dry_run")
                    Text("已跳过").tag("skipped")
                }
                .frame(width: 150)
                .onChange(of: vm.filterRunStatus) { _, _ in
                    vm.runsPage = 0
                    Task { await vm.loadFilteredRuns() }
                }

                Spacer()

                HStack(spacing: 8) {
                    Button("上一页") {
                        if vm.runsPage > 0 {
                            vm.runsPage -= 1
                            Task { await vm.loadFilteredRuns() }
                        }
                    }
                    .disabled(vm.runsPage == 0)

                    Text("第 \(vm.runsPage + 1) 页 (每页 \(vm.logsPageSize) 条)")
                        .font(.caption)
                        .foregroundStyle(.secondary)

                    Button("下一页") {
                        vm.runsPage += 1
                        Task { await vm.loadFilteredRuns() }
                    }
                    .disabled(vm.runs.count < vm.logsPageSize)
                }
            }

            if vm.runs.isEmpty {
                ContentUnavailableView(
                    "暂无执行记录",
                    systemImage: "clock.arrow.circlepath",
                    description: Text("任务运行后的耗时、抓取量与状态将汇总显示于此。")
                )
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                List(vm.runs) { run in
                    HStack(spacing: 12) {
                        statusBadge(run.status)
                        VStack(alignment: .leading, spacing: 3) {
                            HStack(spacing: 8) {
                                Text(WorkbenchTaskID(rawValue: run.taskId)?.shortName ?? run.taskId)
                                    .font(.headline)
                                Text("耗时 \(WorkspaceTheme.humanDuration(ms: run.durationMs))")
                                    .font(.caption.monospacedDigit())
                                    .foregroundStyle(.secondary)
                                if run.exitCode != 0 {
                                    Text("错误码 \(run.exitCode)")
                                        .font(.caption2.monospacedDigit())
                                        .foregroundStyle(.red)
                                }
                            }
                            Text(runSubtitleLine(run))
                                .font(.caption)
                                .foregroundStyle(.secondary)
                                .lineLimit(1)
                            Text("抓取 \(run.fetchedCount) · 新增 \(run.insertedCount) · \(ExecutionLogsView.skippedLabel(taskId: run.taskId, count: run.skippedCount)) · 隐私保护 \(run.redactedCount) · 模型次数 \(run.llmCalls) 次（\(WorkspaceTheme.humanTokenCount(run.estTokens))）")
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                            if !run.errorSummary.isEmpty {
                                Text("错误提示：\(RuntimeDisplayFormatter.humanizeError(run.errorSummary, chatNames: vm.chatNameLookup))")
                                    .font(.caption)
                                    .foregroundStyle(.red)
                                    .lineLimit(1)
                            }
                        }
                        Spacer()
                        Button("详情") {
                            selectedRunForDetail = run
                        }
                        Button("重试") {
                            vm.runTask(run.taskId, dryRun: vm.config.tasks[run.taskId]?.dryRun)
                        }
                        Button("复制诊断") {
                            vm.copyRedactedDiagnostics(run: run)
                        }
                    }
                    .padding(.vertical, 3)
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    // MARK: - Pending Queue Section

    private var pendingQueueSection: some View {
        let filtered = vm.pendingQueue.filter { item in
            pendingStatusFilter.isEmpty || item.status == pendingStatusFilter
        }
        return VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 10) {
                Picker("状态", selection: $pendingStatusFilter) {
                    Text(vm.pendingQueue.count < vm.queuedPendingCount ? "已加载 \(vm.pendingQueue.count) / 共 \(vm.queuedPendingCount)" : "全部 (\(vm.pendingQueue.count))").tag("")
                    Text("待发送 (\(vm.queuedPendingCount))").tag("queued")
                    Text("已发送").tag("flushed")
                    Text("已取消").tag("cancelled")
                }
                .frame(width: 190)

                Spacer()

                Button("全部立即发送") {
                    pendingConfirm = .flushAll
                }
                .disabled(vm.isFlushingQueue || vm.queuedPendingCount == 0)
            }

            if filtered.isEmpty {
                ContentUnavailableView(
                    "当前无积压通知",
                    systemImage: "tray",
                    description: Text("静默窗口内延迟推送的提醒会暂存在此队列。")
                )
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                List(filtered) { item in
                    let summary = RuntimeDisplayFormatter.extractPayloadSummary(item.payloadJson)
                    let shortTime = RuntimeDisplayFormatter.formatShortTimestamp(item.availableAfter)
                    HStack(spacing: 10) {
                        statusBadge(item.status)
                        VStack(alignment: .leading, spacing: 3) {
                            Text("[\(item.priority)] \(item.title)")
                                .font(.headline)
                            Text("预计发送：\(shortTime)")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                            if !summary.isEmpty {
                                Text(summary)
                                    .font(.caption2)
                                    .foregroundStyle(.secondary)
                                    .lineLimit(2)
                            }
                        }
                        Spacer()
                        Button("查看") {
                            selectedPendingForDetail = item
                        }
                        if item.status == "queued" {
                            Button("立即发送") {
                                pendingConfirm = .flushOne(item)
                            }
                            .disabled(vm.isFlushingQueue)
                            Button("取消", role: .destructive) {
                                pendingConfirm = .cancelOne(item)
                            }
                        }
                    }
                    .padding(.vertical, 3)
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    // MARK: - Invoice Jobs Section (Yuan-Formatted Amounts)

    private var invoicesSection: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 12) {
                Text("共 \(vm.invoiceJobs.count) 条发票流水（金额按原币种显示）")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Spacer()
            }

            if vm.invoiceJobs.isEmpty {
                ContentUnavailableView(
                    "暂无发票记录",
                    systemImage: "doc.text",
                    description: Text("发票流水线运行后的解析与审批状态将汇总显示于此。")
                )
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                List(vm.invoiceJobs) { job in
                    HStack(spacing: 10) {
                        statusBadge(job.status)
                        VStack(alignment: .leading, spacing: 3) {
                            HStack(spacing: 8) {
                                Text("单据 #\(job.id) · \(job.expenseType.isEmpty ? "待分类" : job.expenseType)")
                                    .font(.headline)
                                Text(WorkbenchViewModel.formatYuan(job.amountCents, currency: job.currency))
                                    .font(.subheadline.bold())
                                    .foregroundStyle(.primary)
                            }
                            Text("销方: \(job.sellerName.isEmpty ? "—" : job.sellerName) | 发票号: \(job.invoiceNumber.isEmpty ? "—" : job.invoiceNumber) | 日期: \(job.invoiceDate.isEmpty ? "—" : job.invoiceDate)")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                            if !job.approvalInstanceCode.isEmpty {
                                Text("审批单号: \(job.approvalInstanceCode)")
                                    .font(.caption2)
                                    .foregroundStyle(.green)
                            }
                            if !job.errorMsg.isEmpty {
                                Text("状态说明: \(job.errorMsg)")
                                    .font(.caption2)
                                    .foregroundStyle(.orange)
                                    .lineLimit(2)
                            }
                        }
                        Spacer()
                    }
                    .padding(.vertical, 3)
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    // MARK: - Notifications Section

    @ViewBuilder
    private var notificationsSection: some View {
        if vm.notifications.isEmpty {
            ContentUnavailableView(
                "暂无通知记录",
                systemImage: "bell.slash",
                description: Text("已发送或经去重拦截的飞书与系统通知会记录在此。")
            )
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        } else {
            List(vm.notifications) { item in
                HStack {
                    statusBadge(item.status)
                    VStack(alignment: .leading, spacing: 3) {
                        HStack {
                            Text("[\(item.priority)] \(item.title)")
                                .font(.headline)
                            Text(localizedChannel(item.channel))
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        Text("去重键: \(item.dedupKey) | 消息编号: \(item.openMessageId.isEmpty ? "—" : item.openMessageId)")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                        Text(item.bodySummary)
                            .font(.caption)
                            .lineLimit(2)
                    }
                    Spacer()
                    Text(item.updatedAt)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
                .padding(.vertical, 3)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
    }

    private func runSubtitleLine(_ run: AssistantRun) -> String {
        let timeStr = WorkspaceTheme.humanRelativeTime(run.startedAt)
        let firstLine = run.coverageRange
            .components(separatedBy: .newlines)
            .first?
            .trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        if firstLine.isEmpty || firstLine == "—" {
            return timeStr
        }
        return "\(timeStr) · \(WorkspaceTheme.humanizeSample(firstLine))"
    }

    static func skippedLabel(taskId: String, count: Int, verbose: Bool = false) -> String {
        switch taskId {
        case "collect_wechat", "collect_whatsapp", "collect_feishu", "collect_dev":
            return verbose ? "已存在跳过 \(count)（历史已入库去重）" : "已存在跳过 \(count)"
        case "pipeline_invoice", "pipeline_voice":
            return verbose ? "跳过 \(count)（已处理/重复或非目标文件）" : "跳过 \(count)"
        default:
            return "跳过 \(count)"
        }
    }

    private func localizedChannel(_ raw: String) -> String {
        switch raw.lowercased() {
        case "feishu", "lark": return "飞书"
        case "feishu_mail": return "飞书邮件"
        case "feishu_task": return "飞书任务"
        case "feishu_calendar": return "飞书日历"
        case "macos", "local": return "系统通知"
        case "wechat": return "微信"
        case "whatsapp": return "WhatsApp"
        case "digest": return "晨报与摘要"
        case "mdm": return "MDM 监控"
        case "github", "dev", "git": return "研发与 Git"
        case "invoice": return "发票报销"
        case "voice": return "录音纪要"
        case "persona": return "AI 分身"
        default: return raw
        }
    }

    static func localizedStatus(_ status: String) -> String {
        switch status {
        case "ok": return "正常"
        case "partial": return "部分成功"
        case "degraded": return "降级完成"
        case "fail", "failed", "error": return "失败"
        case "sending": return "发送中"
        case "dry_run": return "仅预览"
        case "skipped": return "已跳过"
        case "queued": return "待发送"
        case "flushed": return "已发送"
        case "cancelled": return "已取消"
        case "sent": return "已发送"
        case "uncertain": return "状态待核对"
        case "uncertain_timeout": return "待确认(超时)"
        case "card_sent": return "待确认"
        case "classified_pending": return "待归类"
        case "archived_excel": return "已入台账"
        case "pending_submit": return "待核对卡单"
        case "submitted": return "已提审批"
        case "approved": return "已通过"
        case "rejected": return "已驳回"
        case "ignored": return "已忽略"
        default: return status
        }
    }

    static func statusBadgeView(_ status: String) -> some View {
        let color: Color
        switch status {
        case "ok", "sent", "flushed", "submitted", "approved", "archived_excel":
            color = .green
        case "fail", "failed", "error", "rejected":
            color = .red
        case "sending":
            color = .blue
        case "dry_run", "queued", "partial", "degraded", "pending_submit", "card_sent", "classified_pending", "uncertain", "uncertain_timeout":
            color = .orange
        default:
            color = .secondary
        }
        return Text(Self.localizedStatus(status))
            .font(.caption.bold())
            .padding(.horizontal, 8)
            .padding(.vertical, 3)
            .background(color.opacity(0.15))
            .foregroundStyle(color)
            .clipShape(Capsule())
    }

    private func statusBadge(_ status: String) -> some View {
        Self.statusBadgeView(status)
    }
}

private struct RunDetailSheet: View {
    let run: AssistantRun
    @ObservedObject var vm: WorkbenchViewModel
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text("运行记录 #\(run.id) — \(WorkbenchTaskID(rawValue: run.taskId)?.shortName ?? run.taskId)")
                    .font(.title3.bold())
                Spacer()
                Button("复制脱敏诊断摘要") {
                    vm.copyRedactedDiagnostics(run: run)
                }
                Button("关闭") { dismiss() }
            }
            Divider()
            Group {
                Text("状态：\(ExecutionLogsView.localizedStatus(run.status))" + (run.exitCode != 0 ? "（错误码 \(run.exitCode)）" : ""))
                Text("时间：\(RuntimeDisplayFormatter.formatShortTimestamp(run.startedAt)) → \(RuntimeDisplayFormatter.formatShortTimestamp(run.finishedAt))（耗时 \(WorkspaceTheme.humanDuration(ms: run.durationMs))）")
                if !run.coverageRange.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    let humanizedCoverage = run.coverageRange
                        .components(separatedBy: .newlines)
                        .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
                        .filter { !$0.isEmpty }
                        .map { WorkspaceTheme.humanizeSample($0) }
                        .joined(separator: "\n")
                    ScrollView {
                        Text("覆盖范围：\(humanizedCoverage)")
                            .textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    .frame(maxHeight: 110)
                }
                Text("统计：抓取 \(run.fetchedCount) · 新增 \(run.insertedCount) · \(ExecutionLogsView.skippedLabel(taskId: run.taskId, count: run.skippedCount, verbose: true)) · 隐私保护 \(run.redactedCount)")
                Text("模型次数：\(run.llmCalls) 次（\(WorkspaceTheme.humanTokenCount(run.estTokens))）")
            }
            .font(.subheadline)

            Text("已脱敏报错详情:")
                .font(.headline)
            ScrollView {
                let humanizedErr = RuntimeDisplayFormatter.humanizeError(run.errorSummary, chatNames: vm.chatNameLookup)
                VStack(alignment: .leading, spacing: 6) {
                    Text(run.errorSummary.isEmpty ? "(无报错)" : humanizedErr)
                        .font(.system(.body, design: .monospaced))
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                    if !run.errorSummary.isEmpty && humanizedErr != run.errorSummary {
                        Text("原始诊断：\(run.errorSummary)")
                            .font(.caption2.monospaced())
                            .foregroundStyle(.secondary)
                            .textSelection(.enabled)
                    }
                }
            }
            .padding(8)
            .background(Color.secondary.opacity(0.08))
            .clipShape(RoundedRectangle(cornerRadius: 6))
        }
        .padding()
        .frame(width: 620, height: 420)
    }
}

private struct PendingQueueDetailSheet: View {
    let item: PendingQueueItem
    @ObservedObject var vm: WorkbenchViewModel
    @Environment(\.dismiss) private var dismiss
    @State private var showTechDiagnostics: Bool = false
    @State private var pendingAction: PendingAction?

    private enum PendingAction {
        case flush
        case cancel
    }

    var body: some View {
        let summary = RuntimeDisplayFormatter.extractPayloadSummary(item.payloadJson)
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text("积压提醒 #\(item.id) · [\(item.priority)] \(item.title)")
                    .font(.title3.bold())
                Spacer()
                Button("关闭") { dismiss() }
            }
            Divider()
            Group {
                Text("状态：\(ExecutionLogsView.localizedStatus(item.status))")
                Text("预计发送：\(RuntimeDisplayFormatter.formatShortTimestamp(item.availableAfter))")
                Text("创建时间：\(RuntimeDisplayFormatter.formatShortTimestamp(item.createdAt)) · 更新时间：\(RuntimeDisplayFormatter.formatShortTimestamp(item.updatedAt))")
            }
            .font(.caption)

            if !summary.isEmpty {
                VStack(alignment: .leading, spacing: 6) {
                    Text("提醒摘要")
                        .font(.headline)
                    ScrollView {
                        Text(summary)
                            .font(.body)
                            .textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    .padding(10)
                    .frame(maxHeight: 160)
                    .background(Color.secondary.opacity(0.06))
                    .clipShape(RoundedRectangle(cornerRadius: 8))
                }
            }

            DisclosureGroup("技术诊断", isExpanded: $showTechDiagnostics) {
                VStack(alignment: .leading, spacing: 6) {
                    Text("去重键：\(item.dedupKey)")
                        .font(.caption2.monospaced())
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                    ScrollView {
                        Text(prettyJson(RuntimeDisplayFormatter.redactForClipboard(item.payloadJson)))
                            .font(.system(.caption, design: .monospaced))
                            .textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    .padding(8)
                    .frame(maxHeight: 140)
                    .background(Color.secondary.opacity(0.08))
                    .clipShape(RoundedRectangle(cornerRadius: 6))
                }
                .padding(.top, 4)
            }
            .font(.caption.weight(.medium))

            Spacer(minLength: 0)

            HStack {
                Button("复制脱敏载荷") {
                    vm.copyTextToClipboard(
                        WorkbenchViewModel.redactForClipboard(item.payloadJson),
                        notice: "已复制脱敏载荷"
                    )
                }
                Spacer()
                if item.status == "queued" {
                    Button("取消该项", role: .destructive) {
                        pendingAction = .cancel
                    }
                    Button("立即发送该条") {
                        pendingAction = .flush
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(vm.isFlushingQueue)
                }
            }
        }
        .padding()
        .frame(width: 640, height: 420)
        .confirmationDialog(
            pendingAction == .flush ? "确定立即发送该条积压提醒？" : "确定取消该条积压提醒？",
            isPresented: Binding(
                get: { pendingAction != nil },
                set: { if !$0 { pendingAction = nil } }
            ),
            titleVisibility: .visible
        ) {
            if let action = pendingAction {
                Button(action == .flush ? "立即发送" : "确认取消", role: .destructive) {
                    pendingAction = nil
                    switch action {
                    case .flush:
                        vm.flushPendingQueue(itemId: item.id, force: true)
                    case .cancel:
                        vm.cancelPendingQueueItem(item)
                    }
                    dismiss()
                }
            }
            Button("返回", role: .cancel) { pendingAction = nil }
        } message: {
            Text(pendingAction == .flush ? "将忽略静默时段立即发送到飞书私聊。" : "取消后该提醒将不再发送。")
        }
    }

    private func prettyJson(_ raw: String) -> String {
        guard let data = raw.data(using: .utf8),
              let obj = try? JSONSerialization.jsonObject(with: data),
              let pretty = try? JSONSerialization.data(withJSONObject: obj, options: [.prettyPrinted, .sortedKeys]),
              let str = String(data: pretty, encoding: .utf8) else {
            return raw
        }
        return str
    }
}
