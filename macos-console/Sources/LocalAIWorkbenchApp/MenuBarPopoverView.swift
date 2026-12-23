import AppKit
import SwiftUI
import UniformTypeIdentifiers
import WorkbenchBridge

public struct MenuBarPopoverView: View {
    @ObservedObject var vm: WorkbenchViewModel
    let openMainWindow: (WorkspaceSection?) -> Void

    @Environment(\.openSettings) private var openSettings
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var selectedTab: PopoverTab = .focus
    @State private var focusFilter: FocusFilter = .allOpen
    @State private var expandedItemId: Int64?
    @State private var expandedPromiseId: Int64?
    @State private var hoveredTaskId: String?
    @State private var isHandCursorActive = false
    @State private var showPauseConfirm: Bool = false
    @State private var showCancelRecordConfirm: Bool = false

    enum PopoverTab: String, CaseIterable, Identifiable {
        case focus = "今日聚焦"
        case status = "运行状态"

        var id: String { rawValue }
    }

    enum FocusFilter: String, CaseIterable, Identifiable {
        case allOpen = "全部"
        case p0 = "紧急"
        case p1 = "高优"
        case iOwe = "我承诺"
        case theyOwe = "承诺我"

        var id: String { rawValue }

        var isPromiseFilter: Bool {
            self == .iOwe || self == .theyOwe
        }
    }

    public init(vm: WorkbenchViewModel, openMainWindow: @escaping (WorkspaceSection?) -> Void) {
        self.vm = vm
        self.openMainWindow = openMainWindow
    }

    public init(vm: WorkbenchViewModel, openMainWindow: @escaping () -> Void) {
        self.vm = vm
        self.openMainWindow = { _ in openMainWindow() }
    }

    private var myOpenItems: [ItemRecord] {
        let aliases = vm.config.persona.selfAliases
        return vm.openItems.filter { $0.isPotentiallyMine(selfAliases: aliases) }
    }

    private var openP0Items: [ItemRecord] {
        myOpenItems.filter { $0.priority == "P0" }
    }

    private var openP1Items: [ItemRecord] {
        myOpenItems.filter { $0.priority == "P1" }
    }

    private var openIOwePromises: [PromiseRecord] {
        vm.openPromises.filter(\.isIOwe)
    }

    private var openTheyOwePromises: [PromiseRecord] {
        vm.openPromises.filter(\.isTheyOwe)
    }

    private var failedTaskCount: Int {
        vm.failedTaskCount
    }

    private var visibleItems: [ItemRecord] {
        switch focusFilter {
        case .allOpen: return ItemRecord.sortedDeprioritizingSnoozed(myOpenItems)
        case .p0: return ItemRecord.sortedDeprioritizingSnoozed(openP0Items)
        case .p1: return ItemRecord.sortedDeprioritizingSnoozed(openP1Items)
        case .iOwe, .theyOwe: return []
        }
    }

    private var visiblePromises: [PromiseRecord] {
        switch focusFilter {
        case .iOwe: return openIOwePromises
        case .theyOwe: return openTheyOwePromises
        case .allOpen, .p0, .p1: return []
        }
    }

    public var body: some View {
        ZStack {
            VStack(alignment: .leading, spacing: 10) {
                // Crisp 2-segment header: Title + clear tab picker + refresh & more menu
                HStack(spacing: 8) {
                    Text("AI助理")
                        .font(.headline)

                    Picker("视图", selection: $selectedTab) {
                        ForEach(PopoverTab.allCases) { tab in
                            Text(tab.rawValue).tag(tab)
                        }
                    }
                    .labelsHidden()
                    .pickerStyle(.segmented)
                    .frame(width: 148)

                    Spacer(minLength: 4)

                    Button {
                        Task { await vm.refreshAll() }
                    } label: {
                        Image(systemName: "arrow.clockwise")
                            .font(.system(size: 12, weight: .medium))
                            .foregroundStyle(.secondary)
                            .frame(width: 24, height: 24)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .help("刷新最新待办与后台状态")
                    .accessibilityLabel("刷新")

                    Menu {
                        Button {
                            NSApp.activate(ignoringOtherApps: true)
                            openSettings()
                        } label: {
                            Label("偏好设置…", systemImage: "gearshape")
                        }
                        Divider()
                        Button(role: .destructive) {
                            DispatchQueue.main.async {
                                if let delegate = WorkbenchAppDelegate.shared {
                                    delegate.requestQuitWithChoice()
                                } else {
                                    NSApp.terminate(nil)
                                }
                            }
                        } label: {
                            Label("退出 AI助理…", systemImage: "power")
                        }
                    } label: {
                        Image(systemName: "ellipsis.circle")
                            .font(.system(size: 12, weight: .medium))
                            .foregroundStyle(.secondary)
                            .frame(width: 24, height: 24)
                            .contentShape(Rectangle())
                    }
                    .menuStyle(.borderlessButton)
                    .menuIndicator(.hidden)
                    .fixedSize()
                    .help("更多操作")
                    .accessibilityLabel("更多操作")
                }

                Divider()

                if vm.isOfflinePaused && !(vm.config.global.paused || vm.health.globalPaused) {
                    HStack(spacing: 6) {
                        Image(systemName: "wifi.slash")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                        Text("离线暂停中：恢复联网后自动继续巡检与总结")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                        Spacer(minLength: 0)
                    }
                    .padding(.horizontal, 8)
                    .padding(.vertical, 5)
                    .background(Color.secondary.opacity(0.10))
                    .clipShape(RoundedRectangle(cornerRadius: 6, style: .continuous))
                }

                if selectedTab == .focus {
                    focusTabContent
                } else {
                    runtimeStatusTabContent
                }

                if let err = vm.errorBanner {
                    Label(RuntimeDisplayFormatter.humanizeError(err, chatNames: vm.chatNameLookup), systemImage: "exclamationmark.circle.fill")
                        .font(.caption2)
                        .foregroundStyle(.red)
                        .lineLimit(2)
                } else if let banner = vm.statusBanner {
                    Text(banner)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }

                Divider()

                // Compact Footer (shared, uniform height across both tabs)
                HStack(spacing: 8) {
                    Button {
                        openMainWindow(.overview)
                    } label: {
                        Label("今日晨报", systemImage: "newspaper")
                            .lineLimit(1)
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.regular)
                    .fixedSize(horizontal: true, vertical: false)

                    MenuBarRecordFooterControl(
                        vm: vm,
                        recorder: vm.audioRecorder,
                        onRequestCancel: { showCancelRecordConfirm = true }
                    )

                    Spacer(minLength: 8)

                    Button {
                        openMainWindow(nil)
                    } label: {
                        Text("打开工作台")
                            .lineLimit(1)
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.regular)
                    .fixedSize(horizontal: true, vertical: false)
                }
            }
            .padding(14)

            // Frosted drop overlay ONLY while actively dragging audio files over the popover
            if vm.isDropTargeted {
                ZStack {
                    Rectangle()
                        .fill(.ultraThinMaterial)
                    VStack(spacing: 8) {
                        Image(systemName: "waveform.badge.plus")
                            .font(.system(size: 30, weight: .medium))
                            .foregroundStyle(Color.accentColor)
                        Text("拖放录音文件导入语音收件箱")
                            .font(.headline)
                        Text(".m4a · .mp3 · .wav · .ogg · .opus · .flac · .aac")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    .padding(20)
                }
                .overlay(
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .strokeBorder(Color.accentColor, style: StrokeStyle(lineWidth: 2, dash: [6, 4]))
                        .padding(8)
                )
                .transition(.opacity)
            }
        }
        .frame(width: 404)
        .animation(reduceMotion ? nil : .easeInOut(duration: 0.15), value: vm.isDropTargeted)
        .onDrop(of: [UTType.fileURL], isTargeted: $vm.isDropTargeted) { providers in
            AudioDropHelper.handleProviders(providers, vm: vm)
        }
        .confirmationDialog(
            vm.config.global.paused ? "确定恢复全局后台巡检？" : "确定全局暂停全部后台任务？",
            isPresented: $showPauseConfirm,
            titleVisibility: .visible
        ) {
            Button(vm.config.global.paused ? "确认恢复" : "确认暂停", role: vm.config.global.paused ? nil : .destructive) {
                vm.toggleGlobalPause()
            }
            Button("取消", role: .cancel) {}
        } message: {
            Text(vm.config.global.paused ? "恢复后，各已启用通道将重新按计划运行。" : "暂停期间所有定时巡检与提醒推送都会停止，直到手动恢复。")
        }
        .confirmationDialog(
            "确定放弃当前录音？",
            isPresented: $showCancelRecordConfirm,
            titleVisibility: .visible
        ) {
            Button("放弃录音", role: .destructive) {
                Task { await vm.audioRecorder.cancel() }
            }
            Button("继续录制", role: .cancel) {}
        } message: {
            Text("当前未保存的录音数据将被丢弃，无法撤销。")
        }
    }

    // MARK: - Tab 1: Focus ("今日聚焦")

    private var focusTabContent: some View {
        VStack(alignment: .leading, spacing: 10) {
            // Single-row 5-filter bar with subtle divider between items & promises
            HStack(spacing: 4) {
                filterPill(.allOpen, count: filterCount(.allOpen))
                filterPill(.p0, count: filterCount(.p0))
                filterPill(.p1, count: filterCount(.p1))
                Divider().frame(height: 14).padding(.horizontal, 2)
                filterPill(.iOwe, count: filterCount(.iOwe))
                filterPill(.theyOwe, count: filterCount(.theyOwe))
            }
            .frame(maxWidth: .infinity)

            // Fixed-height interactive list (prevents 0px collapse in MenuBarExtra and height bounce)
            ZStack(alignment: .bottom) {
                if focusFilter.isPromiseFilter {
                    if visiblePromises.isEmpty {
                        emptyFocusState(
                            title: focusFilter == .iOwe ? "没有我欠别人的待办承诺" : "没有别人欠我的待办承诺",
                            subtitle: "聊天与邮件中识别的新承诺会自动汇总到此。"
                        )
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                    } else {
                        ScrollView {
                            LazyVStack(spacing: 6) {
                                ForEach(visiblePromises) { promise in
                                    popoverPromiseRow(promise)
                                }
                            }
                            .padding(.vertical, 1)
                            .padding(.bottom, vm.undoBanner != nil ? 46 : 2)
                        }
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                    }
                } else {
                    if visibleItems.isEmpty {
                        emptyFocusState(
                            title: "当前没有待处理事项",
                            subtitle: focusFilter == .allOpen ? "所有待办已清零，可查看今日晨报。" : "当前筛选下已无未结事项。"
                        )
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                    } else {
                        ScrollView {
                            LazyVStack(spacing: 6) {
                                ForEach(visibleItems) { item in
                                    popoverItemRow(item)
                                }
                            }
                            .padding(.vertical, 1)
                            .padding(.bottom, vm.undoBanner != nil ? 46 : 2)
                        }
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                    }
                }

                if let undo = vm.undoBanner {
                    UndoToastBar(
                        toast: undo,
                        onUndo: { vm.undoLastStatusChange() },
                        onDismiss: { vm.dismissUndoBanner() }
                    )
                    .padding(.top, 4)
                    .transition(.move(edge: .bottom).combined(with: .opacity))
                }
            }
            .frame(maxWidth: .infinity)
            .frame(height: 340)
            .animation(reduceMotion ? nil : .easeInOut(duration: 0.18), value: vm.undoBanner?.id)
        }
    }

    private func filterCount(_ filter: FocusFilter) -> Int {
        switch filter {
        case .allOpen: return vm.myOpenItemsCount
        case .p0: return openP0Items.count
        case .p1: return openP1Items.count
        case .iOwe: return openIOwePromises.count
        case .theyOwe: return openTheyOwePromises.count
        }
    }

    private func filterPill(_ filter: FocusFilter, count: Int) -> some View {
        let isSelected = (focusFilter == filter)
        let badgeTint: Color = (filter == .p0 && count > 0) ? .red : (isSelected ? .primary : .secondary)

        return Button {
            focusFilter = filter
        } label: {
            HStack(spacing: 3) {
                Text(filter.rawValue)
                    .font(.caption.weight(isSelected ? .semibold : .regular))
                    .foregroundStyle(isSelected ? .primary : .secondary)
                Text("\(count)")
                    .font(.caption2.weight(.semibold).monospacedDigit())
                    .foregroundStyle(badgeTint)
            }
            .frame(maxWidth: .infinity)
            .padding(.horizontal, 6)
            .padding(.vertical, 5)
            .background(
                RoundedRectangle(cornerRadius: 7, style: .continuous)
                    .fill(isSelected ? Color.primary.opacity(0.10) : Color.primary.opacity(0.03))
            )
            .overlay(
                RoundedRectangle(cornerRadius: 7, style: .continuous)
                    .strokeBorder(isSelected ? Color.primary.opacity(0.14) : Color.clear, lineWidth: 0.75)
            )
        }
        .buttonStyle(.plain)
    }

    private func popoverItemRow(_ item: ItemRecord) -> some View {
        let isExpanded = (expandedItemId == item.id)
        let source = vm.readableSourceName(channel: item.channel, chatId: item.chatId, sourceRef: item.sourceRef)
        let subtitle = [item.entity, item.owner, source, item.due]
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty && $0 != "—" }
            .joined(separator: " · ")

        return VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .top, spacing: 8) {
                Button {
                    vm.updateItem(id: item.id, status: "done", allowUndo: true)
                } label: {
                    Image(systemName: "circle")
                        .font(.system(size: 15))
                        .foregroundStyle(.secondary)
                        .frame(width: 22, height: 22)
                }
                .buttonStyle(.plain)
                .help("立即标记完成（支持撤销）")
                .accessibilityLabel("标记「\(item.title)」完成")

                Button {
                    withAnimation(.easeInOut(duration: 0.16)) {
                        expandedItemId = isExpanded ? nil : item.id
                    }
                } label: {
                    VStack(alignment: .leading, spacing: 3) {
                        HStack(spacing: 5) {
                            Circle()
                                .fill(WorkspaceTheme.priorityColor(item.priority))
                                .frame(width: 6, height: 6)
                            if item.priority == "P0" || item.priority == "P1" {
                                Text(item.priority)
                                    .font(.caption2.weight(.bold))
                                    .foregroundStyle(WorkspaceTheme.priorityColor(item.priority))
                            }
                            Text(item.title)
                                .font(.subheadline.weight(.medium))
                                .foregroundStyle(.primary)
                                .lineLimit(1)
                            if let snoozePill = item.compactSnoozeLabel() {
                                Text(snoozePill)
                                    .font(.caption2.monospacedDigit())
                                    .padding(.horizontal, 5)
                                    .padding(.vertical, 1)
                                    .background(Color.orange.opacity(0.12))
                                    .foregroundStyle(.orange)
                                    .clipShape(Capsule())
                                    .fixedSize()
                            }
                            Spacer(minLength: 4)
                            Image(systemName: isExpanded ? "chevron.down" : "chevron.right")
                                .font(.caption2.weight(.semibold))
                                .foregroundStyle(.tertiary)
                        }
                        if !subtitle.isEmpty {
                            Text(subtitle)
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                                .lineLimit(1)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
            }

            if isExpanded {
                VStack(alignment: .leading, spacing: 6) {
                    if !item.summary.isEmpty {
                        Text(item.summary)
                            .font(.caption)
                            .foregroundStyle(.primary)
                            .lineSpacing(2)
                    }
                    if !item.actionNeeded.isEmpty {
                        HStack(alignment: .top, spacing: 5) {
                            Image(systemName: "lightbulb.fill")
                                .font(.caption2)
                                .foregroundStyle(Color.accentColor)
                                .padding(.top, 2)
                            Text(item.actionNeeded)
                                .font(.caption)
                                .foregroundStyle(.primary)
                        }
                        .padding(7)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(Color.accentColor.opacity(0.08))
                        .clipShape(RoundedRectangle(cornerRadius: 6, style: .continuous))
                    }
                    HStack(spacing: 8) {
                        Button("忽略") {
                            vm.updateItem(id: item.id, status: "ignored", allowUndo: true)
                            expandedItemId = nil
                        }
                        .controlSize(.mini)

                        Spacer()

                        Button("在工作台查看") {
                            vm.selectedItemId = item.id
                            openMainWindow(.items)
                        }
                        .buttonStyle(.link)
                        .font(.caption)
                    }
                }
                .padding(.leading, 30)
                .padding(.top, 2)
            }
        }
        .padding(.horizontal, 9)
        .padding(.vertical, 8)
        .background(Color.primary.opacity(isExpanded ? 0.055 : 0.03))
        .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
    }

    private func popoverPromiseRow(_ promise: PromiseRecord) -> some View {
        let isExpanded = (expandedPromiseId == promise.id)
        let dueColor = WorkspaceTheme.dueUrgencyColor(due: promise.due, status: promise.status)
        let source = vm.readableSourceName(channel: "", chatId: "", sourceRef: promise.sourceRef)
        let subtitle = [promise.counterpart, promise.owner, source]
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty && $0 != "—" }
            .joined(separator: " · ")

        return VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .top, spacing: 8) {
                Button {
                    vm.updatePromise(id: promise.id, status: "done", allowUndo: true)
                } label: {
                    Image(systemName: "circle")
                        .font(.system(size: 15))
                        .foregroundStyle(.secondary)
                        .frame(width: 22, height: 22)
                }
                .buttonStyle(.plain)
                .help("标记承诺已兑现（支持撤销）")
                .accessibilityLabel("标记承诺已兑现")

                Button {
                    withAnimation(.easeInOut(duration: 0.16)) {
                        expandedPromiseId = isExpanded ? nil : promise.id
                    }
                } label: {
                    VStack(alignment: .leading, spacing: 3) {
                        HStack(spacing: 5) {
                            Text(promise.isIOwe ? "我欠别人" : "别人欠我")
                                .font(.caption2.weight(.semibold))
                                .padding(.horizontal, 5)
                                .padding(.vertical, 1)
                                .background((promise.isIOwe ? Color.orange : Color.blue).opacity(0.14))
                                .foregroundStyle(promise.isIOwe ? .orange : .blue)
                                .clipShape(Capsule())
                            if !promise.due.isEmpty {
                                Text(promise.due)
                                    .font(.caption2.weight(dueColor == .red ? .semibold : .regular).monospacedDigit())
                                    .foregroundStyle(dueColor)
                            }
                            Spacer(minLength: 4)
                            Image(systemName: isExpanded ? "chevron.down" : "chevron.right")
                                .font(.caption2.weight(.semibold))
                                .foregroundStyle(.tertiary)
                        }
                        Text(promise.text)
                            .font(.subheadline.weight(.medium))
                            .foregroundStyle(.primary)
                            .lineLimit(isExpanded ? nil : 2)
                        if !subtitle.isEmpty {
                            Text(subtitle)
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                                .lineLimit(1)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
            }

            if isExpanded {
                VStack(alignment: .leading, spacing: 6) {
                    if !promise.resolutionNote.isEmpty {
                        Text("备注：\(promise.resolutionNote)")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    HStack {
                        Spacer()
                        Button("在工作台查看") {
                            vm.selectedPromiseId = promise.id
                            openMainWindow(.promises)
                        }
                        .buttonStyle(.link)
                        .font(.caption)
                    }
                }
                .padding(.leading, 30)
            }
        }
        .padding(.horizontal, 9)
        .padding(.vertical, 8)
        .background(Color.primary.opacity(isExpanded ? 0.055 : 0.03))
        .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
    }

    private func emptyFocusState(title: String, subtitle: String) -> some View {
        VStack(spacing: 6) {
            Image(systemName: "checkmark.seal")
                .font(.title2)
                .foregroundStyle(.green)
            Text(title)
                .font(.subheadline.weight(.medium))
            Text(subtitle)
                .font(.caption)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
        }
        .frame(maxWidth: .infinity)
        .padding(.vertical, 32)
        .padding(.horizontal, 12)
        .padding(.bottom, vm.undoBanner != nil ? 46 : 0)
    }

    // MARK: - Tab 2: Runtime Status ("运行状态")

    private var runtimeStatusTabContent: some View {
        let digestRunning = vm.runningTasks.contains(WorkbenchTaskID.jobDigestAndHealth.rawValue)

        let visibleReasons = vm.isOfflinePaused && !(vm.config.global.paused || vm.health.globalPaused)
            ? vm.statusReasons.filter { !$0.contains("当前无网络连接") }
            : vm.statusReasons

        return VStack(alignment: .leading, spacing: 10) {
            if !visibleReasons.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    ForEach(Array(visibleReasons.prefix(3)), id: \.self) { reason in
                        HStack(spacing: 5) {
                            Image(systemName: vm.overallStatus == .red ? "exclamationmark.circle.fill" : "info.circle.fill")
                                .font(.caption2)
                                .foregroundStyle(vm.overallStatus == .red ? .red : .orange)
                            Text(reason)
                                .font(.caption2)
                                .foregroundStyle(.primary)
                                .lineLimit(2)
                        }
                    }
                    if visibleReasons.count > 3 {
                        Text("另有 \(visibleReasons.count - 3) 项异常，点击下方通道查看详情")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    }
                    if (vm.config.tasks[WorkbenchTaskID.collectWhatsapp.rawValue]?.enabled ?? false) && !vm.health.checks.tccWhatsappOk {
                        Button("打开完全磁盘访问权限") {
                            vm.openFullDiskAccessSettings()
                        }
                        .font(.caption2)
                        .controlSize(.small)
                    }
                }
                .padding(.horizontal, 9)
                .padding(.vertical, 7)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .fill((vm.overallStatus == .red ? Color.red : Color.orange).opacity(0.09))
                )
            }

            if vm.runningTasks.isEmpty {
                taskStatusList(now: Date())
            } else {
                TimelineView(.periodic(from: .now, by: 1)) { context in
                    taskStatusList(now: context.date)
                }
            }

            // Compact 4-metric strip
            HStack(alignment: .top, spacing: 8) {
                summaryChip(
                    title: "待发队列",
                    value: "\(vm.queuedPendingCount)",
                    highlight: vm.queuedPendingCount > 0 ? .orange : .primary
                )
                summaryChip(
                    title: "待办发票",
                    value: "\(vm.invoiceSummary.totalActive)",
                    highlight: vm.invoiceSummary.pendingSubmit > 0 ? .orange : .primary
                )
                summaryChip(
                    title: "今日模型",
                    value: "\(vm.dailyLlmCalls)/\(vm.config.llm.dailyCallCap)",
                    subtitle: vm.dailyLlmTokens > 0 ? "约 \(RuntimeDisplayFormatter.compactTokenCount(vm.dailyLlmTokens)) Token" : nil,
                    highlight: vm.isLlmCircuitBreakerTripped ? .red : .primary
                )
                .help(
                    vm.dailyLlmTokens > 0
                        ? "今日调用 \(vm.dailyLlmCalls)/\(vm.config.llm.dailyCallCap) 次 · \(RuntimeDisplayFormatter.humanTokenCount(vm.dailyLlmTokens))"
                        : "今日调用 \(vm.dailyLlmCalls)/\(vm.config.llm.dailyCallCap) 次"
                )
                summaryChip(
                    title: "后台状态",
                    value: vm.isDaemonAlive ? "在线" : "未启",
                    highlight: vm.isDaemonAlive ? .green : .secondary
                )
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 8)
            .background(
                RoundedRectangle(cornerRadius: 8, style: .continuous)
                    .fill(Color.primary.opacity(0.04))
            )

            HStack {
                Text("全局总暂停")
                    .font(.subheadline)
                Spacer()
                Toggle(
                    "全局总暂停",
                    isOn: Binding(
                        get: { vm.config.global.paused },
                        set: { _ in showPauseConfirm = true }
                    )
                )
                .labelsHidden()
                .toggleStyle(.switch)
                .controlSize(.small)
                .disabled(vm.isTogglingPause)
            }

            HStack(spacing: 8) {
                Button {
                    vm.runInspectionNow()
                } label: {
                    Label("立即巡检", systemImage: "play.circle")
                        .lineLimit(1)
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.bordered)
                .controlSize(.regular)

                Button {
                    vm.retryFailedTasks()
                } label: {
                    Label("重跑失败", systemImage: "arrow.clockwise")
                        .lineLimit(1)
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.bordered)
                .controlSize(.regular)
                .tint(failedTaskCount > 0 ? .orange : nil)
                .disabled(failedTaskCount == 0)

                Button {
                    vm.regenerateDailyDigest()
                } label: {
                    Label("重新生成晨报", systemImage: "sparkles")
                        .lineLimit(1)
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.bordered)
                .controlSize(.regular)
                .disabled(digestRunning)
            }
        }
        .padding(.vertical, 2)
        .frame(maxWidth: .infinity, alignment: .topLeading)
        .onDisappear {
            resetHoverCursor()
        }
    }

    private func resetHoverCursor() {
        hoveredTaskId = nil
        if isHandCursorActive {
            NSCursor.arrow.set()
            isHandCursorActive = false
        }
    }

    @ViewBuilder
    private func taskStatusList(now: Date) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            ForEach(WorkbenchTaskID.allCases) { task in
                let enabled = vm.config.tasks[task.rawValue]?.enabled ?? false
                let fails = vm.sourceConsecutiveFails(task.rawValue)
                let isRunning = vm.runningTasks.contains(task.rawValue)
                let issue = vm.taskRowIssue(for: task)
                let src = vm.sourceHealth(for: task.rawValue)
                let hasFetched = !src.lastOkFetchedAt.isEmpty
                let isDryRunOk = src.status == "dry_run"
                let isSkipped = src.status == "skipped"
                let pendingFirstRun = enabled && !hasFetched && !isDryRunOk && !isSkipped && fails == 0 && issue == nil
                let isHovered = (hoveredTaskId == task.rawValue)

                Button {
                    resetHoverCursor()
                    vm.selectedRuntimeTab = .channels
                    vm.requestedRuntimeTaskId = task.rawValue
                    openMainWindow(.runtime)
                } label: {
                    HStack(spacing: 8) {
                        TaskStatusIndicator(
                            enabled: enabled,
                            fails: fails,
                            running: isRunning,
                            blocked: issue != nil,
                            pendingFirstRun: pendingFirstRun || isSkipped || (enabled && !vm.isDaemonAlive)
                        )
                        Text(task.shortName)
                            .font(.subheadline)
                            .foregroundStyle(enabled || isRunning ? .primary : .secondary)
                            .lineLimit(1)
                        Spacer()
                        if isRunning {
                            Text("运行中 \(vm.elapsedDurationText(for: task.rawValue, at: now))")
                                .font(.caption.monospacedDigit())
                                .foregroundStyle(.blue)
                        } else if let issue {
                            Text(issue)
                                .font(.caption)
                                .foregroundStyle(.red)
                        } else if fails >= 2 {
                            Text("失败 \(fails)")
                                .font(.caption.monospacedDigit())
                                .foregroundStyle(.red)
                        } else if fails == 1 {
                            Text("失败 1")
                                .font(.caption.monospacedDigit())
                                .foregroundStyle(.orange)
                        } else if !enabled {
                            Text("已关闭")
                                .font(.caption)
                                .foregroundStyle(.tertiary)
                        } else if !vm.isDaemonAlive {
                            Text("后台未启")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        } else if isDryRunOk {
                            Text("仅预览正常")
                                .font(.caption)
                                .foregroundStyle(.orange)
                        } else if isSkipped {
                            Text(src.lastSample.localizedCaseInsensitiveContains("whitelist") ? "白名单为空" : "已跳过")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        } else if !hasFetched {
                            Text("待首次运行")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        } else {
                            Text("正常")
                                .font(.caption)
                                .foregroundStyle(.green)
                        }
                        Image(systemName: "chevron.right")
                            .font(.system(size: 10, weight: .semibold))
                            .foregroundStyle(isHovered ? .secondary : .tertiary)
                    }
                    .padding(.horizontal, 6)
                    .padding(.vertical, 4)
                    .background(
                        RoundedRectangle(cornerRadius: 6, style: .continuous)
                            .fill(isHovered ? Color.primary.opacity(0.06) : Color.clear)
                    )
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .onHover { hovering in
                    if hovering {
                        hoveredTaskId = task.rawValue
                        if !isHandCursorActive {
                            NSCursor.pointingHand.set()
                            isHandCursorActive = true
                        }
                    } else if hoveredTaskId == task.rawValue {
                        resetHoverCursor()
                    }
                }
                .help("点击查看「\(task.shortName)」运行详情")
            }
        }
        .padding(.horizontal, -6)
    }

    private func summaryChip(title: String, value: String, subtitle: String? = nil, highlight: Color) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(value)
                .font(.callout.weight(.semibold).monospacedDigit())
                .foregroundStyle(highlight)
                .lineLimit(1)
                .minimumScaleFactor(0.8)
            Text(title)
                .font(.caption2)
                .foregroundStyle(.secondary)
            if let subtitle, !subtitle.isEmpty {
                Text(subtitle)
                    .font(.system(size: 10).monospacedDigit())
                    .foregroundStyle(.tertiary)
                    .lineLimit(1)
                    .minimumScaleFactor(0.85)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

/// Leaf subview observing `RealtimeAudioRecorder` directly so 1s timer ticks and
/// audio-level updates never invalidate the main popover item/promise lists.
private struct MenuBarRecordFooterControl: View {
    @ObservedObject var vm: WorkbenchViewModel
    @ObservedObject var recorder: RealtimeAudioRecorder
    let onRequestCancel: () -> Void

    private static func formatRecordingElapsed(_ sec: Int) -> String {
        let clamped = max(0, sec)
        return String(format: "%02d:%02d", clamped / 60, clamped % 60)
    }

    var body: some View {
        if recorder.isRecording {
            HStack(spacing: 6) {
                Button {
                    Task {
                        if let savedURL = await recorder.stopAndFinalize() {
                            vm.refreshPendingVoiceFiles()
                            vm.statusBanner = "已保存录音 \(savedURL.lastPathComponent)，正在触发转写…"
                            vm.errorBanner = nil
                            vm.runTask(WorkbenchTaskID.pipelineVoice.rawValue)
                        } else if let err = recorder.lastError, !err.isEmpty {
                            vm.errorBanner = err
                        }
                    }
                } label: {
                    HStack(spacing: 5) {
                        Image(systemName: "stop.circle.fill")
                            .foregroundStyle(.red.opacity(0.85))
                        Text("停止 \(Self.formatRecordingElapsed(recorder.elapsedSec))")
                            .monospacedDigit()
                            .lineLimit(1)
                    }
                }
                .buttonStyle(.bordered)
                .tint(.red.opacity(0.75))
                .controlSize(.regular)
                .fixedSize(horizontal: true, vertical: false)
                .disabled(recorder.isTransitioning)

                Button(action: onRequestCancel) {
                    Image(systemName: "trash")
                }
                .buttonStyle(.bordered)
                .controlSize(.regular)
                .help("放弃当前录音")
                .accessibilityLabel("取消录音")
                .disabled(recorder.isTransitioning)
            }
        } else {
            Button {
                Task {
                    let ok = await recorder.start()
                    if ok {
                        vm.errorBanner = nil
                    } else if let err = recorder.lastError, !err.isEmpty {
                        vm.errorBanner = err
                    }
                }
            } label: {
                Label("开始录音", systemImage: "record.circle")
                    .lineLimit(1)
            }
            .buttonStyle(.bordered)
            .controlSize(.regular)
            .fixedSize(horizontal: true, vertical: false)
            .disabled(recorder.isTransitioning || vm.runningTasks.contains(WorkbenchTaskID.pipelineVoice.rawValue))
        }
    }
}
