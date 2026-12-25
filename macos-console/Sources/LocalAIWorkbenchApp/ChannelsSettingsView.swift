import SwiftUI
import WorkbenchBridge

/// Wrapping horizontal chip layout (macOS 13+ Layout protocol) preventing clipped overflow.
struct ChipFlowLayout: Layout {
    var spacing: CGFloat = 6
    var lineSpacing: CGFloat = 6

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        let maxWidth = proposal.width ?? .infinity
        var currentX: CGFloat = 0
        var currentY: CGFloat = 0
        var lineHeight: CGFloat = 0
        var maxLineWidth: CGFloat = 0

        for subview in subviews {
            let size = subview.sizeThatFits(.unspecified)
            if currentX > 0 && currentX + size.width > maxWidth {
                currentY += lineHeight + lineSpacing
                currentX = 0
                lineHeight = 0
            }
            maxLineWidth = max(maxLineWidth, currentX + size.width)
            currentX += size.width + spacing
            lineHeight = max(lineHeight, size.height)
        }
        return CGSize(
            width: maxWidth.isFinite ? max(maxWidth, maxLineWidth) : maxLineWidth,
            height: currentY + lineHeight
        )
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        var currentX = bounds.minX
        var currentY = bounds.minY
        var lineHeight: CGFloat = 0

        for subview in subviews {
            let size = subview.sizeThatFits(.unspecified)
            if currentX > bounds.minX && currentX + size.width > bounds.maxX {
                currentY += lineHeight + lineSpacing
                currentX = bounds.minX
                lineHeight = 0
            }
            subview.place(at: CGPoint(x: currentX, y: currentY), proposal: ProposedViewSize(size))
            currentX += size.width + spacing
            lineHeight = max(lineHeight, size.height)
        }
    }
}

enum LiveUnlockTarget: Identifiable {
    case global
    case task(String)

    var id: String {
        switch self {
        case .global: return "global"
        case .task(let taskId): return "task:\(taskId)"
        }
    }

    var title: String {
        switch self {
        case .global: return "关闭全局仅预览保护"
        case .task(let taskId):
            let name = WorkbenchTaskID(rawValue: taskId)?.shortName ?? taskId
            return "关闭「\(name)」仅预览保护"
        }
    }
}

public struct ChannelsSettingsView: View {
    public enum DisplayMode {
        case all
        case generalOnly
        case keywordsOnly
        case devOnly
        case invoiceOnly
        case tasksOnly
    }

    @ObservedObject var vm: WorkbenchViewModel
    let mode: DisplayMode
    let embedded: Bool

    @State private var pendingEnableTaskId: String?
    @State private var showEnableModeDialog: Bool = false
    @State private var showInvoiceUnlockSheet: Bool = false
    @State private var liveUnlockTarget: LiveUnlockTarget?

    @State private var newWechatP0: String = ""
    @State private var newWechatP1: String = ""
    @State private var newFeishuP0: String = ""
    @State private var newFeishuP1: String = ""
    @State private var newMailDomain: String = ""
    @State private var newGithubOrg: String = ""
    @State private var newGithubUser: String = ""
    @State private var newGithubRepo: String = ""
    @State private var newGitRoot: String = ""
    @State private var newGitExcludeDir: String = ""
    @State private var newInvoiceExpenseType: String = ""
    @State private var newInvoiceExpenseContent: String = ""
    @State private var newInvoicePaymentMethod: String = ""
    @State private var newInvoiceOffsetFolder: String = ""
    @State private var showInvoiceTaxId: Bool = false
    @State private var pendingKillTaskId: String?

    public init(vm: WorkbenchViewModel, mode: DisplayMode = .all, embedded: Bool = false) {
        self.vm = vm
        self.mode = mode
        self.embedded = embedded
    }

    public var body: some View {
        Group {
            if embedded {
                contentStack
            } else {
                Form {
                    contentStack
                }
                .formStyle(.grouped)
            }
        }
        .confirmationDialog(
            "启用通道：选择增量同步策略",
            isPresented: $showEnableModeDialog,
            titleVisibility: .visible
        ) {
            Button("补读停机期间（从上次成功进度补拉）") {
                if let id = pendingEnableTaskId {
                    vm.setTaskEnabled(id, enabled: true, resumeMode: "catch_up")
                }
                pendingEnableTaskId = nil
            }
            Button("从现在起只读新增") {
                if let id = pendingEnableTaskId {
                    vm.setTaskEnabled(id, enabled: true, resumeMode: "from_now")
                }
                pendingEnableTaskId = nil
            }
            Button("取消", role: .cancel) {
                pendingEnableTaskId = nil
            }
        } message: {
            let taskLabel = pendingEnableTaskId.flatMap { WorkbenchTaskID(rawValue: $0)?.shortName } ?? (pendingEnableTaskId ?? "")
            Text("开启「\(taskLabel)」时，为防止停机数天后一次补抓刷屏，请确认处理方式。")
        }
        .sheet(isPresented: $showInvoiceUnlockSheet) {
            InvoiceUnlockModalView(vm: vm)
        }
        .sheet(item: $liveUnlockTarget) { target in
            LiveModeUnlockSheet(vm: vm, target: target)
        }
        .confirmationDialog(
            "确定中止正在运行的任务？",
            isPresented: Binding(
                get: { pendingKillTaskId != nil },
                set: { if !$0 { pendingKillTaskId = nil } }
            ),
            titleVisibility: .visible
        ) {
            Button("中止任务", role: .destructive) {
                if let id = pendingKillTaskId {
                    vm.killTask(id)
                }
                pendingKillTaskId = nil
            }
            Button("取消", role: .cancel) {
                pendingKillTaskId = nil
            }
        } message: {
            let label = pendingKillTaskId.flatMap { WorkbenchTaskID(rawValue: $0)?.shortName } ?? (pendingKillTaskId ?? "")
            Text("将强制终止「\(label)」当前执行，可能导致本轮未完成的处理需要重新运行。")
        }
    }

    @ViewBuilder
    private var contentStack: some View {
        if !embedded && vm.hasUnsavedConfigEdits {
            Section {
                unsavedBanner
            }
        }

        switch mode {
        case .all:
            globalControlsSection
            invoiceConfigAndSummarySections
            keywordsAndMailDomainsSections
            devConfigSections
            Section("7 大巡检通道") {
                tasksRowsContainer
            }
        case .generalOnly:
            globalControlsSection
        case .keywordsOnly:
            keywordsAndMailDomainsSections
        case .devOnly:
            devConfigSections
        case .invoiceOnly:
            invoiceConfigAndSummarySections
        case .tasksOnly:
            tasksSectionCard
        }
    }

    private var unsavedBanner: some View {
        HStack(spacing: 10) {
            Image(systemName: "pencil.circle.fill")
                .foregroundStyle(.orange)
            VStack(alignment: .leading, spacing: 2) {
                Text("表单存在未保存修改（后台自动刷新不会覆盖当前编辑内容）")
                    .font(.body.weight(.medium))
                Text(vm.unsavedConfigDiffSummary.joined(separator: " · "))
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(2)
            }
            Spacer()
            Button("放弃修改") {
                vm.resetUnsavedConfigEdits()
            }
            Button("保存全部配置") {
                vm.saveConfig()
            }
            .buttonStyle(.borderedProminent)
        }
    }

    private var globalControlsSection: some View {
        Section {
            Toggle(
                "全局暂停",
                isOn: Binding(
                    get: { vm.config.global.paused },
                    set: { _ in vm.toggleGlobalPause() }
                )
            )
            .disabled(vm.isTogglingPause)

            Toggle(
                "全局演练模式（仅本地预览，不外发飞书/不改台账）",
                isOn: Binding(
                    get: { vm.config.global.dryRun },
                    set: { next in
                        if next {
                            vm.toggleGlobalDryRun(true)
                        } else {
                            liveUnlockTarget = .global
                        }
                    }
                )
            )
            .help("开启后所有通道仅在本地演练预览，不发飞书提醒、不改报销台账、不提交审批")

            LabeledContent("隐私脱敏保护") {
                Label("始终开启", systemImage: "lock.shield.fill")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.green)
                    .padding(.horizontal, 8)
                    .padding(.vertical, 3)
                    .background(Color.green.opacity(0.12))
                    .clipShape(Capsule())
                    .help("手机号、税号、银行卡、验证码与私有地址会在调用 AI 前于本机自动替换为占位符")
            }

            LabeledContent("提醒时段") {
                TextField("", text: $vm.config.global.notifyWindow, prompt: Text("09:00-23:00"))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .multilineTextAlignment(.leading)
                    .font(.body.monospacedDigit())
                    .frame(width: 124)
                    .accessibilityLabel("提醒时段")
            }

            Toggle("允许紧急 P0 夜间提醒", isOn: $vm.config.global.allowHardP0Night)

            LabeledContent("同时运行任务数") {
                NumericSettingField(
                    label: "",
                    value: NumericSettingField.bind($vm.config.global.maxConcurrentTasks),
                    range: 1...4,
                    unit: "个",
                    width: 64,
                    helpText: "后台同时执行的巡检通道上限（推荐 2 个）"
                )
            }

            LabeledContent("防刷屏合并阈值") {
                NumericSettingField(
                    label: "",
                    value: NumericSettingField.bind($vm.config.global.floodThresholdMsgs),
                    range: 10...500,
                    unit: "条",
                    width: 72,
                    helpText: "防刷屏合并阈值（范围 10–500 条）"
                )
            }

            LabeledContent("统计时间窗") {
                NumericSettingField(
                    label: "",
                    value: NumericSettingField.bind($vm.config.global.floodThresholdHours),
                    range: 1...48,
                    unit: "小时",
                    width: 64,
                    helpText: "防刷屏统计时间窗（范围 1–48 小时）"
                )
            }

            if !embedded {
                HStack {
                    Spacer()
                    Button("保存基础设置") {
                        vm.saveConfig()
                    }
                    .buttonStyle(.borderedProminent)
                }
            }
        } header: {
            Text("基础运行与防打扰")
        } footer: {
            Text("短时间消息暴增超过合并阈值时，自动合并为 1 条汇总提醒，避免飞书刷屏。")
        }
    }

    @ViewBuilder
    private var invoiceConfigAndSummarySections: some View {
        if !embedded {
            Section("报销处理摘要（详情与审批均在飞书私聊完成）") {
                HStack(spacing: 14) {
                    Label("待处理 \(vm.invoiceSummary.totalActive)", systemImage: "doc.text")
                    Label("待确认卡片 \(vm.invoiceSummary.cardSent)", systemImage: "rectangle.and.text.magnifyingglass")
                    Label("台账被占用 \(vm.invoiceSummary.deferredLocked)", systemImage: "lock.doc")
                    if vm.invoiceSummary.pendingSubmit > 0 {
                        Label("待核对 \(vm.invoiceSummary.pendingSubmit)", systemImage: "exclamationmark.triangle.fill")
                            .foregroundStyle(.orange)
                    } else {
                        Label("待核对 0", systemImage: "checkmark.circle")
                            .foregroundStyle(.secondary)
                    }
                    Spacer(minLength: 8)
                    Button("处理待核对单据") {
                        showInvoiceUnlockSheet = true
                    }
                    .disabled(vm.pendingSubmitJobs.isEmpty)
                }
                .font(.body)
            }
        } else if !vm.pendingSubmitJobs.isEmpty {
            Section {
                HStack(spacing: 8) {
                    Label("当前有 \(vm.pendingSubmitJobs.count) 张待核对单据", systemImage: "exclamationmark.triangle.fill")
                        .foregroundStyle(.orange)
                    Spacer()
                    Button("处理待核对单据") {
                        showInvoiceUnlockSheet = true
                    }
                }
            }
        }

        Section {
            let syncedWechatGroups = vm.wechatCatalogGroups
            if !syncedWechatGroups.isEmpty {
                Picker("微信发票群", selection: $vm.config.channels.invoice.chatId) {
                    Text("手动填写 / 未选择").tag("")
                    ForEach(syncedWechatGroups) { g in
                        Text(g.name).tag(g.chatId)
                    }
                    if !vm.config.channels.invoice.chatId.isEmpty
                        && !syncedWechatGroups.contains(where: { $0.chatId == vm.config.channels.invoice.chatId }) {
                        Text("当前：\(vm.config.channels.invoice.chatId)").tag(vm.config.channels.invoice.chatId)
                    }
                }
            }

            LabeledContent(syncedWechatGroups.isEmpty ? "微信发票群" : "发票群编号") {
                TextField("", text: $vm.config.channels.invoice.chatId, prompt: Text("填写微信发票群编号"))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .multilineTextAlignment(.leading)
                    .frame(minWidth: 240, maxWidth: 420)
                    .accessibilityLabel(syncedWechatGroups.isEmpty ? "微信发票群" : "发票群编号")
            }

            LabeledContent("审批模板编号") {
                TextField("", text: $vm.config.channels.invoice.approvalCode, prompt: Text("正式运行必填（飞书审批定义编号）"))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .multilineTextAlignment(.leading)
                    .frame(minWidth: 240, maxWidth: 420)
                    .accessibilityLabel("审批模板编号")
            }

            LabeledContent("公司抬头") {
                TextField("", text: $vm.config.channels.invoice.expectedBuyerName, prompt: Text("填写公司全称"))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .multilineTextAlignment(.leading)
                    .frame(minWidth: 240, maxWidth: 420)
                    .accessibilityLabel("公司抬头")
            }

            LabeledContent("公司税号") {
                HStack(spacing: 6) {
                    Group {
                        if showInvoiceTaxId {
                            TextField("", text: $vm.config.channels.invoice.expectedBuyerTaxId, prompt: Text("用于核验购方税号（选填）"))
                        } else {
                            SecureField("", text: $vm.config.channels.invoice.expectedBuyerTaxId, prompt: Text("用于核验购方税号（选填）"))
                        }
                    }
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .multilineTextAlignment(.leading)
                    .accessibilityLabel("公司税号")
                    Button {
                        showInvoiceTaxId.toggle()
                    } label: {
                        Image(systemName: showInvoiceTaxId ? "eye.slash" : "eye")
                            .foregroundStyle(.secondary)
                    }
                    .buttonStyle(.borderless)
                    .fixedSize()
                    .help(showInvoiceTaxId ? "隐藏税号" : "显示税号")
                    .accessibilityLabel(showInvoiceTaxId ? "隐藏公司税号" : "显示公司税号")
                }
                .frame(minWidth: 240, maxWidth: 420)
            }

            LabeledContent("发票归档目录") {
                HStack(spacing: 8) {
                    TextField("", text: $vm.config.channels.invoice.rootDir, prompt: Text("填写本地保存目录路径"))
                        .labelsHidden()
                        .textFieldStyle(.roundedBorder)
                        .multilineTextAlignment(.leading)
                        .accessibilityLabel("发票归档目录")
                    FinderPathPickerButton(
                        title: "选择发票归档目录",
                        mode: .directory,
                        assistantHome: vm.configStore.assistantHome
                    ) { selected in
                        vm.config.channels.invoice.rootDir = selected
                    }
                }
                .frame(minWidth: 240, maxWidth: 420)
            }

            LabeledContent("台账文件名") {
                TextField("", text: $vm.config.channels.invoice.ledgerFilename, prompt: Text("例如：发票清单.xlsx"))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .multilineTextAlignment(.leading)
                    .frame(minWidth: 240, maxWidth: 420)
                    .accessibilityLabel("台账文件名")
            }

            Toggle("允许微信 MCP 自动下载未缓存附件", isOn: $vm.config.channels.invoice.allowWechatDownload)
        } header: {
            Text(embedded ? "发票报销通道参数" : "发票报销通道配置")
        } footer: {
            if vm.config.channels.invoice.approvalCode.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                Label("未填写「飞书审批模板编号」时，发票流水线将保持仅预览保护，不会自动提单。", systemImage: "exclamationmark.shield")
                    .foregroundStyle(.orange)
            }
        }

        Section {
            HStack(alignment: .top, spacing: 16) {
                ChipTokenEditor(
                    title: "费用类型",
                    placeholder: "如：常用报销、差旅",
                    draft: $newInvoiceExpenseType,
                    items: vm.config.channels.invoice.expenseTypeOptions,
                    tint: .blue,
                    onAdd: { val in
                        if !vm.config.channels.invoice.expenseTypeOptions.contains(val) {
                            vm.config.channels.invoice.expenseTypeOptions.append(val)
                        }
                    },
                    onDelete: { v in vm.config.channels.invoice.expenseTypeOptions.removeAll { $0 == v } }
                )
                ChipTokenEditor(
                    title: "费用内容",
                    placeholder: "如：办公用品、培训费",
                    draft: $newInvoiceExpenseContent,
                    items: vm.config.channels.invoice.expenseContentOptions,
                    tint: .teal,
                    onAdd: { val in
                        if !vm.config.channels.invoice.expenseContentOptions.contains(val) {
                            vm.config.channels.invoice.expenseContentOptions.append(val)
                        }
                    },
                    onDelete: { v in vm.config.channels.invoice.expenseContentOptions.removeAll { $0 == v } }
                )
            }
            HStack(alignment: .top, spacing: 16) {
                ChipTokenEditor(
                    title: "付款方式",
                    placeholder: "如：对公支付、个人银行卡",
                    draft: $newInvoicePaymentMethod,
                    items: vm.config.channels.invoice.paymentMethodOptions,
                    tint: .indigo,
                    onAdd: { val in
                        if !vm.config.channels.invoice.paymentMethodOptions.contains(val) {
                            vm.config.channels.invoice.paymentMethodOptions.append(val)
                        }
                    },
                    onDelete: { v in vm.config.channels.invoice.paymentMethodOptions.removeAll { $0 == v } }
                )
                ChipTokenEditor(
                    title: "抵票子夹",
                    placeholder: "如：加油餐饮等抵票",
                    draft: $newInvoiceOffsetFolder,
                    items: vm.config.channels.invoice.offsetFolderOptions,
                    tint: .purple,
                    onAdd: { val in
                        if !vm.config.channels.invoice.offsetFolderOptions.contains(val) {
                            vm.config.channels.invoice.offsetFolderOptions.append(val)
                        }
                    },
                    onDelete: { v in vm.config.channels.invoice.offsetFolderOptions.removeAll { $0 == v } }
                )
            }
        } header: {
            Text("飞书报销卡片下拉选项")
        } footer: {
            Text("留空时使用内置通用默认选项；保存后，下一张飞书报销归类卡片立即生效（最多 50 项）。")
        }
    }

    @ViewBuilder
    private var keywordsAndMailDomainsSections: some View {
        Section {
            HStack(alignment: .top, spacing: 16) {
                ChipTokenEditor(
                    title: "紧急词（立即提醒）",
                    placeholder: "新增紧急词（可批量粘贴逗号列表）",
                    draft: $newWechatP0,
                    items: vm.config.channels.wechat.p0Keywords,
                    tint: .red,
                    onAdd: { vm.config.channels.wechat.p0Keywords.append($0) },
                    onDelete: { kw in vm.config.channels.wechat.p0Keywords.removeAll { $0 == kw } }
                )
                ChipTokenEditor(
                    title: "重点词（进待办与晨报）",
                    placeholder: "新增重点词（可批量粘贴逗号列表）",
                    draft: $newWechatP1,
                    items: vm.config.channels.wechat.p1Keywords,
                    tint: .orange,
                    onAdd: { vm.config.channels.wechat.p1Keywords.append($0) },
                    onDelete: { kw in vm.config.channels.wechat.p1Keywords.removeAll { $0 == kw } }
                )
            }
        } header: {
            Text("微信消息告警词")
        } footer: {
            Text("命中紧急词立即飞书提醒；命中重点词纳入待办与晨报。")
        }

        Section("飞书消息告警词") {
            HStack(alignment: .top, spacing: 16) {
                ChipTokenEditor(
                    title: "紧急词（立即提醒）",
                    placeholder: "新增紧急词（可批量粘贴逗号列表）",
                    draft: $newFeishuP0,
                    items: vm.config.channels.feishu.p0Keywords,
                    tint: .red,
                    onAdd: { vm.config.channels.feishu.p0Keywords.append($0) },
                    onDelete: { kw in vm.config.channels.feishu.p0Keywords.removeAll { $0 == kw } }
                )
                ChipTokenEditor(
                    title: "重点词（进待办与晨报）",
                    placeholder: "新增重点词（可批量粘贴逗号列表）",
                    draft: $newFeishuP1,
                    items: vm.config.channels.feishu.p1Keywords,
                    tint: .orange,
                    onAdd: { vm.config.channels.feishu.p1Keywords.append($0) },
                    onDelete: { kw in vm.config.channels.feishu.p1Keywords.removeAll { $0 == kw } }
                )
            }
        }

        Section {
            ChipTokenEditor(
                title: "飞书内部邮箱域名（自动去掉前导 @）",
                placeholder: "输入内部邮箱域名（例如：company.com）",
                draft: $newMailDomain,
                items: vm.config.channels.feishu.internalMailDomains,
                tint: .accentColor,
                emptyText: "尚未配置内部邮箱域",
                addButtonTitle: "添加域名",
                transform: { raw in
                    var s = raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
                    while s.hasPrefix("@") { s.removeFirst() }
                    return s
                },
                onAdd: { vm.config.channels.feishu.internalMailDomains.append($0) },
                onDelete: { d in vm.config.channels.feishu.internalMailDomains.removeAll { $0 == d } }
            )
        } header: {
            Text("内部邮箱域")
        } footer: {
            Text("公司内部邮箱域不误判为外部客户。")
        }
    }

    @ViewBuilder
    private var tasksRowsContainer: some View {
        if vm.runningTasks.isEmpty {
            ForEach(WorkbenchTaskID.allCases) { taskId in
                taskRow(taskId: taskId, now: Date())
            }
        } else {
            TimelineView(.periodic(from: .now, by: 1)) { context in
                VStack(spacing: 10) {
                    ForEach(WorkbenchTaskID.allCases) { taskId in
                        taskRow(taskId: taskId, now: context.date)
                    }
                }
            }
        }
    }

    private var tasksSectionCard: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Text("7 大巡检通道")
                    .font(.headline)
                Spacer()
                Text("点击模式标签可切换「正式运行 / 仅预览」；自动巡检频率可在「偏好设置 → 通用」中调整。")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            Group {
                if vm.runningTasks.isEmpty {
                    taskRowsList(now: Date())
                } else {
                    TimelineView(.periodic(from: .now, by: 1)) { context in
                        taskRowsList(now: context.date)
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

    @ViewBuilder
    private func taskRowsList(now: Date) -> some View {
        VStack(spacing: 0) {
            ForEach(WorkbenchTaskID.allCases) { taskId in
                taskRow(taskId: taskId, now: now)
                    .padding(.horizontal, 14)
                    .padding(.vertical, 10)
                if taskId != WorkbenchTaskID.allCases.last {
                    Divider()
                        .padding(.leading, 14)
                }
            }
        }
    }

    @ViewBuilder
    private var devConfigSections: some View {
        Section("GitHub 监控") {
            Toggle("包含与我相关的通知", isOn: $vm.config.channels.dev.includeParticipating)
            Toggle("忽略自动构建/测试通知", isOn: $vm.config.channels.dev.ignoreCiActivity)

            HStack(alignment: .top, spacing: 14) {
                ChipTokenEditor(
                    title: "GitHub 团队名（自动涵盖全部仓库）",
                    placeholder: "如 acme-org",
                    draft: $newGithubOrg,
                    items: vm.config.channels.dev.githubOrgs,
                    tint: .blue,
                    onAdd: { vm.config.channels.dev.githubOrgs.append($0) },
                    onDelete: { org in vm.config.channels.dev.githubOrgs.removeAll { $0 == org } }
                )

                ChipTokenEditor(
                    title: "GitHub 个人账号",
                    placeholder: "如 demo-user",
                    draft: $newGithubUser,
                    items: vm.config.channels.dev.githubUsers,
                    tint: .indigo,
                    onAdd: { vm.config.channels.dev.githubUsers.append($0) },
                    onDelete: { user in vm.config.channels.dev.githubUsers.removeAll { $0 == user } }
                )
            }

            ChipTokenEditor(
                title: "指定监控仓库（owner/repo，留空则扫描组织/用户下全部仓库）",
                placeholder: "如 acme-org/demo-repo",
                draft: $newGithubRepo,
                items: vm.config.channels.dev.githubRepos,
                tint: .purple,
                emptyText: "未指定（将扫描组织/用户下全部仓库）",
                onAdd: { vm.config.channels.dev.githubRepos.append($0) },
                onDelete: { repo in vm.config.channels.dev.githubRepos.removeAll { $0 == repo } }
            )
        }

        Section {
            LabeledContent("最大扫描深度") {
                NumericSettingField(
                    label: "",
                    value: $vm.config.channels.dev.localGitMaxDepth,
                    range: 1...8,
                    unit: "层",
                    width: 64,
                    helpText: "本地 Git 最大扫描深度（范围 1–8 层，默认 4 层）"
                )
            }

            HStack(alignment: .top, spacing: 14) {
                VStack(alignment: .leading, spacing: 6) {
                    ChipTokenEditor(
                        title: "本地 Git 扫描根目录",
                        placeholder: "如 ~/Dev",
                        draft: $newGitRoot,
                        items: vm.config.channels.dev.localGitRoots,
                        tint: .teal,
                        onAdd: { vm.config.channels.dev.localGitRoots.append($0) },
                        onDelete: { root in vm.config.channels.dev.localGitRoots.removeAll { $0 == root } }
                    )
                    FinderPathPickerButton(
                        title: "添加本地 Git 扫描根目录",
                        mode: .directory,
                        assistantHome: vm.configStore.assistantHome,
                        label: "浏览添加目录…"
                    ) { selected in
                        if !vm.config.channels.dev.localGitRoots.contains(selected) {
                            vm.config.channels.dev.localGitRoots.append(selected)
                        }
                    }
                }

                ChipTokenEditor(
                    title: "本地 Git 排除目录",
                    placeholder: "如 archive 或 分类/子目录",
                    draft: $newGitExcludeDir,
                    items: vm.config.channels.dev.localGitExcludeDirs,
                    tint: .orange,
                    onAdd: { vm.config.channels.dev.localGitExcludeDirs.append($0) },
                    onDelete: { dir in vm.config.channels.dev.localGitExcludeDirs.removeAll { $0 == dir } }
                )
            }

            LabeledContent("PROJECTS.md 路径") {
                HStack(spacing: 8) {
                    TextField("", text: $vm.config.channels.dev.projectsDocPath, prompt: Text("指向项目总览 Markdown 文件（选填）"))
                        .labelsHidden()
                        .textFieldStyle(.roundedBorder)
                        .multilineTextAlignment(.leading)
                        .accessibilityLabel("PROJECTS.md 路径")
                    FinderPathPickerButton(
                        title: "选择 PROJECTS.md 文件",
                        mode: .file,
                        assistantHome: vm.configStore.assistantHome
                    ) { selected in
                        vm.config.channels.dev.projectsDocPath = selected
                    }
                }
                .frame(minWidth: 240, maxWidth: 420)
            }
        } header: {
            Text("本地 Git 仓库")
        } footer: {
            Text("默认 4 层，遇到 .git 仓库自动停止下钻。")
        }
    }

    @ViewBuilder
    private func taskRow(taskId: WorkbenchTaskID, now: Date) -> some View {
        let key = taskId.rawValue
        let taskCfg = vm.config.tasks[key] ?? TaskConfig()
        let src = vm.sourceHealth(for: key)
        let cursor = vm.cursors[key]
        let fails = vm.sourceConsecutiveFails(key)
        let isRunning = vm.runningTasks.contains(key)
        let issue = vm.taskRowIssue(for: taskId)
        let isDryRunOk = src.status == "dry_run"
        let isSkipped = src.status == "skipped"
        let effectiveDry = vm.config.global.dryRun || taskCfg.dryRun
        let latestOkRunAt = vm.runs
            .first(where: { $0.taskId == key && $0.status == "ok" && !$0.finishedAt.isEmpty })?
            .finishedAt
        let subtitle = taskStatusSubtitle(
            enabled: taskCfg.enabled,
            src: src,
            cursor: cursor,
            latestOkRunAt: latestOkRunAt,
            fails: fails,
            isRunning: isRunning
        )

        HStack(alignment: .center, spacing: 12) {
            Toggle(
                "",
                isOn: Binding(
                    get: { taskCfg.enabled },
                    set: { next in
                        if next && !taskCfg.enabled {
                            pendingEnableTaskId = key
                            showEnableModeDialog = true
                        } else if !next {
                            vm.setTaskEnabled(key, enabled: false)
                        }
                    }
                )
            )
            .labelsHidden()
            .toggleStyle(.switch)
            .controlSize(.small)
            .accessibilityLabel("\(taskId.shortName) 启用开关")

            TaskStatusIndicator(
                enabled: taskCfg.enabled,
                fails: fails,
                running: isRunning,
                blocked: issue != nil,
                pendingFirstRun: (taskCfg.enabled && src.lastOkFetchedAt.isEmpty && !isDryRunOk && fails == 0 && issue == nil) || (taskCfg.enabled && isSkipped)
            )

            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 8) {
                    Text(taskId.shortName)
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(taskCfg.enabled || isRunning ? .primary : .secondary)

                    Button {
                        if !taskCfg.enabled { return }
                        if taskCfg.dryRun {
                            liveUnlockTarget = .task(key)
                        } else {
                            vm.setTaskDryRun(taskId: key, dryRun: true)
                        }
                    } label: {
                        let modeText = !taskCfg.enabled ? "已关闭" : (effectiveDry ? "仅预览" : "正式运行")
                        let modeColor: Color = !taskCfg.enabled ? .secondary : (effectiveDry ? .orange : .green)
                        Text(modeText)
                            .font(.caption2.weight(.semibold))
                            .padding(.horizontal, 7)
                            .padding(.vertical, 2)
                            .background(modeColor.opacity(0.14))
                            .foregroundStyle(modeColor)
                            .clipShape(Capsule())
                    }
                    .buttonStyle(.plain)
                    .disabled(!taskCfg.enabled || vm.config.global.dryRun)
                    .help(
                        !taskCfg.enabled ? "开启该通道后可切换运行模式" :
                        (vm.config.global.dryRun ? "当前已开启全局演练模式，请先在「偏好设置 → 通用」关闭" :
                         (taskCfg.dryRun ? "点击解锁为正式运行（需确认）" : "点击切回仅预览保护"))
                    )

                    if let issue {
                        Text(issue)
                            .font(.caption2.weight(.semibold))
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(Color.red.opacity(0.14))
                            .foregroundStyle(.red)
                            .clipShape(Capsule())
                    }
                    if fails > 0 {
                        Text("连续失败 \(fails) 次")
                            .font(.caption2.weight(.semibold).monospacedDigit())
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background((fails >= 2 ? Color.red : Color.orange).opacity(0.14))
                            .foregroundStyle(fails >= 2 ? .red : .orange)
                            .clipShape(Capsule())
                    }
                }

                Text(subtitle)
                    .font(.caption)
                    .foregroundStyle(fails > 0 ? .orange : .secondary)
                    .lineLimit(1)

                if !src.lastErr.isEmpty {
                    Text("最近错误：\(RuntimeDisplayFormatter.humanizeError(src.lastErr, chatNames: vm.chatNameLookup))")
                        .font(.caption2)
                        .foregroundStyle(.red)
                        .lineLimit(1)
                }
            }

            Spacer(minLength: 8)

            if isRunning {
                HStack(spacing: 8) {
                    Text("运行中 \(vm.elapsedDurationText(for: key, at: now))")
                        .font(.caption.monospacedDigit())
                        .foregroundStyle(.blue)
                    Button("中止") {
                        pendingKillTaskId = key
                    }
                    .controlSize(.small)
                    .tint(.red)
                }
            } else {
                Button("立即运行") {
                    vm.runTask(key, dryRun: taskCfg.dryRun)
                }
                .controlSize(.small)
            }
        }
    }

    private func taskStatusSubtitle(
        enabled: Bool,
        src: SourceHealth,
        cursor: CursorRecord?,
        latestOkRunAt: String?,
        fails: Int,
        isRunning: Bool
    ) -> String {
        if isRunning {
            return "正在执行本轮巡检与整理…"
        }
        if !enabled {
            return "通道已关闭，开启后将按计划自动巡检"
        }
        let sample = WorkspaceTheme.humanizeSample(src.lastSample)
        if src.status == "skipped" {
            return sample.isEmpty ? "本轮已跳过（请在偏好设置检查配置）" : sample
        }
        // `health.json` omits idle timestamp churn via `semantically_eq`, so include `vm.runs`.
        let lastOkRaw = latestTimestamp(latestOkRunAt, cursor?.lastOkFetchedAt, src.lastOkFetchedAt)
        let lastOkHuman = (lastOkRaw == "—") ? "" : WorkspaceTheme.humanRelativeTime(lastOkRaw)
        if !lastOkHuman.isEmpty && !sample.isEmpty {
            return "上次成功：\(lastOkHuman) · \(sample)"
        }
        if !lastOkHuman.isEmpty {
            return "上次成功：\(lastOkHuman) · 暂无新增消息"
        }
        if !sample.isEmpty {
            return sample
        }
        if !vm.isDaemonAlive {
            return "后台服务未启动（可点击右侧「立即运行」手动巡检）"
        }
        return fails > 0 ? "最近一次巡检未完成，请检查下方错误或点击重跑" : "等待首次运行"
    }

    private func latestTimestamp(_ candidates: String?...) -> String {
        var bestRaw = ""
        var bestDate: Date?
        for raw in candidates {
            guard let trimmed = raw?.trimmingCharacters(in: .whitespacesAndNewlines), !trimmed.isEmpty else {
                continue
            }
            if let date = RuntimeDisplayFormatter.parseTimestamp(trimmed) {
                if bestDate == nil || date > bestDate! {
                    bestDate = date
                    bestRaw = trimmed
                }
            } else if bestRaw.isEmpty {
                bestRaw = trimmed
            }
        }
        return bestRaw.isEmpty ? "—" : bestRaw
    }
}

struct LiveModeUnlockSheet: View {
    @ObservedObject var vm: WorkbenchViewModel
    let target: LiveUnlockTarget
    @Environment(\.dismiss) private var dismiss

    @State private var acknowledgedRisk: Bool = false
    @State private var confirmPhrase: String = ""

    private var invoicePipelineRequiresApprovalCode: Bool {
        switch target {
        case .global:
            return vm.config.tasks[WorkbenchTaskID.pipelineInvoice.rawValue]?.enabled ?? false
        case .task(let taskId):
            return taskId == WorkbenchTaskID.pipelineInvoice.rawValue
        }
    }

    private var hasValidApprovalCode: Bool {
        !vm.config.channels.invoice.approvalCode.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    private var approvalCodeBlocked: Bool {
        invoicePipelineRequiresApprovalCode && !hasValidApprovalCode
    }

    private var phraseMatches: Bool {
        let trimmed = confirmPhrase.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed == "确认实跑" || trimmed.uppercased() == "CONFIRM LIVE"
    }

    private var canConfirm: Bool {
        !approvalCodeBlocked && acknowledgedRisk && phraseMatches
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack {
                Image(systemName: "exclamationmark.shield.fill")
                    .font(.title2)
                    .foregroundStyle(.orange)
                Text(target.title)
                    .font(.title3.bold())
                Spacer()
                Button("取消") { dismiss() }
            }

            Text("关闭仅预览模式后，系统将允许向飞书发送真实提醒卡片、推进同步进度并提交经你确认的报销审批单。")
                .font(.subheadline)
                .foregroundStyle(.secondary)

            if approvalCodeBlocked {
                HStack(alignment: .top, spacing: 8) {
                    Image(systemName: "xmark.octagon.fill")
                        .foregroundStyle(.red)
                    VStack(alignment: .leading, spacing: 4) {
                        Text("安全拦截：尚未填写审批模板码")
                            .font(.subheadline.bold())
                            .foregroundStyle(.red)
                        Text("当前发票流水线已启用或正在解锁，必须先在「偏好设置 → 发票报销」中填写有效的飞书审批模板编号并保存，方可切换为正式运行。")
                            .font(.caption)
                    }
                }
                .padding(10)
                .background(Color.red.opacity(0.10))
                .clipShape(RoundedRectangle(cornerRadius: 8))
            }

            Divider()

            Toggle(isOn: $acknowledgedRisk) {
                Text("第 1 步：我已核对白名单、出站脱敏规则及审批模板码，确认切换为正式运行")
                    .font(.subheadline)
            }
            .disabled(approvalCodeBlocked)

            VStack(alignment: .leading, spacing: 6) {
                Text("第 2 步：输入「确认实跑」以继续")
                    .font(.subheadline)
                TextField("", text: $confirmPhrase, prompt: Text("请输入：确认实跑"))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .multilineTextAlignment(.leading)
                    .accessibilityLabel("输入确认实跑")
                    .disabled(approvalCodeBlocked)
            }

            HStack {
                Spacer()
                Button("取消") {
                    dismiss()
                }
                Button("确认开启正式运行") {
                    switch target {
                    case .global:
                        vm.toggleGlobalDryRun(false)
                    case .task(let taskId):
                        vm.setTaskDryRun(taskId: taskId, dryRun: false)
                    }
                    dismiss()
                }
                .buttonStyle(.borderedProminent)
                .tint(.orange)
                .disabled(!canConfirm)
            }
        }
        .padding(18)
        .frame(width: 520)
    }
}

struct InvoiceUnlockModalView: View {
    @ObservedObject var vm: WorkbenchViewModel
    @Environment(\.dismiss) private var dismiss

    @State private var resultMessage: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text("解锁待核对卡单")
                    .font(.title3.bold())
                Spacer()
                Button("关闭") { dismiss() }
            }

            Text("将原子更新挂起审批状态。请先在飞书审批列表中核实对应报销单是否已真实创建，再在对应行单独填写与确认。")
                .font(.caption)
                .foregroundStyle(.secondary)

            List(vm.pendingSubmitJobs) { job in
                InvoiceUnlockJobRow(job: job, vm: vm, resultMessage: $resultMessage)
            }
            .frame(minHeight: 260)

            if let resultMessage {
                Text(resultMessage)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
        .padding()
        .frame(width: 780, height: 480)
    }
}

private struct InvoiceUnlockJobRow: View {
    let job: InvoiceJobRecord
    @ObservedObject var vm: WorkbenchViewModel
    @Binding var resultMessage: String?

    @State private var approvalCodeInput: String = ""
    @State private var pendingAction: UnlockAction?

    private enum UnlockAction {
        case submitted
        case allowRetry
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                VStack(alignment: .leading, spacing: 3) {
                    Text("单据 #\(job.id) · \(job.expenseType.isEmpty ? "待分类" : job.expenseType) · \(job.sellerName)")
                        .font(.headline)
                    Text("发票号: \(job.invoiceNumber.isEmpty ? "无" : job.invoiceNumber) | 金额: \(WorkbenchViewModel.formatYuan(job.amountCents, currency: job.currency)) | 更新: \(job.updatedAt)")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                Spacer()
            }

            HStack(spacing: 8) {
                TextField("", text: $approvalCodeInput, prompt: Text("仅此单据：如已创建，填写飞书审批单号"))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .multilineTextAlignment(.leading)
                    .accessibilityLabel("飞书审批单号")
                Button("已创建补单号") {
                    pendingAction = .submitted
                }
                .disabled(approvalCodeInput.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                Button("未创建允许重提") {
                    pendingAction = .allowRetry
                }
            }
        }
        .padding(.vertical, 6)
        .confirmationDialog(
            pendingAction == .submitted ? "确认补录审批单号？" : "确认允许重新提单？",
            isPresented: Binding(
                get: { pendingAction != nil },
                set: { if !$0 { pendingAction = nil } }
            ),
            titleVisibility: .visible
        ) {
            Button(pendingAction == .submitted ? "确认已创建并补单号" : "确认未创建并允许重提", role: .destructive) {
                let action = pendingAction
                pendingAction = nil
                let code = approvalCodeInput.trimmingCharacters(in: .whitespacesAndNewlines)
                Task {
                    let res = await vm.unlockInvoiceJob(
                        jobId: job.id,
                        resolution: action == .submitted ? "submitted" : "allow-retry",
                        approvalCode: action == .submitted ? code : nil
                    )
                    switch res {
                    case .success(let msg): resultMessage = msg
                    case .failure(let err): resultMessage = err.localizedDescription
                    }
                }
            }
            Button("取消", role: .cancel) {
                pendingAction = nil
            }
        } message: {
            Text(
                pendingAction == .submitted
                    ? "我已在飞书核实单据 #\(job.id) 已创建，补录审批单号「\(approvalCodeInput.trimmingCharacters(in: .whitespacesAndNewlines))」。"
                    : "我已在飞书核实单据 #\(job.id) 尚未创建，允许重新发起审批（避免重复提单）。"
            )
        }
    }
}
