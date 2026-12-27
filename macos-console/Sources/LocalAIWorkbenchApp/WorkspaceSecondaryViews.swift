import SwiftUI
import UniformTypeIdentifiers
import WorkbenchBridge

// MARK: - 1. Recurring Issues Workspace View ("复发问题")

public struct RecurringIssuesWorkspaceView: View {
    @ObservedObject var vm: WorkbenchViewModel

    @State private var searchText: String = ""
    @State private var bucketFilter: String = ""
    @State private var fixDrafts: [Int64: String] = [:]
    @State private var recentlySavedIds: Set<Int64> = []
    @State private var savedBadgeTokens: [Int64: UUID] = [:]
    @State private var issuePendingDelete: RecurringIssueRecord?

    public init(vm: WorkbenchViewModel) {
        self.vm = vm
    }

    private var availableBuckets: [String] {
        let set = Set(
            vm.recurringIssues
                .map { $0.bucket.trimmingCharacters(in: .whitespacesAndNewlines) }
                .filter { !$0.isEmpty }
        )
        return set.sorted { $0.localizedCompare($1) == .orderedAscending }
    }

    private var filteredIssues: [RecurringIssueRecord] {
        let query = searchText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return vm.recurringIssues.filter { issue in
            if !bucketFilter.isEmpty && issue.bucket.trimmingCharacters(in: .whitespacesAndNewlines) != bucketFilter {
                return false
            }
            if query.isEmpty { return true }
            let source = vm.readableSourceName(channel: "", chatId: "", sourceRef: issue.sourceRef).lowercased()
            return issue.modelOrVendor.lowercased().contains(query)
                || issue.symptom.lowercased().contains(query)
                || issue.rootCauseOrFix.lowercased().contains(query)
                || issue.bucket.lowercased().contains(query)
                || source.contains(query)
        }
    }

    public var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                // Top filter bar
                HStack(spacing: 10) {
                    HStack(spacing: 6) {
                        Image(systemName: "magnifyingglass")
                            .foregroundStyle(.secondary)
                        TextField("搜索型号、供应商、现象或对策...", text: $searchText)
                            .textFieldStyle(.plain)
                        if !searchText.isEmpty {
                            Button {
                                searchText = ""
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

                    Picker("分类", selection: $bucketFilter) {
                        Text("全部分类").tag("")
                        ForEach(availableBuckets, id: \.self) { bucket in
                            Text(bucket).tag(bucket)
                        }
                    }
                    .labelsHidden()
                    .frame(width: 150)

                    Spacer()

                    Text("共 \(filteredIssues.count) 类复发问题")
                        .font(.caption.monospacedDigit())
                        .foregroundStyle(.secondary)
                }

                // Info banner
                HStack(spacing: 8) {
                    Image(systemName: "info.circle")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Text("这里沉淀研发与交付中反复踩过的坑与标准对策：AI 后续遇到同类问题会自动参考这里保存的方案，并汇总进周报与月报。误识别或不属于你的记录可直接删除。")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                    Spacer(minLength: 0)
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 8)
                .background(Color(nsColor: .controlBackgroundColor).opacity(0.65))
                .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .strokeBorder(Color(nsColor: .separatorColor).opacity(0.35), lineWidth: 1)
                )

                if filteredIssues.isEmpty {
                    ContentUnavailableView(
                        "暂无复发问题记录",
                        systemImage: "arrow.triangle.2.circlepath.circle",
                        description: Text("同一产品型号或供应商反复出现的问题会自动聚合计数，便于沉淀根因与永久对策。")
                    )
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 48)
                } else {
                    LazyVStack(alignment: .leading, spacing: 12) {
                        ForEach(filteredIssues) { issue in
                            issueCard(issue)
                        }
                    }
                }
            }
            .padding(20)
            .frame(maxWidth: 1040, alignment: .leading)
            .frame(maxWidth: .infinity, alignment: .topLeading)
        }
        .background(Color(nsColor: .windowBackgroundColor))
        .confirmationDialog(
            "确认删除这条复发问题？",
            isPresented: Binding(
                get: { issuePendingDelete != nil },
                set: { if !$0 { issuePendingDelete = nil } }
            ),
            titleVisibility: .visible,
            presenting: issuePendingDelete
        ) { target in
            Button("删除", role: .destructive) {
                let targetId = target.id
                issuePendingDelete = nil
                vm.deleteRecurringIssue(id: targetId) { ok in
                    if ok {
                        fixDrafts.removeValue(forKey: targetId)
                    }
                }
            }
            Button("取消", role: .cancel) {
                issuePendingDelete = nil
            }
        } message: { target in
            Text("删除「\(target.modelOrVendor.isEmpty ? "该记录" : target.modelOrVendor)」后无法撤销；误识别或非本人职责的记录可放心清理。")
        }
    }

    private func issueCard(_ issue: RecurringIssueRecord) -> some View {
        let countTint: Color = issue.occurrenceCount >= 5 ? .red : (issue.occurrenceCount >= 3 ? .orange : .blue)
        let source = vm.readableSourceName(channel: "", chatId: "", sourceRef: issue.sourceRef)
        let draftBinding = Binding<String>(
            get: { fixDrafts[issue.id] ?? issue.rootCauseOrFix },
            set: { fixDrafts[issue.id] = $0 }
        )
        let currentDraft = fixDrafts[issue.id] ?? issue.rootCauseOrFix
        let normalizedDraft = WorkbenchViewModel.normalizeResolutionNote(currentDraft)
        let normalizedSaved = WorkbenchViewModel.normalizeResolutionNote(issue.rootCauseOrFix)
        let isDirty = normalizedDraft != normalizedSaved

        return VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .center, spacing: 8) {
                Text("出现 \(issue.occurrenceCount) 次")
                    .font(.caption.weight(.semibold).monospacedDigit())
                    .padding(.horizontal, 8)
                    .padding(.vertical, 3)
                    .background(countTint.opacity(0.15))
                    .foregroundStyle(countTint)
                    .clipShape(Capsule())
                    .fixedSize()

                if !issue.bucket.isEmpty {
                    Text(issue.bucket)
                        .font(.caption.weight(.medium))
                        .padding(.horizontal, 8)
                        .padding(.vertical, 3)
                        .background(Color.secondary.opacity(0.12))
                        .foregroundStyle(.secondary)
                        .clipShape(Capsule())
                        .fixedSize()
                }

                Text(issue.modelOrVendor.isEmpty ? "未归类对象" : issue.modelOrVendor)
                    .font(.headline)
                    .lineLimit(1)

                Spacer(minLength: 8)

                if source != "—" {
                    Text(source)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }

                if !issue.lastSeenAt.isEmpty {
                    Text("最近：\(WorkspaceTheme.shortTimestamp(issue.lastSeenAt))")
                        .font(.caption.monospacedDigit())
                        .foregroundStyle(.tertiary)
                        .fixedSize()
                }
            }

            Text(issue.symptom)
                .font(.body)
                .lineSpacing(3)
                .textSelection(.enabled)
                .frame(maxWidth: .infinity, alignment: .leading)

            Divider()

            VStack(alignment: .leading, spacing: 6) {
                HStack {
                    Label("根因与对策", systemImage: "wrench.and.screwdriver")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.secondary)
                    if isDirty {
                        Text("未保存更改")
                            .font(.caption2.weight(.medium))
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(Color.orange.opacity(0.14))
                            .foregroundStyle(.orange)
                            .clipShape(Capsule())
                    } else if recentlySavedIds.contains(issue.id) {
                        Text("已更新")
                            .font(.caption2.weight(.medium))
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(Color.green.opacity(0.14))
                            .foregroundStyle(.green)
                            .clipShape(Capsule())
                    } else if !normalizedSaved.isEmpty {
                        Text("已保存 · 可编辑")
                            .font(.caption2)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(Color.secondary.opacity(0.12))
                            .foregroundStyle(.secondary)
                            .clipShape(Capsule())
                    } else {
                        Text("待补充对策")
                            .font(.caption2)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(Color.blue.opacity(0.10))
                            .foregroundStyle(.blue)
                            .clipShape(Capsule())
                    }
                    Spacer()
                    if isDirty {
                        Button("重置") {
                            fixDrafts[issue.id] = issue.rootCauseOrFix
                        }
                        .controlSize(.small)
                    }
                    if isDirty {
                        Button("保存对策") {
                            let submittedRaw = currentDraft
                            let targetId = issue.id
                            vm.updateRecurringIssue(id: targetId, rootCauseOrFix: submittedRaw) { succeeded in
                                if succeeded, fixDrafts[targetId] == submittedRaw {
                                    fixDrafts.removeValue(forKey: targetId)
                                    recentlySavedIds.insert(targetId)
                                    let token = UUID()
                                    savedBadgeTokens[targetId] = token
                                    Task { @MainActor in
                                        try? await Task.sleep(for: .seconds(3))
                                        if savedBadgeTokens[targetId] == token {
                                            recentlySavedIds.remove(targetId)
                                            savedBadgeTokens.removeValue(forKey: targetId)
                                        }
                                    }
                                }
                            }
                        }
                        .buttonStyle(.borderedProminent)
                        .controlSize(.small)
                    } else {
                        Button("保存对策") {}
                            .buttonStyle(.bordered)
                            .controlSize(.small)
                            .disabled(true)
                    }

                    Button(role: .destructive) {
                        issuePendingDelete = issue
                    } label: {
                        Image(systemName: "trash")
                    }
                    .controlSize(.small)
                    .help("删除这条复发问题")
                    .accessibilityLabel("删除复发问题")
                }

                // Fixed-height TextEditor avoids vertical TextField layout churn under macOS 26 NavigationSplitView.
                ZStack(alignment: .topLeading) {
                    TextEditor(text: draftBinding)
                        .font(.body)
                        .scrollContentBackground(.hidden)
                        .padding(6)
                        .frame(minHeight: 62, maxHeight: 110)
                        .background(Color(nsColor: .textBackgroundColor))
                        .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: 8, style: .continuous)
                                .strokeBorder(Color(nsColor: .separatorColor).opacity(0.6), lineWidth: 1)
                        )
                    if currentDraft.isEmpty {
                        Text("填写已定位的根因、规避措施或永久修复方案...")
                            .font(.caption)
                            .foregroundStyle(.tertiary)
                            .padding(.horizontal, 11)
                            .padding(.vertical, 10)
                            .allowsHitTesting(false)
                    }
                }
            }
        }
        .padding(14)
        .background(Color(nsColor: .controlBackgroundColor))
        .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 10, style: .continuous)
                .strokeBorder(Color(nsColor: .separatorColor).opacity(0.45), lineWidth: 1)
        )
    }
}

// MARK: - Shared Capsule Status Badge

private func unifiedStatusCapsule(_ status: String) -> some View {
    let color: Color
    switch status {
    case "ok", "sent", "flushed", "submitted", "approved", "archived_excel":
        color = .green
    case "fail", "failed", "rejected", "error":
        color = .red
    case "dry_run", "queued", "partial", "pending_submit", "card_sent", "classified_pending", "uncertain", "uncertain_timeout", "degraded":
        color = .orange
    default:
        color = .secondary
    }
    return Text(ExecutionLogsView.localizedStatus(status))
        .font(.caption2.bold())
        .padding(.horizontal, 7)
        .padding(.vertical, 3)
        .background(color.opacity(0.14))
        .foregroundStyle(color)
        .clipShape(Capsule())
        .fixedSize()
}

// MARK: - 2. Invoices Workspace View ("发票报销")

public struct InvoicesWorkspaceView: View {
    @ObservedObject var vm: WorkbenchViewModel

    @State private var invoiceStatusFilter: InvoiceFilter = .all
    @State private var searchText: String = ""
    @State private var displayLimit: Int = 40
    @State private var selectedInvoice: InvoiceJobRecord?
    @State private var showInvoiceUnlockSheet: Bool = false

    enum InvoiceFilter: String, CaseIterable, Identifiable {
        case all = "全部"
        case active = "待处理"
        case submitted = "已提审批"
        case completed = "已完成"
        case exception = "异常/忽略"

        var id: String { rawValue }
    }

    public init(vm: WorkbenchViewModel) {
        self.vm = vm
    }

    private var filteredInvoices: [InvoiceJobRecord] {
        let query = searchText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return vm.invoiceJobs.filter { job in
            switch invoiceStatusFilter {
            case .all: break
            case .active:
                guard ["classified_pending", "card_sent", "archived_excel", "pending_submit"].contains(job.status) else { return false }
            case .submitted:
                guard job.status == "submitted" else { return false }
            case .completed:
                guard job.status == "approved" else { return false }
            case .exception:
                guard ["rejected", "error", "ignored"].contains(job.status) else { return false }
            }
            if query.isEmpty { return true }
            return "#\(job.id)".contains(query)
                || String(job.id).contains(query)
                || job.invoiceNumber.lowercased().contains(query)
                || job.invoiceCode.lowercased().contains(query)
                || job.sellerName.lowercased().contains(query)
                || job.buyerName.lowercased().contains(query)
                || job.expenseType.lowercased().contains(query)
                || job.expenseContent.lowercased().contains(query)
                || job.approvalInstanceCode.lowercased().contains(query)
                || job.errorMsg.lowercased().contains(query)
        }
    }

    public var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 20) {
                invoiceQueueSection
            }
            .padding(20)
            .frame(maxWidth: 1040, alignment: .leading)
            .frame(maxWidth: .infinity, alignment: .topLeading)
        }
        .background(Color(nsColor: .windowBackgroundColor))
        .onChange(of: invoiceStatusFilter) { _, _ in displayLimit = 40 }
        .onChange(of: searchText) { _, _ in displayLimit = 40 }
        .sheet(isPresented: $showInvoiceUnlockSheet) {
            InvoiceUnlockModalView(vm: vm)
        }
        .sheet(item: $selectedInvoice) { job in
            InvoiceDetailSheet(
                job: job,
                formattedAmount: job.amountCents.map { WorkbenchViewModel.formatYuan($0, currency: job.currency) } ?? "待定"
            )
        }
    }

    private var invoiceQueueSection: some View {
        let visibleInvoices = Array(filteredInvoices.prefix(displayLimit))
        let remainingCount = max(0, filteredInvoices.count - visibleInvoices.count)

        return VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 10) {
                Label("发票报销队列", systemImage: "doc.text.fill")
                    .font(.headline)
                Spacer()
                Button("解锁卡单") {
                    showInvoiceUnlockSheet = true
                }
                .controlSize(.small)
                .disabled(vm.pendingSubmitJobs.isEmpty)
            }

            // Summary KPI Strip
            HStack(spacing: 12) {
                compactMetric(title: "待处理", value: vm.invoiceSummary.totalActive, tint: .blue)
                compactMetric(title: "待确认卡片", value: vm.invoiceSummary.cardSent, tint: .orange)
                compactMetric(title: "台账锁定待补写", value: vm.invoiceSummary.deferredLocked, tint: vm.invoiceSummary.deferredLocked > 0 ? .orange : .secondary)
                compactMetric(title: "待核对卡单", value: vm.invoiceSummary.pendingSubmit, tint: vm.invoiceSummary.pendingSubmit > 0 ? .red : .green)
            }

            HStack(spacing: 10) {
                HStack(spacing: 6) {
                    Image(systemName: "magnifyingglass")
                        .foregroundStyle(.secondary)
                    TextField("搜索销方、发票号、审批号、费用类型或说明...", text: $searchText)
                        .textFieldStyle(.plain)
                    if !searchText.isEmpty {
                        Button {
                            searchText = ""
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
                .frame(maxWidth: 340)
                .background(Color(nsColor: .textBackgroundColor))
                .clipShape(RoundedRectangle(cornerRadius: 7, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 7, style: .continuous)
                        .strokeBorder(Color(nsColor: .separatorColor).opacity(0.6), lineWidth: 1)
                )

                Picker("状态", selection: $invoiceStatusFilter) {
                    ForEach(InvoiceFilter.allCases) { f in
                        Text(f.rawValue).tag(f)
                    }
                }
                .labelsHidden()
                .pickerStyle(.menu)
                .controlSize(.small)
                .frame(width: 112)

                Spacer()

                let isInvoiceCapped = vm.invoiceJobs.count >= 100
                Text(isInvoiceCapped ? "共 \(filteredInvoices.count) 条 · 仅展示最近 \(vm.invoiceJobs.count) 条（按票面原币种显示）" : "共 \(filteredInvoices.count) 条（按票面原币种显示）")
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(.secondary)
            }

            if filteredInvoices.isEmpty {
                VStack(spacing: 8) {
                    Image(systemName: "doc.text")
                        .font(.title2)
                        .foregroundStyle(.secondary)
                    Text("当前筛选下暂无发票流水")
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                }
                .frame(maxWidth: .infinity)
                .padding(24)
                .background(Color(nsColor: .controlBackgroundColor))
                .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .strokeBorder(Color(nsColor: .separatorColor).opacity(0.45), lineWidth: 1)
                )
            } else {
                LazyVStack(spacing: 0) {
                    ForEach(Array(visibleInvoices.enumerated()), id: \.element.id) { index, job in
                        Button {
                            selectedInvoice = job
                        } label: {
                            invoiceRow(job)
                        }
                        .buttonStyle(.plain)
                        if index < visibleInvoices.count - 1 {
                            Divider()
                                .padding(.leading, 14)
                        }
                    }
                    if remainingCount > 0 {
                        Divider()
                        Button {
                            displayLimit += 40
                        } label: {
                            HStack(spacing: 6) {
                                Text("显示更多（还有 \(remainingCount) 条）")
                                    .font(.caption.weight(.medium))
                                Image(systemName: "chevron.down")
                                    .font(.caption2)
                            }
                            .foregroundStyle(Color.accentColor)
                            .frame(maxWidth: .infinity)
                            .padding(.vertical, 10)
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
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

    private func invoiceRow(_ job: InvoiceJobRecord) -> some View {
        HStack(spacing: 12) {
            unifiedStatusCapsule(job.status)

            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 8) {
                    Text(job.expenseType.isEmpty ? "待分类" : job.expenseType)
                        .font(.subheadline.weight(.semibold))
                    Text(job.amountCents.map { WorkbenchViewModel.formatYuan($0, currency: job.currency) } ?? "待定")
                        .font(.subheadline.weight(.semibold).monospacedDigit())
                        .foregroundStyle(.primary)
                    if !job.approvalInstanceCode.isEmpty {
                        Text("审批号 \(job.approvalInstanceCode)")
                            .font(.caption2.monospacedDigit())
                            .foregroundStyle(.green)
                    }
                    Text("#\(job.id)")
                        .font(.caption2.monospacedDigit())
                        .foregroundStyle(.quaternary)
                }
                Text("销方：\(job.sellerName.isEmpty ? "—" : job.sellerName) · 发票号：\(job.invoiceNumber.isEmpty ? "—" : job.invoiceNumber) · 日期：\(job.invoiceDate.isEmpty ? "—" : job.invoiceDate)")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                if !job.errorMsg.isEmpty {
                    Text(job.errorMsg)
                        .font(.caption2)
                        .foregroundStyle(.orange)
                        .lineLimit(2)
                }
            }

            Spacer(minLength: 8)

            Image(systemName: "chevron.right")
                .font(.caption2)
                .foregroundStyle(.tertiary)
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
        .contentShape(Rectangle())
    }

    private func compactMetric(title: String, value: Int, tint: Color) -> some View {
        VStack(alignment: .leading, spacing: 3) {
            Text("\(value)")
                .font(.title3.weight(.semibold).monospacedDigit())
                .foregroundStyle(value > 0 ? tint : .primary)
            Text(title)
                .font(.caption)
                .foregroundStyle(.secondary)
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color(nsColor: .controlBackgroundColor))
        .clipShape(RoundedRectangle(cornerRadius: 9, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 9, style: .continuous)
                .strokeBorder(Color(nsColor: .separatorColor).opacity(0.45), lineWidth: 1)
        )
    }
}

private struct InvoiceDetailSheet: View {
    let job: InvoiceJobRecord
    let formattedAmount: String
    @Environment(\.dismiss) private var dismiss
    @State private var copiedField: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack(spacing: 10) {
                unifiedStatusCapsule(job.status)
                Text(job.expenseType.isEmpty ? "待分类发票" : job.expenseType)
                    .font(.title3.bold())
                Text(formattedAmount)
                    .font(.title3.weight(.semibold).monospacedDigit())
                    .foregroundStyle(.primary)
                Spacer()
                Text("#\(job.id)")
                    .font(.caption2.monospacedDigit())
                    .foregroundStyle(.quaternary)
                Button("关闭") { dismiss() }
                    .controlSize(.small)
            }

            Divider()

            Grid(alignment: .leading, horizontalSpacing: 18, verticalSpacing: 10) {
                GridRow {
                    detailCell("销方名称", job.sellerName)
                    detailCell("购方名称", job.buyerName)
                }
                GridRow {
                    detailCell("发票号码", job.invoiceNumber)
                    detailCell("发票代码", job.invoiceCode)
                }
                GridRow {
                    detailCell("开票日期", job.invoiceDate)
                    detailCell("报销模式", Self.humanizeReimburseMode(job.reimburseMode))
                }
                GridRow {
                    detailCell("单据类型", Self.humanizeDocKind(job.docKind))
                    detailCell("费用内容", job.expenseContent)
                }
                GridRow {
                    detailCell("币种", job.currency.isEmpty ? "CNY" : job.currency)
                    detailCell("更新时间", job.updatedAt.isEmpty ? "—" : WorkspaceTheme.shortTimestamp(job.updatedAt))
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

            if !job.approvalInstanceCode.isEmpty {
                HStack(spacing: 8) {
                    Image(systemName: "checkmark.seal.fill")
                        .foregroundStyle(.green)
                    Text("审批单号：\(job.approvalInstanceCode)")
                        .font(.subheadline.monospacedDigit())
                        .textSelection(.enabled)
                    Spacer()
                    Button(copiedField == "approval" ? "已复制" : "复制审批号") {
                        copyText(job.approvalInstanceCode, field: "approval")
                    }
                    .controlSize(.small)
                }
                .padding(10)
                .background(Color.green.opacity(0.08))
                .clipShape(RoundedRectangle(cornerRadius: 8))
            }

            if !job.errorMsg.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    Text("状态说明")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.orange)
                    Text(job.errorMsg)
                        .font(.caption)
                        .textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                }
                .padding(10)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(Color.orange.opacity(0.08))
                .clipShape(RoundedRectangle(cornerRadius: 8))
            }

            HStack {
                if !job.invoiceNumber.isEmpty {
                    Button(copiedField == "number" ? "已复制发票号" : "复制发票号") {
                        copyText(job.invoiceNumber, field: "number")
                    }
                    .controlSize(.small)
                }
                Spacer()
                Text("仅展示脱敏台账摘要；原始票据保留在本地发票目录。")
                    .font(.caption2)
                    .foregroundStyle(.tertiary)
            }
        }
        .padding(18)
        .frame(width: 560)
    }

    private static func humanizeReimburseMode(_ raw: String?) -> String {
        switch raw?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
        case "real": return "真实报销"
        case "offset": return "抵票报销"
        case "ignore": return "忽略/非报销"
        case .some(let s) where !s.isEmpty: return s
        default: return "—"
        }
    }

    private static func humanizeDocKind(_ raw: String) -> String {
        switch raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
        case "pdf_text": return "PDF 发票"
        case "image_ocr": return "图片识别发票"
        case "receipt_screenshot": return "支付截图/收据"
        case "etc_trans": return "ETC 通行费明细"
        case "unknown": return "未识别"
        case "": return "—"
        default: return raw
        }
    }

    private func detailCell(_ label: String, _ value: String) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(label)
                .font(.caption)
                .foregroundStyle(.secondary)
            Text(value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? "—" : value)
                .font(.subheadline)
                .textSelection(.enabled)
                .lineLimit(2)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private func copyText(_ text: String, field: String) {
        let pb = NSPasteboard.general
        pb.clearContents()
        pb.setString(text, forType: .string)
        copiedField = field
        Task { @MainActor in
            try? await Task.sleep(for: .seconds(2))
            if copiedField == field { copiedField = nil }
        }
    }
}

// MARK: - 2b. Voice Notes Workspace View ("录音纪要")

private func localizedVoiceEngineName(_ raw: String, detailed: Bool = false) -> String {
    let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
    switch trimmed.lowercased() {
    case "whisper_cpp": return "whisper.cpp"
    case "sense_voice": return detailed ? "SenseVoiceSmall" : "SenseVoice"
    default: return trimmed.isEmpty ? "未知引擎" : trimmed
    }
}

public struct VoiceWorkspaceView: View {
    @ObservedObject var vm: WorkbenchViewModel
    @ObservedObject private var recorder: RealtimeAudioRecorder

    @AppStorage("voice.autoTranscribeOnImport") private var autoTranscribeOnImport: Bool = false
    @State private var isVoiceDropTargeted: Bool = false
    @State private var selectedRecordId: Int64?
    @State private var pendingDeleteVoiceFile: PendingVoiceFile?
    @State private var showRawRuns: Bool = false
    @State private var showCancelRecordingConfirm: Bool = false
    @State private var showVoiceUnlockSheet: Bool = false
    @State private var historySearchText: String = ""
    @State private var matchedSearchRecordIds: Set<Int64>?
    @State private var historyStatusFilter: VoiceStatusFilter = .all
    @State private var micGranted: Bool = false
    @State private var screenGranted: Bool = false
    @State private var pendingAutoOpenVoiceRun: Bool = false
    @State private var didObserveVoiceRunning: Bool = false
    @State private var awaitingPostRunRecords: Bool = false
    @State private var postRunTimeoutToken: UUID?
    @State private var voiceLaunchTimeoutToken: UUID?
    @State private var preRunRecordIds: Set<Int64> = []
    @State private var preRunLatestRunId: Int64 = 0
    @State private var preRunWasDryRun: Bool = false
    @State private var voiceRunCompletionNotice: String?

    enum VoiceStatusFilter: String, CaseIterable, Identifiable {
        case all = "全部"
        case ok = "已完成"
        case degraded = "降级"
        case sensitive = "敏感暂存"
        case fragment = "碎片"
        case skipped = "已跳过"
        case failed = "失败"

        var id: String { rawValue }

        func matches(_ status: String) -> Bool {
            let lower = status.lowercased()
            switch self {
            case .all: return true
            case .ok: return ["ok", "done", "summarized"].contains(lower)
            case .degraded: return lower == "degraded"
            case .sensitive: return ["sensitive_local", "sensitive_local_only", "sensitive"].contains(lower)
            case .fragment: return ["fragment", "short"].contains(lower)
            case .skipped: return ["skipped", "excluded"].contains(lower)
            case .failed: return ["fail", "failed", "error"].contains(lower)
            }
        }
    }

    public init(vm: WorkbenchViewModel) {
        self.vm = vm
        self._recorder = ObservedObject(wrappedValue: vm.audioRecorder)
    }

    private var filteredVoiceRecords: [VoiceTranscriptRecord] {
        let query = historySearchText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return vm.voiceRecords.filter { rec in
            guard historyStatusFilter.matches(rec.status) else { return false }
            if query.isEmpty { return true }
            if let matchedIds = matchedSearchRecordIds {
                return matchedIds.contains(rec.id)
                    || rec.displayFilename.lowercased().contains(query)
                    || rec.filename.lowercased().contains(query)
            }
            return rec.displayFilename.lowercased().contains(query)
                || rec.filename.lowercased().contains(query)
        }
    }

    private var selectedRecord: VoiceTranscriptRecord? {
        guard let id = selectedRecordId else { return nil }
        return vm.voiceRecords.first(where: { $0.id == id })
    }

    private var isVoiceDryRun: Bool {
        vm.effectiveDryRun(for: WorkbenchTaskID.pipelineVoice.rawValue)
    }

    private var isVoiceRunning: Bool {
        vm.runningTasks.contains(WorkbenchTaskID.pipelineVoice.rawValue)
    }

    private var engineShortName: String {
        localizedVoiceEngineName(vm.config.channels.voice.engine)
    }

    private var languageDisplayName: String {
        switch vm.config.channels.voice.language.lowercased() {
        case "zh": return "中文"
        case "en": return "英文"
        case "yue": return "粤语"
        case "ja": return "日语"
        case "ko": return "韩语"
        default: return "自动识别"
        }
    }

    public var body: some View {
        HSplitView {
            leftSidebarPane
                .frame(minWidth: 280, idealWidth: 320, maxWidth: 400)

            rightDetailPane
                .frame(minWidth: 460, maxWidth: .infinity, maxHeight: .infinity)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .overlay {
            if isVoiceDropTargeted {
                RoundedRectangle(cornerRadius: 12, style: .continuous)
                    .fill(Color.accentColor.opacity(0.10))
                    .overlay(
                        RoundedRectangle(cornerRadius: 12, style: .continuous)
                            .strokeBorder(Color.accentColor, style: StrokeStyle(lineWidth: 2, dash: [8, 6]))
                    )
                    .overlay {
                        VStack(spacing: 8) {
                            Image(systemName: "waveform.badge.plus")
                                .font(.system(size: 34, weight: .medium))
                                .foregroundStyle(Color.accentColor)
                            Text("松开即可导入音频到语音收件箱")
                                .font(.headline)
                                .foregroundStyle(Color.accentColor)
                            Text("支持 .m4a · .mp3 · .wav · .ogg · .opus · .flac · .aac")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        .padding(24)
                        .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 14, style: .continuous))
                    }
                    .padding(12)
                    .allowsHitTesting(false)
            }
        }
        .onDrop(of: [UTType.fileURL], isTargeted: $isVoiceDropTargeted) { providers in
            AudioDropHelper.handleProviders(
                providers,
                vm: vm,
                autoTranscribe: autoTranscribeOnImport,
                onAutoTranscribeTriggered: {
                    armAutoOpenForVoiceRun()
                }
            )
        }
        .onAppear {
            refreshPermissionState()
            vm.refreshPendingVoiceFiles()
            if selectedRecordId == nil, let first = filteredVoiceRecords.first {
                selectedRecordId = first.id
            }
        }
        .onReceive(NotificationCenter.default.publisher(for: NSApplication.didBecomeActiveNotification)) { _ in
            refreshPermissionState()
            vm.refreshPendingVoiceFiles()
        }
        .onChange(of: vm.runningTasks) { _, newTasks in
            let running = newTasks.contains(WorkbenchTaskID.pipelineVoice.rawValue)
            if pendingAutoOpenVoiceRun {
                if running {
                    didObserveVoiceRunning = true
                    voiceLaunchTimeoutToken = nil
                } else if didObserveVoiceRunning {
                    pendingAutoOpenVoiceRun = false
                    didObserveVoiceRunning = false
                    voiceLaunchTimeoutToken = nil
                    vm.refreshPendingVoiceFiles()
                    let latestRun = vm.recentVoiceRuns.first(where: { $0.id > preRunLatestRunId })
                    let runFailed = (latestRun?.status.lowercased().hasPrefix("fail") == true)
                        || (latestRun?.status.lowercased() == "error")
                        || (vm.errorBanner != nil)
                    if runFailed {
                        awaitingPostRunRecords = false
                        postRunTimeoutToken = nil
                        voiceRunCompletionNotice = nil
                    } else if preRunWasDryRun {
                        awaitingPostRunRecords = false
                        postRunTimeoutToken = nil
                        voiceRunCompletionNotice = "仅预览完成，结果未写入处理记录"
                    } else if let newest = vm.voiceRecords.first(where: { !preRunRecordIds.contains($0.id) }) {
                        awaitingPostRunRecords = false
                        postRunTimeoutToken = nil
                        voiceRunCompletionNotice = nil
                        selectedRecordId = newest.id
                    } else {
                        let token = UUID()
                        postRunTimeoutToken = token
                        awaitingPostRunRecords = true
                        Task { @MainActor in
                            try? await Task.sleep(nanoseconds: 10_000_000_000)
                            if postRunTimeoutToken == token {
                                awaitingPostRunRecords = false
                                postRunTimeoutToken = nil
                            }
                        }
                    }
                }
            }
        }
        .onChange(of: vm.errorBanner) { _, newBanner in
            if newBanner != nil && pendingAutoOpenVoiceRun && !didObserveVoiceRunning {
                pendingAutoOpenVoiceRun = false
                voiceLaunchTimeoutToken = nil
            }
        }
        .onChange(of: vm.voiceRecords) { _, newRecords in
            if awaitingPostRunRecords,
               let newest = newRecords.first(where: { !preRunRecordIds.contains($0.id) }) {
                awaitingPostRunRecords = false
                postRunTimeoutToken = nil
                voiceRunCompletionNotice = nil
                selectedRecordId = newest.id
                return
            }
            if let currentId = selectedRecordId, !newRecords.contains(where: { $0.id == currentId }) {
                selectedRecordId = filteredVoiceRecords.first?.id
            } else if selectedRecordId == nil, let first = filteredVoiceRecords.first {
                selectedRecordId = first.id
            }
        }
        .task(id: historySearchText) {
            let trimmed = historySearchText.trimmingCharacters(in: .whitespacesAndNewlines)
            if trimmed.isEmpty {
                matchedSearchRecordIds = nil
                return
            }
            try? await Task.sleep(for: .milliseconds(200))
            guard !Task.isCancelled else { return }
            let ids = await vm.searchVoiceRecordIds(query: trimmed)
            guard !Task.isCancelled else { return }
            matchedSearchRecordIds = ids
        }
        .sheet(isPresented: $showVoiceUnlockSheet) {
            LiveModeUnlockSheet(vm: vm, target: .task(WorkbenchTaskID.pipelineVoice.rawValue))
        }
        .confirmationDialog(
            "确认放弃当前录音？",
            isPresented: $showCancelRecordingConfirm,
            titleVisibility: .visible
        ) {
            Button("放弃录音", role: .destructive) {
                Task { await recorder.cancel() }
            }
            Button("继续录制", role: .cancel) {}
        } message: {
            Text("当前已录制 \(formatElapsed(recorder.elapsedSec))，放弃后音频内容将直接丢弃且无法恢复。")
        }
        .confirmationDialog(
            "确认将这段录音移至废纸篓？",
            isPresented: Binding(
                get: { pendingDeleteVoiceFile != nil },
                set: { if !$0 { pendingDeleteVoiceFile = nil } }
            ),
            titleVisibility: .visible,
            presenting: pendingDeleteVoiceFile
        ) { target in
            Button("移至废纸篓", role: .destructive) {
                pendingDeleteVoiceFile = nil
                vm.removePendingVoiceFile(target.url)
            }
            Button("取消", role: .cancel) {
                pendingDeleteVoiceFile = nil
            }
        } message: { target in
            Text("「\(target.filename)」（\(target.formattedSize)）将移至废纸篓，需要时仍可恢复。")
        }
    }

    // MARK: - Left Sidebar Pane

    private var leftSidebarPane: some View {
        VStack(spacing: 0) {
            recordingControlStrip
                .padding(.horizontal, 12)
                .padding(.vertical, 10)

            Divider()

            searchAndFilterStrip
                .padding(.horizontal, 12)
                .padding(.vertical, 10)

            Divider()

            unifiedListContent

            Divider()

            bottomFooterBar
                .padding(.horizontal, 12)
                .padding(.vertical, 8)
        }
        .background(Color(nsColor: .controlBackgroundColor))
    }

    private var recordingControlStrip: some View {
        VStack(alignment: .leading, spacing: 8) {
            if recorder.isRecording {
                HStack(spacing: 8) {
                    Button {
                        stopRecordingAndTranscribe()
                    } label: {
                        HStack(spacing: 5) {
                            Image(systemName: "stop.circle.fill")
                                .foregroundStyle(.red.opacity(0.85))
                            Text("停止")
                        }
                    }
                    .buttonStyle(.bordered)
                    .tint(.red.opacity(0.75))
                    .controlSize(.regular)
                    .disabled(recorder.isTransitioning)

                    Text(formatElapsed(recorder.elapsedSec))
                        .font(.system(.body, design: .monospaced).weight(.medium))
                        .foregroundStyle(.red.opacity(0.85))

                    Spacer()

                    Button {
                        showCancelRecordingConfirm = true
                    } label: {
                        Label("放弃", systemImage: "xmark.circle")
                            .font(.caption.weight(.medium))
                            .foregroundStyle(.secondary)
                    }
                    .buttonStyle(.plain)
                    .help("放弃当前录音")
                }

                VStack(spacing: 4) {
                    levelMeterRow(label: "麦克风", level: recorder.micLevel, tint: .green)
                    if recorder.mode == .micAndSystem {
                        levelMeterRow(label: "系统", level: recorder.systemLevel, tint: .blue)
                    }
                }
            } else {
                HStack(spacing: 8) {
                    Button {
                        startRecording()
                    } label: {
                        HStack(spacing: 5) {
                            Image(systemName: "record.circle.fill")
                                .foregroundStyle(.red.opacity(0.85))
                            Text("开始录音")
                        }
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.regular)
                    .disabled(recorder.isTransitioning || isVoiceRunning)

                    Menu {
                        Button {
                            recorder.mode = .micOnly
                        } label: {
                            if recorder.mode == .micOnly {
                                Label("仅麦克风", systemImage: "checkmark")
                            } else {
                                Text("仅麦克风")
                            }
                        }
                        Button {
                            recorder.mode = .micAndSystem
                        } label: {
                            if recorder.mode == .micAndSystem {
                                Label("双声道会议", systemImage: "checkmark")
                            } else {
                                Text("双声道会议")
                            }
                        }
                    } label: {
                        HStack(spacing: 4) {
                            Image(systemName: recorder.mode == .micAndSystem ? "waveform.badge.mic" : "mic")
                            Text(recorder.mode == .micAndSystem ? "双声道" : "仅麦克风")
                                .font(.caption.weight(.medium))
                        }
                    }
                    .menuStyle(.borderlessButton)
                    .fixedSize()
                    .help(recorder.mode == .micAndSystem ? "免虚拟声卡直采：左 = 你，右 = 远端" : "16 kHz 单声道 WAV，仅保存本地")

                    Spacer(minLength: 4)

                    Menu {
                        Button {
                            presentAudioFilePicker()
                        } label: {
                            Label("导入音频文件…", systemImage: "waveform.badge.plus")
                        }
                        Button {
                            vm.openVoiceInboxInFinder()
                        } label: {
                            Label("打开收件箱目录", systemImage: "folder")
                        }
                        Divider()
                        Toggle("导入后自动转录", isOn: $autoTranscribeOnImport)
                    } label: {
                        Image(systemName: "square.and.arrow.down")
                            .font(.subheadline)
                    }
                    .menuStyle(.borderlessButton)
                    .fixedSize()
                    .help("导入音频或打开收件箱")
                    .accessibilityLabel("导入音频选项")
                }
            }

            if !micGranted || !screenGranted {
                HStack(spacing: 8) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .font(.caption2)
                        .foregroundStyle(.orange)
                    if !micGranted {
                        Button("麦克风未授权 · 去开启") {
                            vm.openMicrophonePrivacySettings()
                        }
                        .font(.caption2)
                        .buttonStyle(.link)
                    }
                    if !screenGranted {
                        Button("系统录音未授权") {
                            vm.openScreenCapturePrivacySettings()
                        }
                        .font(.caption2)
                        .buttonStyle(.link)
                        .help("双声道会议模式需要系统录音权限")
                    }
                    Spacer()
                }
            }

            if let err = recorder.lastError, !err.isEmpty {
                HStack(spacing: 6) {
                    Image(systemName: "exclamationmark.circle.fill")
                        .font(.caption2)
                        .foregroundStyle(.orange)
                    Text(err)
                        .font(.caption2)
                        .foregroundStyle(.orange)
                        .lineLimit(2)
                        .textSelection(.enabled)
                    Spacer()
                    Button {
                        recorder.lastError = nil
                    } label: {
                        Image(systemName: "xmark")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("关闭错误提示")
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 5)
                .background(Color.orange.opacity(0.08))
                .clipShape(RoundedRectangle(cornerRadius: 6, style: .continuous))
            }

            if isVoiceRunning {
                HStack(spacing: 6) {
                    ProgressView()
                        .controlSize(.mini)
                    Text("转写处理中…")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                    Spacer()
                }
            }

            if let notice = voiceRunCompletionNotice {
                HStack(spacing: 6) {
                    Image(systemName: "info.circle.fill")
                        .font(.caption2)
                        .foregroundStyle(.orange)
                    Text(notice)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .lineLimit(2)
                    Spacer()
                    Button {
                        voiceRunCompletionNotice = nil
                    } label: {
                        Image(systemName: "xmark")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("关闭提示")
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 5)
                .background(Color.orange.opacity(0.08))
                .clipShape(RoundedRectangle(cornerRadius: 6, style: .continuous))
            }
        }
    }

    private var searchAndFilterStrip: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 6) {
                Image(systemName: "magnifyingglass")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                TextField("搜索录音、纪要、转写、说话人…", text: $historySearchText)
                    .textFieldStyle(.plain)
                    .font(.subheadline)
                if !historySearchText.isEmpty {
                    Button {
                        historySearchText = ""
                    } label: {
                        Image(systemName: "xmark.circle.fill")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("清除搜索")
                }
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 6)
            .background(Color(nsColor: .textBackgroundColor))
            .clipShape(RoundedRectangle(cornerRadius: 7, style: .continuous))
            .overlay(
                RoundedRectangle(cornerRadius: 7, style: .continuous)
                    .strokeBorder(Color(nsColor: .separatorColor).opacity(0.6), lineWidth: 1)
            )

            HStack(spacing: 8) {
                Picker("状态", selection: $historyStatusFilter) {
                    ForEach(VoiceStatusFilter.allCases) { f in
                        Text(f.rawValue).tag(f)
                    }
                }
                .labelsHidden()
                .controlSize(.small)
                .frame(width: 96)

                Spacer()

                Text("共 \(filteredVoiceRecords.count) 条")
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(.secondary)
                    .fixedSize()
            }
        }
    }

    @ViewBuilder
    private var unifiedListContent: some View {
        let records = filteredVoiceRecords
        let hasPending = !vm.pendingVoiceFiles.isEmpty

        if !hasPending && records.isEmpty {
            ContentUnavailableView(
                vm.voiceRecords.isEmpty ? "暂无录音" : "无匹配记录",
                systemImage: vm.voiceRecords.isEmpty ? "waveform" : "line.3.horizontal.decrease.circle",
                description: Text(
                    vm.voiceRecords.isEmpty
                        ? "点击上方「开始录音」，或将音频文件拖放到窗口中。"
                        : "可调整状态筛选或清空搜索关键词。"
                )
            )
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        } else {
            List(selection: $selectedRecordId) {
                if hasPending {
                    Section {
                        ForEach(vm.pendingVoiceFiles) { file in
                            pendingFileRow(file)
                        }
                    } header: {
                        HStack(spacing: 6) {
                            Text("待处理 (\(vm.pendingVoiceFiles.count))")
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(.secondary)
                            Spacer()
                            Button {
                                vm.refreshPendingVoiceFiles()
                            } label: {
                                Image(systemName: "arrow.clockwise")
                                    .font(.caption2)
                            }
                            .buttonStyle(.plain)
                            .foregroundStyle(.secondary)
                            .help("刷新待处理队列")
                            .accessibilityLabel("刷新待处理队列")

                            Button {
                                triggerVoiceRun()
                            } label: {
                                Text(isVoiceRunning ? "转写中…" : "开始转录")
                                    .font(.caption2.weight(.medium))
                            }
                            .buttonStyle(.bordered)
                            .controlSize(.mini)
                            .disabled(isVoiceRunning)
                        }
                    }
                }

                if !records.isEmpty {
                    Section("纪要记录") {
                        ForEach(records) { record in
                            voiceRecordRow(record)
                                .tag(record.id)
                        }
                    }
                } else {
                    Section("纪要记录") {
                        Text(vm.voiceRecords.isEmpty ? "转录完成后将显示在此处。" : "当前筛选下无匹配记录。")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .padding(.vertical, 6)
                    }
                }
            }
            .listStyle(.inset)
        }
    }

    private func pendingFileRow(_ file: PendingVoiceFile) -> some View {
        HStack(spacing: 8) {
            Image(systemName: "waveform")
                .font(.caption)
                .foregroundStyle(.orange)
            VStack(alignment: .leading, spacing: 2) {
                Text(file.filename)
                    .font(.subheadline)
                    .lineLimit(1)
                    .truncationMode(.middle)
                Text("\(formatPendingDate(file.modifiedAt)) · \(file.formattedSize)")
                    .font(.caption2.monospacedDigit())
                    .foregroundStyle(.secondary)
            }
            Spacer(minLength: 4)
            Button {
                NSWorkspace.shared.open(file.url)
            } label: {
                Image(systemName: "play.circle")
                    .font(.subheadline)
            }
            .buttonStyle(.plain)
            .foregroundStyle(.secondary)
            .help("试听")
            .accessibilityLabel("试听 \(file.filename)")

            Button(role: .destructive) {
                pendingDeleteVoiceFile = file
            } label: {
                Image(systemName: "trash")
                    .font(.caption)
            }
            .buttonStyle(.plain)
            .foregroundStyle(.secondary)
            .disabled(isVoiceRunning)
            .help("移至废纸篓")
            .accessibilityLabel("删除 \(file.filename)")
        }
        .padding(.vertical, 2)
    }

    private func voiceRecordRow(_ record: VoiceTranscriptRecord) -> some View {
        let nonOkBadge = compactNonOkStatusBadge(record.status)
        let metaParts: [String] = {
            var parts = [
                WorkspaceTheme.humanRelativeTime(record.createdAt),
                record.formattedDuration
            ]
            if record.speakerCount > 0 {
                parts.append("\(record.speakerCount) 人")
            }
            if record.channels >= 2 {
                parts.append("双声道")
            }
            return parts
        }()

        return VStack(alignment: .leading, spacing: 3) {
            HStack(spacing: 6) {
                Text(record.displayFilename)
                    .font(.subheadline.weight(.medium))
                    .lineLimit(1)
                Spacer(minLength: 4)
                if let badge = nonOkBadge {
                    Text(badge.label)
                        .font(.caption2.weight(.semibold))
                        .padding(.horizontal, 5)
                        .padding(.vertical, 1)
                        .background(badge.tint.opacity(0.14))
                        .foregroundStyle(badge.tint)
                        .clipShape(Capsule())
                        .fixedSize()
                }
            }
            Text(metaParts.joined(separator: " · "))
                .font(.caption.monospacedDigit())
                .foregroundStyle(.secondary)
                .lineLimit(1)
        }
        .padding(.vertical, 3)
        .contentShape(Rectangle())
    }

    private func compactNonOkStatusBadge(_ status: String) -> (label: String, tint: Color)? {
        switch status.lowercased() {
        case "ok", "done", "summarized", "":
            return nil
        case "degraded":
            return ("降级", .orange)
        case "sensitive_local", "sensitive_local_only", "sensitive":
            return ("敏感", .orange)
        case "fragment", "short":
            return ("碎片", .blue)
        case "skipped", "excluded":
            return ("已跳过", .secondary)
        case "fail", "failed", "error":
            return ("失败", .red)
        default:
            return (status, .secondary)
        }
    }

    private var bottomFooterBar: some View {
        HStack(spacing: 8) {
            Text("\(engineShortName) · \(languageDisplayName)")
                .font(.caption2)
                .foregroundStyle(.secondary)
                .lineLimit(1)

            Button {
                if isVoiceDryRun {
                    showVoiceUnlockSheet = true
                } else {
                    vm.toggleVoiceDryRun(true)
                }
            } label: {
                if isVoiceDryRun {
                    Text("预览模式")
                        .font(.caption2.weight(.medium))
                        .padding(.horizontal, 6)
                        .padding(.vertical, 1.5)
                        .background(Color.orange.opacity(0.14))
                        .foregroundStyle(.orange)
                        .clipShape(Capsule())
                } else {
                    HStack(spacing: 4) {
                        Circle()
                            .fill(Color.green)
                            .frame(width: 6, height: 6)
                        Text("正式")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    }
                }
            }
            .buttonStyle(.plain)
            .help(isVoiceDryRun ? "当前预览模式不会写入处理记录，点击打开解锁确认" : "正式运行中，点击切换为仅预览模式")

            Spacer()

            Button {
                showRawRuns.toggle()
            } label: {
                Image(systemName: "clock.arrow.circlepath")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            .buttonStyle(.plain)
            .help("底层运行记录")
            .accessibilityLabel("底层运行记录")
            .popover(isPresented: $showRawRuns, arrowEdge: .top) {
                rawRunsPopoverContent
            }
        }
    }

    private var rawRunsPopoverContent: some View {
        let voiceRuns = vm.recentVoiceRuns
        return VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text("底层运行记录 (\(voiceRuns.count))")
                    .font(.caption.weight(.semibold))
                Spacer()
                Button("关闭") { showRawRuns = false }
                    .controlSize(.mini)
            }
            Divider()
            if voiceRuns.isEmpty {
                Text("暂无底层任务运行记录")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .padding(.vertical, 12)
                    .frame(maxWidth: .infinity)
            } else {
                ScrollView {
                    VStack(spacing: 0) {
                        ForEach(Array(voiceRuns.enumerated()), id: \.element.id) { index, run in
                            HStack(alignment: .top, spacing: 8) {
                                unifiedStatusCapsule(run.status)
                                VStack(alignment: .leading, spacing: 2) {
                                    Text("#\(run.id) · \(WorkspaceTheme.humanRelativeTime(run.startedAt)) · \(WorkspaceTheme.humanDuration(ms: run.durationMs))")
                                        .font(.caption2.monospacedDigit())
                                    Text("处理 \(run.fetchedCount) · 新增 \(run.insertedCount) · \(ExecutionLogsView.skippedLabel(taskId: run.taskId, count: run.skippedCount)) · 脱敏 \(run.redactedCount)")
                                        .font(.caption2)
                                        .foregroundStyle(.secondary)
                                    if !run.errorSummary.isEmpty {
                                        Text(RuntimeDisplayFormatter.humanizeError(run.errorSummary, chatNames: vm.chatNameLookup))
                                            .font(.caption2)
                                            .foregroundStyle(.red)
                                            .lineLimit(2)
                                    }
                                }
                                Spacer(minLength: 0)
                            }
                            .padding(.vertical, 6)
                            if index < voiceRuns.count - 1 {
                                Divider()
                            }
                        }
                    }
                }
                .frame(maxHeight: 280)
            }
        }
        .padding(12)
        .frame(width: 360)
    }

    // MARK: - Right Detail Pane

    @ViewBuilder
    private var rightDetailPane: some View {
        if let record = selectedRecord {
            VoiceRecordDetailPane(record: record, vm: vm)
                .background(Color(nsColor: .windowBackgroundColor))
        } else {
            VStack(spacing: 14) {
                Image(systemName: "waveform")
                    .font(.system(size: 40, weight: .light))
                    .foregroundStyle(.secondary)
                VStack(spacing: 4) {
                    Text("选择一条录音查看纪要")
                        .font(.title3.weight(.semibold))
                    Text("或拖放音频文件到窗口任意位置导入转写")
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                }
                HStack(spacing: 10) {
                    Button {
                        startRecording()
                    } label: {
                        HStack(spacing: 5) {
                            Image(systemName: "record.circle.fill")
                                .foregroundStyle(.red.opacity(0.85))
                            Text("开始录音")
                        }
                    }
                    .buttonStyle(.bordered)
                    .disabled(recorder.isRecording || recorder.isTransitioning || isVoiceRunning)

                    Button("导入音频文件…") {
                        presentAudioFilePicker()
                    }
                    .buttonStyle(.bordered)
                }
                .padding(.top, 4)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .background(Color(nsColor: .windowBackgroundColor))
        }
    }

    // MARK: - Actions & Helpers

    private func startRecording() {
        Task {
            let ok = await recorder.start()
            if ok {
                vm.errorBanner = nil
                refreshPermissionState()
            }
        }
    }

    private func stopRecordingAndTranscribe() {
        Task {
            if let savedURL = await recorder.stopAndFinalize() {
                vm.refreshPendingVoiceFiles()
                vm.statusBanner = "已保存录音 \(savedURL.lastPathComponent)，正在触发转写…"
                triggerVoiceRun()
            }
        }
    }

    private func refreshPermissionState() {
        micGranted = vm.microphonePermissionGranted
        screenGranted = vm.screenCapturePermissionGranted
    }

    private func armAutoOpenForVoiceRun() {
        preRunRecordIds = Set(vm.voiceRecords.map(\.id))
        preRunLatestRunId = vm.recentVoiceRuns.first?.id ?? 0
        preRunWasDryRun = isVoiceDryRun
        pendingAutoOpenVoiceRun = true
        didObserveVoiceRunning = false
        awaitingPostRunRecords = false
        postRunTimeoutToken = nil
        voiceRunCompletionNotice = nil
        let launchToken = UUID()
        voiceLaunchTimeoutToken = launchToken
        Task { @MainActor in
            try? await Task.sleep(nanoseconds: 10_000_000_000)
            if voiceLaunchTimeoutToken == launchToken && pendingAutoOpenVoiceRun && !didObserveVoiceRunning {
                pendingAutoOpenVoiceRun = false
                voiceLaunchTimeoutToken = nil
            }
        }
    }

    private func triggerVoiceRun() {
        armAutoOpenForVoiceRun()
        vm.runTask(WorkbenchTaskID.pipelineVoice.rawValue)
    }

    private static let pendingTodayFormatter: DateFormatter = {
        let fmt = DateFormatter()
        fmt.locale = Locale(identifier: "zh_CN")
        fmt.dateFormat = "'今天' HH:mm"
        return fmt
    }()

    private static let pendingYesterdayFormatter: DateFormatter = {
        let fmt = DateFormatter()
        fmt.locale = Locale(identifier: "zh_CN")
        fmt.dateFormat = "'昨天' HH:mm"
        return fmt
    }()

    private static let pendingMonthDayFormatter: DateFormatter = {
        let fmt = DateFormatter()
        fmt.locale = Locale(identifier: "zh_CN")
        fmt.dateFormat = "MM-dd HH:mm"
        return fmt
    }()

    private func formatPendingDate(_ date: Date) -> String {
        let cal = Calendar.current
        if cal.isDateInToday(date) {
            return Self.pendingTodayFormatter.string(from: date)
        } else if cal.isDateInYesterday(date) {
            return Self.pendingYesterdayFormatter.string(from: date)
        } else {
            return Self.pendingMonthDayFormatter.string(from: date)
        }
    }

    private func levelMeterRow(label: String, level: Float, tint: Color) -> some View {
        HStack(spacing: 6) {
            Text(label)
                .font(.caption2)
                .foregroundStyle(.secondary)
                .frame(width: 38, alignment: .trailing)
            ProgressView(value: Double(level), total: 1.0)
                .tint(tint)
        }
    }

    private func formatElapsed(_ sec: Int) -> String {
        let m = sec / 60
        let s = sec % 60
        return String(format: "%02d:%02d", m, s)
    }

    private func presentAudioFilePicker() {
        let panel = NSOpenPanel()
        panel.title = "选择要导入的音频文件"
        panel.allowsMultipleSelection = true
        panel.canChooseDirectories = false
        panel.canChooseFiles = true
        let exts = Array(WorkbenchViewModel.allowedAudioExtensions)
        panel.allowedContentTypes = exts.compactMap { UTType(filenameExtension: $0) }
        if panel.runModal() == .OK, !panel.urls.isEmpty {
            vm.handleAudioFileDrop(
                urls: panel.urls,
                autoTranscribe: autoTranscribeOnImport,
                onAutoTranscribeTriggered: {
                    armAutoOpenForVoiceRun()
                }
            )
        }
    }
}

private struct VoiceRecordDetailPane: View {
    let record: VoiceTranscriptRecord
    @ObservedObject var vm: WorkbenchViewModel

    @State private var contentTab: ContentTab = .transcript
    @State private var didAutoSelectTabForRecordId: Int64?
    @State private var showCorrections: Bool = false

    @State private var editingSpeakerLabel: String?
    @State private var editingSpeakerName: String = ""
    @State private var editingSpeakerMatchedVPName: String?
    @State private var speakerNameDraft: String = ""
    @State private var saveVoiceprintFlag: Bool = false
    @State private var loadedDetailRecord: VoiceTranscriptRecord?
    @State private var isLoadingDetail: Bool = false
    @State private var detailLoadFailed: Bool = false
    @State private var originalFileURL: URL?
    @State private var isInInbox: Bool = false
    @State private var copiedKind: String?

    private enum ContentTab: Hashable {
        case summary
        case transcript
    }

    private static let speakerPalette: [Color] = [.blue, .teal, .indigo, .orange, .purple]

    private var liveRecord: VoiceTranscriptRecord {
        if let loadedDetailRecord, loadedDetailRecord.id == record.id {
            return loadedDetailRecord
        }
        return vm.voiceRecords.first(where: { $0.id == record.id }) ?? record
    }

    private var hasSummary: Bool {
        !liveRecord.summaryMd.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    private var hasAnyDetailContent: Bool {
        let rec = liveRecord
        return !rec.segments.isEmpty
            || !rec.summaryMd.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            || !rec.correctedTranscript.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            || !rec.rawTranscript.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    private struct SpeakerSummary: Identifiable {
        let label: String
        let name: String
        let rawDisplayName: String
        let count: Int
        let color: Color
        var id: String { label }
    }

    private func speakerSummaries(for rec: VoiceTranscriptRecord) -> [SpeakerSummary] {
        var order: [String] = []
        var counts: [String: Int] = [:]
        var fallbackNames: [String: String] = [:]
        var rawNames: [String: String] = [:]
        for seg in rec.segments {
            let label = seg.speakerLabel.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !label.isEmpty else { continue }
            if counts[label] == nil {
                order.append(label)
                fallbackNames[label] = seg.effectiveSpeakerName
            }
            let trimmedDisplay = seg.displayName.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmedDisplay.isEmpty && (rawNames[label]?.isEmpty ?? true) {
                rawNames[label] = trimmedDisplay
            }
            counts[label, default: 0] += 1
        }
        return order.enumerated().map { idx, label in
            let raw = rawNames[label] ?? ""
            return SpeakerSummary(
                label: label,
                name: raw.isEmpty ? (fallbackNames[label] ?? label) : raw,
                rawDisplayName: raw,
                count: counts[label] ?? 0,
                color: Self.speakerPalette[idx % Self.speakerPalette.count]
            )
        }
    }

    var body: some View {
        let rec = liveRecord
        let speakers = speakerSummaries(for: rec)
        let speakerColorMap = Dictionary(uniqueKeysWithValues: speakers.map { ($0.label, $0.color) })
        let canRetranscribe = isInInbox
            && !vm.runningTasks.contains(WorkbenchTaskID.pipelineVoice.rawValue)

        VStack(alignment: .leading, spacing: 0) {
            // Header
            VStack(alignment: .leading, spacing: 10) {
                HStack(alignment: .top, spacing: 12) {
                    VStack(alignment: .leading, spacing: 4) {
                        Text(rec.displayFilename)
                            .font(.title2.bold())
                            .textSelection(.enabled)
                            .lineLimit(2)
                        Text("\(WorkspaceTheme.humanRelativeTime(rec.createdAt)) · 时长 \(rec.formattedDuration) · \(rec.channels >= 2 ? "双声道" : "单声道") · \(localizedVoiceEngineName(rec.engine, detailed: true))")
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(.secondary)
                    }
                    Spacer(minLength: 12)
                    HStack(spacing: 6) {
                        if hasSummary {
                            Button(copiedKind == "summary" ? "已复制纪要" : "复制纪要") {
                                copyToPasteboard(rec.summaryMd, kind: "summary")
                            }
                            .controlSize(.small)
                        }
                        Button(copiedKind == "transcript" ? "已复制全文" : "复制全文") {
                            copyToPasteboard(buildFullTranscriptText(for: rec), kind: "transcript")
                        }
                        .controlSize(.small)
                        if originalFileURL != nil {
                            Button("打开原文件") {
                                vm.openVoiceRecordFile(filename: rec.filename)
                            }
                            .controlSize(.small)
                        }
                        if canRetranscribe {
                            Menu {
                                Button("重跑队列") {
                                    vm.runTask(WorkbenchTaskID.pipelineVoice.rawValue)
                                }
                            } label: {
                                Image(systemName: "ellipsis.circle")
                            }
                            .menuStyle(.borderlessButton)
                            .fixedSize()
                            .help("更多操作")
                            .accessibilityLabel("更多操作")
                        }
                    }
                }

                // Speaker Chips Bar
                if !speakers.isEmpty {
                    ScrollView(.horizontal, showsIndicators: false) {
                        HStack(spacing: 6) {
                            ForEach(speakers) { sp in
                                Button {
                                    editingSpeakerLabel = sp.label
                                    editingSpeakerName = sp.name
                                    speakerNameDraft = sp.rawDisplayName
                                    let trimmed = sp.rawDisplayName.trimmingCharacters(in: .whitespacesAndNewlines)
                                    let matchedVP = trimmed.isEmpty ? nil : vm.voiceprints.first {
                                        $0.displayName.trimmingCharacters(in: .whitespacesAndNewlines) == trimmed
                                    }
                                    if let existingName = matchedVP?.displayName ?? (trimmed.isEmpty ? nil : trimmed) {
                                        editingSpeakerMatchedVPName = existingName
                                        saveVoiceprintFlag = false
                                    } else {
                                        editingSpeakerMatchedVPName = nil
                                        saveVoiceprintFlag = true
                                    }
                                } label: {
                                    HStack(spacing: 4) {
                                        Circle()
                                            .fill(sp.color)
                                            .frame(width: 6, height: 6)
                                        Text("\(sp.name)（\(sp.count) 句）")
                                        Text("· 命名")
                                            .foregroundStyle(Color.accentColor)
                                    }
                                    .font(.caption.weight(.medium))
                                    .padding(.horizontal, 9)
                                    .padding(.vertical, 3)
                                    .background(sp.color.opacity(0.08))
                                    .foregroundStyle(.primary)
                                    .clipShape(Capsule())
                                }
                                .buttonStyle(.plain)
                            }
                        }
                    }
                }

                // Reading Content Switcher (only shown when summary exists)
                if hasSummary {
                    Picker("内容视图", selection: $contentTab) {
                        Text("纪要").tag(ContentTab.summary)
                        Text(rec.segments.isEmpty ? "逐句转写" : "逐句转写 (\(rec.segments.count))")
                            .tag(ContentTab.transcript)
                    }
                    .labelsHidden()
                    .pickerStyle(.segmented)
                    .controlSize(.small)
                    .frame(width: 220)
                }

                // Collapsible Corrections & Hints
                if !rec.correctedTerms.isEmpty || !rec.hintTerms.isEmpty {
                    DisclosureGroup(
                        "自动纠错 \(rec.correctedTerms.count) 处 · 提示词 \(rec.hintTerms.count) 个",
                        isExpanded: $showCorrections
                    ) {
                        ScrollView(.horizontal, showsIndicators: false) {
                            HStack(spacing: 6) {
                                ForEach(rec.correctedTerms) { term in
                                    Text("\(term.raw) → \(term.corrected)")
                                        .font(.caption2)
                                        .padding(.horizontal, 7)
                                        .padding(.vertical, 2)
                                        .background(Color.green.opacity(0.12))
                                        .foregroundStyle(.green)
                                        .clipShape(Capsule())
                                }
                                ForEach(rec.hintTerms, id: \.self) { hint in
                                    Text("提示：\(hint)")
                                        .font(.caption2)
                                        .padding(.horizontal, 7)
                                        .padding(.vertical, 2)
                                        .background(Color.blue.opacity(0.10))
                                        .foregroundStyle(.blue)
                                        .clipShape(Capsule())
                                }
                            }
                            .padding(.top, 4)
                        }
                    }
                    .font(.caption)
                    .foregroundStyle(.secondary)
                }
            }
            .padding(.horizontal, 24)
            .padding(.vertical, 16)

            Divider()

            // Main Editorial Reading Area
            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    if isLoadingDetail && !hasAnyDetailContent {
                        HStack(spacing: 8) {
                            ProgressView()
                                .controlSize(.small)
                            Text("正在加载转写详情与纪要…")
                                .font(.subheadline)
                                .foregroundStyle(.secondary)
                        }
                        .padding(.vertical, 32)
                        .frame(maxWidth: .infinity, alignment: .center)
                    } else if detailLoadFailed && !hasAnyDetailContent {
                        Text("未能加载完整转写详情，当前仅展示列表摘要。")
                            .font(.subheadline)
                            .foregroundStyle(.orange)
                            .padding(12)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .background(Color.orange.opacity(0.08))
                            .clipShape(RoundedRectangle(cornerRadius: 8))
                    } else if hasSummary && contentTab == .summary {
                        DigestMarkdownView(markdown: rec.summaryMd)
                            .textSelection(.enabled)
                            .frame(maxWidth: 820, alignment: .leading)
                    } else {
                        transcriptContentView(for: rec, speakerColorMap: speakerColorMap)
                            .frame(maxWidth: 820, alignment: .leading)
                    }
                }
                .padding(.horizontal, 28)
                .padding(.vertical, 20)
                .frame(maxWidth: .infinity, alignment: .topLeading)
            }

            // Inline Speaker Rename Bar (pinned at bottom when active)
            if let label = editingSpeakerLabel {
                let speakerKey = "\(rec.id)|\(label)"
                let isBinding = vm.bindingSpeakerIds.contains(speakerKey)
                Divider()
                VStack(alignment: .leading, spacing: 4) {
                    HStack(spacing: 8) {
                        Text("将「\(editingSpeakerName.isEmpty ? "该说话人" : editingSpeakerName)」命名为：")
                            .font(.caption.weight(.medium))
                        TextField("输入姓名或角色", text: $speakerNameDraft)
                            .textFieldStyle(.roundedBorder)
                            .frame(width: 180)
                        Toggle("同时另存为新声纹", isOn: $saveVoiceprintFlag)
                            .font(.caption)
                        Button(isBinding ? "保存中..." : "保存") {
                            let name = speakerNameDraft
                            let saveFlag = saveVoiceprintFlag
                            let targetRecId = rec.id
                            vm.bindVoiceSpeaker(
                                recordId: targetRecId,
                                speakerLabel: label,
                                displayName: name,
                                saveVoiceprint: saveFlag
                            ) { ok in
                                if ok {
                                    editingSpeakerLabel = nil
                                    editingSpeakerName = ""
                                    editingSpeakerMatchedVPName = nil
                                    Task {
                                        let refreshed = await vm.readVoiceRecordDetail(id: targetRecId)
                                        guard !Task.isCancelled, record.id == targetRecId else { return }
                                        if let refreshed {
                                            loadedDetailRecord = refreshed
                                        }
                                    }
                                }
                            }
                        }
                        .buttonStyle(.borderedProminent)
                        .controlSize(.small)
                        .disabled(isBinding || speakerNameDraft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                        Button("取消") {
                            editingSpeakerLabel = nil
                            editingSpeakerName = ""
                            editingSpeakerMatchedVPName = nil
                        }
                        .controlSize(.small)
                        .disabled(isBinding)
                        Spacer()
                    }
                    if let existingName = editingSpeakerMatchedVPName {
                        Text("（不覆盖原声纹「\(existingName)」，如需改名请到设置 → 语音与声纹）")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    }
                }
                .padding(.horizontal, 24)
                .padding(.vertical, 10)
                .background(Color(nsColor: .controlBackgroundColor))
            }
        }
        .onChange(of: record.id) { _, _ in
            resetTransientStateForNewRecord()
        }
        .task(id: record.id) {
            isLoadingDetail = true
            detailLoadFailed = false
            let detail = await vm.readVoiceRecordDetail(id: record.id)
            guard !Task.isCancelled else { return }
            if let detail {
                loadedDetailRecord = detail
            } else if !hasAnyDetailContent {
                detailLoadFailed = true
            }
            if didAutoSelectTabForRecordId != record.id {
                didAutoSelectTabForRecordId = record.id
                contentTab = hasSummary ? .summary : .transcript
            }
            isLoadingDetail = false
        }
        .task(id: rec.filename) {
            originalFileURL = vm.findVoiceRecordFileURL(filename: rec.filename)
            isInInbox = vm.isVoiceRecordInInbox(filename: rec.filename)
        }
    }

    @ViewBuilder
    private func transcriptContentView(
        for rec: VoiceTranscriptRecord,
        speakerColorMap: [String: Color]
    ) -> some View {
        if rec.segments.isEmpty {
            Text(rec.correctedTranscript.isEmpty ? (rec.rawTranscript.isEmpty ? "（无转写文本）" : rec.rawTranscript) : rec.correctedTranscript)
                .font(.body)
                .lineSpacing(4)
                .textSelection(.enabled)
                .frame(maxWidth: .infinity, alignment: .leading)
        } else {
            LazyVStack(alignment: .leading, spacing: 0) {
                ForEach(Array(rec.segments.enumerated()), id: \.element.id) { idx, seg in
                    let label = seg.speakerLabel.trimmingCharacters(in: .whitespacesAndNewlines)
                    let speakerColor = speakerColorMap[label] ?? .blue
                    HStack(alignment: .firstTextBaseline, spacing: 12) {
                        Text(seg.formattedTimestamp)
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(.tertiary)
                            .frame(width: 52, alignment: .trailing)
                        VStack(alignment: .leading, spacing: 3) {
                            Text(seg.effectiveSpeakerName)
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(speakerColor)
                            Text(seg.text)
                                .font(.body)
                                .lineSpacing(3)
                                .textSelection(.enabled)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                        Spacer(minLength: 0)
                    }
                    .padding(.vertical, 10)
                    if idx < rec.segments.count - 1 {
                        Divider()
                            .padding(.leading, 64)
                    }
                }
            }
        }
    }

    private func resetTransientStateForNewRecord() {
        editingSpeakerLabel = nil
        editingSpeakerName = ""
        editingSpeakerMatchedVPName = nil
        speakerNameDraft = ""
        saveVoiceprintFlag = false
        copiedKind = nil
        showCorrections = false
        detailLoadFailed = false
        loadedDetailRecord = nil
        didAutoSelectTabForRecordId = nil
        originalFileURL = nil
        isInInbox = false
    }

    private func buildFullTranscriptText(for rec: VoiceTranscriptRecord) -> String {
        if !rec.segments.isEmpty {
            return rec.segments.map { seg in
                "[\(seg.formattedTimestamp)] \(seg.effectiveSpeakerName): \(seg.text)"
            }.joined(separator: "\n")
        }
        let corrected = rec.correctedTranscript.trimmingCharacters(in: .whitespacesAndNewlines)
        if !corrected.isEmpty { return corrected }
        return rec.rawTranscript
    }

    private func copyToPasteboard(_ text: String, kind: String) {
        let pb = NSPasteboard.general
        pb.clearContents()
        pb.setString(text, forType: .string)
        copiedKind = kind
        Task { @MainActor in
            try? await Task.sleep(for: .seconds(2))
            if copiedKind == kind { copiedKind = nil }
        }
    }
}

// MARK: - 3. Runtime & Channels Monitor Workspace View ("通道与运行")

public struct RuntimeMonitorWorkspaceView: View {
    @ObservedObject var vm: WorkbenchViewModel

    public init(vm: WorkbenchViewModel) {
        self.vm = vm
    }

    public var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 12) {
                Picker("子视图", selection: $vm.selectedRuntimeTab) {
                    Text("通道状态").tag(WorkbenchViewModel.RuntimeTab.channels)
                    Text("执行历史").tag(WorkbenchViewModel.RuntimeTab.runs)
                    Text(vm.queuedPendingCount > 0 ? "积压队列 (\(vm.queuedPendingCount))" : "积压队列")
                        .tag(WorkbenchViewModel.RuntimeTab.pending)
                    Text("通知防重").tag(WorkbenchViewModel.RuntimeTab.notifications)
                }
                .labelsHidden()
                .pickerStyle(.segmented)
                .fixedSize()

                Spacer()

                HStack(spacing: 8) {
                    Button {
                        vm.runInspectionNow()
                    } label: {
                        Label("立即巡检", systemImage: "play.circle")
                    }
                    .controlSize(.small)

                    Button {
                        vm.retryFailedTasks()
                    } label: {
                        Label(
                            vm.failedTaskCount > 0 ? "重跑失败 (\(vm.failedTaskCount))" : "重跑失败",
                            systemImage: "arrow.clockwise"
                        )
                    }
                    .controlSize(.small)
                    .disabled(vm.failedTaskCount == 0)
                }
            }
            .padding(.horizontal, 20)
            .padding(.vertical, 12)

            Divider()

            if vm.selectedRuntimeTab == .channels {
                ScrollView {
                    ChannelsSettingsView(vm: vm, mode: .tasksOnly, embedded: true)
                        .padding(20)
                        .frame(maxWidth: 1040, alignment: .leading)
                        .frame(maxWidth: .infinity, alignment: .topLeading)
                }
            } else {
                let logSection: ExecutionLogsView.LogSection = {
                    switch vm.selectedRuntimeTab {
                    case .pending: return .pending
                    case .notifications: return .notifications
                    default: return .runs
                    }
                }()
                ExecutionLogsView(
                    vm: vm,
                    includeInvoicesTab: false,
                    compactHeader: true,
                    externalSection: logSection
                )
                    .padding(20)
                    .frame(maxWidth: 1040, alignment: .leading)
                    .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
            }
        }
        .background(Color(nsColor: .windowBackgroundColor))
    }
}
