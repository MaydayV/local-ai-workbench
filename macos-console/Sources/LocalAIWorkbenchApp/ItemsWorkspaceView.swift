import SwiftUI
import WorkbenchBridge

public struct ItemsWorkspaceView: View {
    @ObservedObject var vm: WorkbenchViewModel

    @State private var searchText: String = ""
    @State private var statusFilter: ItemStatusFilter = .open
    @State private var ownerFilter: ItemOwnerFilter = .mine
    @State private var priorityFilter: String = ""
    @State private var entityFilter: String = ""
    @State private var noteDraft: String = ""
    @State private var lastSyncedNote: String = ""
    @State private var draftOwnerItemId: Int64?
    @State private var lastAppliedResetToken: Int = 0
    @State private var pendingSwitchItemId: Int64?
    @State private var pendingSwitchSourceId: Int64?
    @State private var pendingSwitchDraft: String = ""
    @State private var showUnsavedNoteDialog: Bool = false
    @State private var notMineTargetItem: ItemRecord?
    @State private var isSavingNote: Bool = false
    @State private var pendingSelectionGuard: SelectionGuard = .none

    private enum SelectionGuard {
        case none, sync, skip
    }

    enum ItemStatusFilter: String, CaseIterable, Identifiable {
        case open = "待办"
        case done = "已完成"
        case ignored = "已忽略"
        case all = "全部"

        var id: String { rawValue }
    }

    enum ItemOwnerFilter: String, CaseIterable, Identifiable {
        case mine = "与我有关"
        case others = "他人跟进"
        case all = "全部"

        var id: String { rawValue }
    }

    public init(vm: WorkbenchViewModel) {
        self.vm = vm
    }

    private var availableEntities: [String] {
        let set = Set(
            vm.items
                .map { $0.entity.trimmingCharacters(in: .whitespacesAndNewlines) }
                .filter { !$0.isEmpty }
        )
        return set.sorted { $0.localizedCompare($1) == .orderedAscending }
    }

    private var filteredItems: [ItemRecord] {
        let query = searchText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let matching = vm.items.filter { item in
            switch statusFilter {
            case .open: if item.status != "open" { return false }
            case .done: if item.status != "done" { return false }
            case .ignored: if item.status != "ignored" { return false }
            case .all: break
            }
            let aliases = vm.config.persona.selfAliases
            switch ownerFilter {
            case .mine:
                if statusFilter == .open && !item.isPotentiallyMine(selfAliases: aliases) { return false }
            case .others:
                if item.isPotentiallyMine(selfAliases: aliases) { return false }
            case .all:
                break
            }
            if !priorityFilter.isEmpty && item.priority.uppercased() != priorityFilter {
                return false
            }
            if !entityFilter.isEmpty && item.entity.trimmingCharacters(in: .whitespacesAndNewlines) != entityFilter {
                return false
            }
            if query.isEmpty { return true }
            let source = vm.readableSourceName(channel: item.channel, chatId: item.chatId, sourceRef: item.sourceRef).lowercased()
            return item.title.lowercased().contains(query)
                || item.summary.lowercased().contains(query)
                || item.entity.lowercased().contains(query)
                || item.owner.lowercased().contains(query)
                || item.actionNeeded.lowercased().contains(query)
                || source.contains(query)
        }
        return ItemRecord.sortedDeprioritizingSnoozed(matching)
    }

    private var selectedItem: ItemRecord? {
        if hasUnsavedNoteDraft, let ownerId = draftOwnerItemId,
           let owner = vm.items.first(where: { $0.id == ownerId }) {
            return owner
        }
        if let id = vm.selectedItemId, let found = filteredItems.first(where: { $0.id == id }) {
            return found
        }
        return filteredItems.first
    }

    private var hasUnsavedNoteDraft: Bool {
        guard draftOwnerItemId != nil else { return false }
        return WorkbenchViewModel.normalizeResolutionNote(noteDraft) != lastSyncedNote
    }

    private var listSelectionBinding: Binding<Int64?> {
        Binding<Int64?>(
            get: { vm.selectedItemId },
            set: { newId in
                requestSelectItem(newId)
            }
        )
    }

    public var body: some View {
        HSplitView {
            leftListPane
                .frame(minWidth: 330, idealWidth: 410, maxWidth: 520)

            rightDetailPane
                .frame(minWidth: 380, maxWidth: .infinity, maxHeight: .infinity)
        }
        .onAppear {
            if vm.itemFilterResetToken != lastAppliedResetToken {
                clearAllFilters()
                lastAppliedResetToken = vm.itemFilterResetToken
            }
            if !vm.itemPriorityQuickFilter.isEmpty {
                searchText = ""
                entityFilter = ""
                ownerFilter = .mine
                priorityFilter = vm.itemPriorityQuickFilter
                statusFilter = .open
                vm.itemPriorityQuickFilter = ""
            }
            syncSelectionAndDraft()
        }
        .onChange(of: vm.itemFilterResetToken) { _, nextToken in
            if nextToken != lastAppliedResetToken {
                lastAppliedResetToken = nextToken
                clearAllFilters()
                reconcileSelectionWithFilter()
            }
        }
        .onChange(of: vm.itemPriorityQuickFilter) { _, next in
            if !next.isEmpty {
                searchText = ""
                entityFilter = ""
                ownerFilter = .mine
                priorityFilter = next
                statusFilter = .open
                vm.itemPriorityQuickFilter = ""
                reconcileSelectionWithFilter()
            }
        }
        .onChange(of: vm.selectedItemId) { _, newId in
            switch pendingSelectionGuard {
            case .skip:
                pendingSelectionGuard = .none
                return
            case .sync:
                pendingSelectionGuard = .none
                syncDraftFromSelected()
                return
            case .none:
                break
            }
            if newId == draftOwnerItemId { return }
            if isSavingNote, let ownerId = draftOwnerItemId {
                pendingSelectionGuard = .skip
                vm.selectedItemId = ownerId
                return
            }
            if hasUnsavedNoteDraft, let ownerId = draftOwnerItemId {
                pendingSwitchItemId = newId
                pendingSwitchSourceId = ownerId
                pendingSwitchDraft = WorkbenchViewModel.normalizeResolutionNote(noteDraft)
                pendingSelectionGuard = .skip
                vm.selectedItemId = ownerId
                showUnsavedNoteDialog = true
            } else {
                syncDraftFromSelected()
            }
        }
        .onChange(of: vm.items) { _, _ in
            reconcileSelectionWithFilter()
            if let current = selectedItem {
                if current.id != draftOwnerItemId {
                    if !hasUnsavedNoteDraft {
                        syncDraft(from: current)
                    }
                } else if !hasUnsavedNoteDraft {
                    syncDraft(from: current)
                }
            } else if !hasUnsavedNoteDraft {
                syncDraft(from: nil)
            }
        }
        .onChange(of: statusFilter) { _, _ in reconcileSelectionWithFilter() }
        .onChange(of: ownerFilter) { _, _ in reconcileSelectionWithFilter() }
        .onChange(of: priorityFilter) { _, _ in reconcileSelectionWithFilter() }
        .onChange(of: entityFilter) { _, _ in reconcileSelectionWithFilter() }
        .onChange(of: searchText) { _, _ in reconcileSelectionWithFilter() }
        .confirmationDialog(
            "处理备注尚未保存",
            isPresented: $showUnsavedNoteDialog,
            titleVisibility: .visible
        ) {
            Button("保存并切换") {
                guard !isSavingNote else { return }
                guard let sourceId = pendingSwitchSourceId else {
                    applyPendingItemSwitch()
                    return
                }
                let targetNext = pendingSwitchItemId
                let draftToSave = pendingSwitchDraft
                clearPendingItemSwitch()
                isSavingNote = true
                vm.updateItem(id: sourceId, resolutionNote: draftToSave) { succeeded in
                    isSavingNote = false
                    if succeeded {
                        if draftOwnerItemId == sourceId && WorkbenchViewModel.normalizeResolutionNote(noteDraft) == draftToSave {
                            noteDraft = draftToSave
                            lastSyncedNote = draftToSave
                        }
                        if vm.selectedItemId != targetNext {
                            pendingSelectionGuard = .sync
                            vm.selectedItemId = targetNext
                        }
                        syncDraftFromSelected()
                    }
                }
            }
            Button("放弃更改并切换", role: .destructive) {
                applyPendingItemSwitch()
            }
            Button("留在当前事项", role: .cancel) {
                clearPendingItemSwitch()
            }
        } message: {
            Text("当前事项有未保存的处理备注，切换前是否保存？")
        }
        .sheet(item: $notMineTargetItem) { target in
            NotMineScopeSheet(item: target, vm: vm)
        }
    }

    // MARK: - Left Pane (Search, Filters, Selectable List)

    private var leftListPane: some View {
        VStack(spacing: 0) {
            VStack(alignment: .leading, spacing: 10) {
                HStack(spacing: 6) {
                    Image(systemName: "magnifyingglass")
                        .foregroundStyle(.secondary)
                    TextField("搜索标题、摘要、实体、负责人或来源...", text: $searchText)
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
                .background(Color(nsColor: .textBackgroundColor))
                .clipShape(RoundedRectangle(cornerRadius: 7, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 7, style: .continuous)
                        .strokeBorder(Color(nsColor: .separatorColor).opacity(0.6), lineWidth: 1)
                )

                Picker("状态", selection: $statusFilter) {
                    ForEach(ItemStatusFilter.allCases) { s in
                        Text(s.rawValue).tag(s)
                    }
                }
                .labelsHidden()
                .pickerStyle(.segmented)
                .controlSize(.small)

                HStack(spacing: 8) {
                    if statusFilter == .open {
                        Picker("归属", selection: $ownerFilter) {
                            ForEach(ItemOwnerFilter.allCases) { o in
                                Text(o.rawValue).tag(o)
                            }
                        }
                        .labelsHidden()
                        .controlSize(.small)
                        .frame(width: 96)
                    }

                    Picker("优先级", selection: $priorityFilter) {
                        Text("全部级别").tag("")
                        Text("紧急").tag("P0")
                        Text("高优").tag("P1")
                        Text("普通").tag("P2")
                        Text("低优").tag("P3")
                    }
                    .labelsHidden()
                    .controlSize(.small)
                    .frame(width: 88)

                    Picker("实体", selection: $entityFilter) {
                        Text("全部实体").tag("")
                        ForEach(availableEntities, id: \.self) { entity in
                            Text(entity).tag(entity)
                        }
                    }
                    .labelsHidden()
                    .controlSize(.small)
                    .frame(maxWidth: .infinity)

                    let loadedOpenCount = vm.items.filter { $0.status == "open" }.count
                    let isItemsCapped = vm.items.count >= 300 || vm.openItemsCount > loadedOpenCount
                    Text(isItemsCapped ? "\(filteredItems.count) 项 · 仅加载前 \(vm.items.count)" : "\(filteredItems.count) 项")
                        .font(.caption.monospacedDigit())
                        .foregroundStyle(.secondary)
                        .fixedSize()
                        .help(isItemsCapped ? "当前快照已加载 \(vm.items.count) 条记录，数据库待办共 \(vm.openItemsCount) 项" : "")
                }
            }
            .padding(12)

            Divider()

            if filteredItems.isEmpty {
                ContentUnavailableView(
                    statusFilter == .open ? "暂无待办事项" : "没有符合筛选条件的事项",
                    systemImage: statusFilter == .open ? "checkmark.circle" : "line.3.horizontal.decrease.circle",
                    description: Text(statusFilter == .open ? "当前筛选范围下已全部清零。" : "可切换状态或清空关键词后重试。")
                )
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                List(filteredItems, selection: listSelectionBinding) { item in
                    itemRow(item)
                        .tag(item.id)
                }
                .listStyle(.inset)
            }
        }
        .background(Color(nsColor: .controlBackgroundColor))
    }

    private func itemRow(_ item: ItemRecord) -> some View {
        let isDone = item.status == "done"
        let isIgnored = item.status == "ignored"
        let source = vm.readableSourceName(channel: item.channel, chatId: item.chatId, sourceRef: item.sourceRef)
        let meta = [item.entity, item.owner, source]
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty && $0 != "—" }
            .joined(separator: " · ")

        return HStack(alignment: .top, spacing: 9) {
            Button {
                let nextStatus = (isDone || isIgnored) ? "open" : "done"
                vm.updateItem(id: item.id, status: nextStatus, allowUndo: true)
            } label: {
                Image(systemName: isDone ? "checkmark.circle.fill" : (isIgnored ? "minus.circle" : "circle"))
                    .font(.system(size: 16))
                    .foregroundStyle(isDone ? .green : .secondary)
                    .frame(width: 22, height: 22)
            }
            .buttonStyle(.plain)
            .help((isDone || isIgnored) ? "恢复为待办" : "标记完成")
            .accessibilityLabel((isDone || isIgnored) ? "恢复事项为待办" : "标记事项完成")

            VStack(alignment: .leading, spacing: 4) {
                HStack(spacing: 6) {
                    PriorityPill(priority: item.priority, compact: true)
                    Text(item.title)
                        .font(.subheadline.weight(.medium))
                        .strikethrough(isDone || isIgnored)
                        .foregroundStyle(isDone || isIgnored ? .secondary : .primary)
                        .lineLimit(1)
                    Spacer(minLength: 4)
                    if let snoozeTime = item.snoozeTimeText() {
                        HStack(spacing: 2.5) {
                            Image(systemName: "alarm")
                                .font(.caption2)
                            Text(snoozeTime)
                                .font(.caption2.monospacedDigit())
                        }
                        .padding(.horizontal, 5)
                        .padding(.vertical, 1)
                        .background(Color.orange.opacity(0.12))
                        .foregroundStyle(.orange)
                        .clipShape(Capsule())
                        .fixedSize()
                        .help("已暂缓至 \(snoozeTime)")
                    }
                    if !item.resolutionNote.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                        Image(systemName: "note.text")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                            .help("已填写处理备注")
                    }
                }

                HStack(spacing: 6) {
                    Text(meta.isEmpty ? source : meta)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                    Spacer(minLength: 4)
                    if !item.due.isEmpty {
                        Text(item.due)
                            .font(.caption2.monospacedDigit())
                            .foregroundStyle(WorkspaceTheme.dueUrgencyColor(due: item.due, status: item.status))
                    }
                }
            }
        }
        .padding(.vertical, 4)
        .contentShape(Rectangle())
    }

    // MARK: - Right Pane (Inspector / Detail)

    @ViewBuilder
    private var rightDetailPane: some View {
        if let item = selectedItem {
            let source = vm.readableSourceName(channel: item.channel, chatId: item.chatId, sourceRef: item.sourceRef)
            let normalizedDraft = WorkbenchViewModel.normalizeResolutionNote(noteDraft)
            let normalizedSaved = WorkbenchViewModel.normalizeResolutionNote(item.resolutionNote)
            let noteChanged = normalizedDraft != normalizedSaved

            ScrollView {
                VStack(alignment: .leading, spacing: 18) {
                    // Header Badges + Title
                    VStack(alignment: .leading, spacing: 8) {
                        HStack(spacing: 8) {
                            PriorityPill(priority: item.priority)
                            capsuleTag(WorkspaceTheme.localizedItemKind(item.kind), tint: .secondary)
                            capsuleTag(
                                WorkspaceTheme.localizedItemStatus(item.status),
                                tint: item.status == "done" ? .green : (item.status == "ignored" ? .secondary : .blue)
                            )
                            if let snoozeTime = item.snoozeTimeText() {
                                HStack(spacing: 4) {
                                    Image(systemName: "alarm")
                                        .font(.caption2)
                                    Text("已暂缓至 \(snoozeTime)")
                                        .font(.caption.weight(.medium).monospacedDigit())
                                }
                                .padding(.horizontal, 8)
                                .padding(.vertical, 2.5)
                                .background(Color.orange.opacity(0.13))
                                .foregroundStyle(.orange)
                                .clipShape(Capsule())
                            }
                            if item.status == "open" && !item.isPotentiallyMine(selfAliases: vm.config.persona.selfAliases) {
                                capsuleTag("他人跟进", tint: .secondary)
                            }
                            Spacer()
                            Text("#\(item.id)")
                                .font(.caption2.monospacedDigit())
                                .foregroundStyle(.quaternary)
                        }

                        Text(item.title)
                            .font(.title3.bold())
                            .textSelection(.enabled)
                            .fixedSize(horizontal: false, vertical: true)
                    }

                    // Status Action Bar
                    HStack(spacing: 10) {
                        if item.status == "open" {
                            Button {
                                vm.updateItem(id: item.id, status: "done", allowUndo: true)
                            } label: {
                                Label("标记完成", systemImage: "checkmark.circle.fill")
                            }
                            .buttonStyle(.borderedProminent)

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
                                Label(item.isActivelySnoozed() ? "调整暂缓" : "暂缓", systemImage: "alarm")
                            }
                            .fixedSize()

                            if item.isActivelySnoozed() {
                                Button {
                                    vm.snoozeItem(id: item.id, until: nil)
                                } label: {
                                    Label("解除暂缓", systemImage: "alarm.waves.left.and.right")
                                }
                            }

                            Button {
                                vm.updateItem(id: item.id, status: "ignored", allowUndo: true)
                            } label: {
                                Label("忽略", systemImage: "eye.slash")
                            }

                            Button {
                                notMineTargetItem = item
                            } label: {
                                Label("不属于我", systemImage: "person.fill.xmark")
                            }
                            .help("忽略此条，并可选将此范围/负责人加入职责边界供 AI 记住")
                        } else {
                            Button {
                                vm.updateItem(id: item.id, status: "open", allowUndo: true)
                            } label: {
                                Label("重新打开", systemImage: "arrow.uturn.backward.circle")
                            }
                            .buttonStyle(.borderedProminent)
                        }
                        Spacer()
                    }

                    // Metadata Grid
                    Grid(alignment: .leading, horizontalSpacing: 16, verticalSpacing: 8) {
                        GridRow {
                            metaCell(label: "关联实体", value: item.entity.isEmpty ? "—" : item.entity)
                            metaCell(label: "负责人", value: item.owner.isEmpty ? "—" : item.owner)
                        }
                        GridRow {
                            metaCell(
                                label: "截止时间",
                                value: item.due.isEmpty ? "—" : item.due,
                                valueColor: WorkspaceTheme.dueUrgencyColor(due: item.due, status: item.status)
                            )
                            metaCell(label: "来源", value: source)
                        }
                        GridRow {
                            metaCell(label: "发现时间", value: item.occurredAt.isEmpty ? "—" : WorkspaceTheme.shortTimestamp(item.occurredAt))
                            metaCell(label: "更新时间", value: item.updatedAt.isEmpty ? "—" : WorkspaceTheme.shortTimestamp(item.updatedAt))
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

                    // Summary Card
                    VStack(alignment: .leading, spacing: 6) {
                        Text("事项摘要")
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(.secondary)
                        Text(item.summary.isEmpty ? "暂无补充摘要" : item.summary)
                            .font(.body)
                            .lineSpacing(3.5)
                            .textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .padding(14)
                            .background(Color(nsColor: .controlBackgroundColor))
                            .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
                            .overlay(
                                RoundedRectangle(cornerRadius: 10, style: .continuous)
                                    .strokeBorder(Color(nsColor: .separatorColor).opacity(0.45), lineWidth: 1)
                            )
                    }

                    // Suggested Action Highlight Card
                    if !item.actionNeeded.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                        VStack(alignment: .leading, spacing: 6) {
                            Label("建议动作", systemImage: "lightbulb.fill")
                                .font(.subheadline.weight(.semibold))
                                .foregroundStyle(Color.accentColor)
                            Text(item.actionNeeded)
                                .font(.body)
                                .lineSpacing(3.5)
                                .textSelection(.enabled)
                                .frame(maxWidth: .infinity, alignment: .leading)
                        }
                        .padding(14)
                        .background(Color.accentColor.opacity(0.08))
                        .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: 10, style: .continuous)
                                .strokeBorder(Color.accentColor.opacity(0.22), lineWidth: 1)
                        )
                    }

                    // Optional Resolution Note Editor
                    VStack(alignment: .leading, spacing: 8) {
                        HStack {
                            Text("我的处理思路 / 回复方式（选填）")
                                .font(.subheadline.weight(.semibold))
                            Spacer()
                            if noteChanged {
                                Button(isSavingNote ? "保存中..." : "保存备注") {
                                    guard !isSavingNote, let targetId = draftOwnerItemId else { return }
                                    let toSave = normalizedDraft
                                    isSavingNote = true
                                    vm.updateItem(id: targetId, resolutionNote: toSave) { succeeded in
                                        isSavingNote = false
                                        if succeeded && draftOwnerItemId == targetId && WorkbenchViewModel.normalizeResolutionNote(noteDraft) == toSave {
                                            noteDraft = toSave
                                            lastSyncedNote = toSave
                                        }
                                    }
                                }
                                .buttonStyle(.borderedProminent)
                                .controlSize(.small)
                                .disabled(isSavingNote)
                            } else {
                                Button("保存备注") {}
                                    .buttonStyle(.bordered)
                                    .controlSize(.small)
                                    .disabled(true)
                            }
                        }

                        ZStack(alignment: .topLeading) {
                            TextEditor(text: $noteDraft)
                                .font(.body)
                                .scrollContentBackground(.hidden)
                                .disabled(isSavingNote)
                                .padding(8)
                                .frame(minHeight: 96, maxHeight: 160)
                                .background(Color(nsColor: .textBackgroundColor))
                                .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
                                .overlay(
                                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                                        .strokeBorder(Color(nsColor: .separatorColor).opacity(0.6), lineWidth: 1)
                                )
                            if noteDraft.isEmpty {
                                Text("记录拍板结论、回复要点或后续跟进安排（勾完成时不强弹窗口，需要时随时补记）")
                                    .font(.caption)
                                    .foregroundStyle(.tertiary)
                                    .padding(.horizontal, 13)
                                    .padding(.vertical, 12)
                                    .allowsHitTesting(false)
                            }
                        }
                    }
                }
                .padding(20)
                .frame(maxWidth: .infinity, alignment: .leading)
            }
            .background(Color(nsColor: .windowBackgroundColor))
        } else {
            ContentUnavailableView(
                "选择一条事项查看详情",
                systemImage: "sidebar.right",
                description: Text("点击左侧列表中的任意事项，可查看完整上下文、建议动作并记录处理思路。")
            )
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .background(Color(nsColor: .windowBackgroundColor))
        }
    }

    private func capsuleTag(_ text: String, tint: Color) -> some View {
        Text(text)
            .font(.caption.weight(.medium))
            .padding(.horizontal, 8)
            .padding(.vertical, 2.5)
            .background(tint.opacity(0.13))
            .foregroundStyle(tint)
            .clipShape(Capsule())
    }

    private func metaCell(label: String, value: String, valueColor: Color = .primary) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(label)
                .font(.caption)
                .foregroundStyle(.secondary)
            Text(value)
                .font(.subheadline)
                .foregroundStyle(valueColor)
                .textSelection(.enabled)
                .lineLimit(2)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private func clearAllFilters() {
        searchText = ""
        statusFilter = .open
        ownerFilter = .mine
        priorityFilter = ""
        entityFilter = ""
    }

    private func requestSelectItem(_ newId: Int64?) {
        if isSavingNote { return }
        if newId == vm.selectedItemId { return }
        if hasUnsavedNoteDraft, let ownerId = draftOwnerItemId {
            pendingSwitchItemId = newId
            pendingSwitchSourceId = ownerId
            pendingSwitchDraft = WorkbenchViewModel.normalizeResolutionNote(noteDraft)
            showUnsavedNoteDialog = true
            return
        }
        if vm.selectedItemId != newId {
            pendingSelectionGuard = .sync
            vm.selectedItemId = newId
        }
        syncDraftFromSelected()
    }

    private func applyPendingItemSwitch() {
        guard !isSavingNote else { return }
        let targetId = pendingSwitchItemId
        clearPendingItemSwitch()
        if vm.selectedItemId != targetId {
            pendingSelectionGuard = .sync
            vm.selectedItemId = targetId
        }
        syncDraftFromSelected()
    }

    private func clearPendingItemSwitch() {
        pendingSwitchItemId = nil
        pendingSwitchSourceId = nil
        pendingSwitchDraft = ""
    }

    private func reconcileSelectionWithFilter() {
        if showUnsavedNoteDialog || isSavingNote { return }
        let visibleIds = Set(filteredItems.map(\.id))
        if let currentId = vm.selectedItemId, visibleIds.contains(currentId) {
            return
        }
        // Keep draft owner alive if user merely typed a search query, unless item vanished from vm.items
        if hasUnsavedNoteDraft, let ownerId = draftOwnerItemId, vm.items.contains(where: { $0.id == ownerId }) {
            return
        }
        let nextId = filteredItems.first?.id
        if vm.selectedItemId != nextId {
            pendingSelectionGuard = .sync
            vm.selectedItemId = nextId
        }
        syncDraft(from: filteredItems.first)
    }

    private func syncSelectionAndDraft() {
        let visibleIds = Set(filteredItems.map(\.id))
        let targetId = filteredItems.first?.id
        if vm.selectedItemId == nil || (vm.selectedItemId.map { !visibleIds.contains($0) } ?? false) {
            if vm.selectedItemId != targetId {
                pendingSelectionGuard = .sync
                vm.selectedItemId = targetId
            }
        }
        syncDraftFromSelected()
    }

    private func syncDraftFromSelected() {
        syncDraft(from: selectedItem)
    }

    private func syncDraft(from item: ItemRecord?) {
        draftOwnerItemId = item?.id
        let note = item?.resolutionNote ?? ""
        noteDraft = note
        lastSyncedNote = WorkbenchViewModel.normalizeResolutionNote(note)
    }
}

private struct NotMineScopeSheet: View {
    let item: ItemRecord
    @ObservedObject var vm: WorkbenchViewModel
    @Environment(\.dismiss) private var dismiss

    @State private var scopeText: String
    @State private var ownerText: String
    @State private var noteText: String

    init(item: ItemRecord, vm: WorkbenchViewModel) {
        self.item = item
        self.vm = vm
        let defaultScope = item.entity.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            ? item.title
            : "\(item.entity.trimmingCharacters(in: .whitespacesAndNewlines)) 相关事项"
        _scopeText = State(initialValue: defaultScope)
        _ownerText = State(initialValue: item.owner.trimmingCharacters(in: .whitespacesAndNewlines))
        _noteText = State(initialValue: "除非明确 @本人 审批或拍板，否则不归入本人待办")
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("标记为「不属于我」")
                .font(.headline)

            Text("仅忽略此条会立即将其移出待办；选择「忽略并记住此范围」还会写入职责边界（entities.json 的 excluded_work_scopes），下一轮分诊 AI 会主动避开。")
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)

            VStack(alignment: .leading, spacing: 8) {
                Text("工作范围（供 AI 识别）")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                TextField("例如：产品降本推动、物料采购申请与下单", text: $scopeText)
                    .textFieldStyle(.roundedBorder)

                Text("负责人")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                TextField("例如：同事姓名或部门", text: $ownerText)
                    .textFieldStyle(.roundedBorder)

                Text("例外说明（可选）")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                TextField("例如：除非明确 @本人 审批或拍板", text: $noteText)
                    .textFieldStyle(.roundedBorder)
            }

            if vm.entitiesLoadError != nil {
                Label("entities.json 当前存在异常，仅支持「仅忽略此条」；请先在白名单与词典修复后再记住规则。", systemImage: "exclamationmark.triangle.fill")
                    .font(.caption)
                    .foregroundStyle(.orange)
            }

            HStack {
                Button("取消") { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Spacer()
                Button("仅忽略此条") {
                    vm.updateItem(id: item.id, status: "ignored", allowUndo: true)
                    dismiss()
                }
                Button("忽略并记住此范围") {
                    let scope = scopeText.trimmingCharacters(in: .whitespacesAndNewlines)
                    let owner = ownerText.trimmingCharacters(in: .whitespacesAndNewlines)
                    let note = noteText.trimmingCharacters(in: .whitespacesAndNewlines)
                    if !scope.isEmpty && vm.entitiesLoadError == nil {
                        let entry = ExcludedWorkScope(scope: scope, owner: owner, note: note)
                        if let idx = vm.entities.excludedWorkScopes.firstIndex(where: { $0.id == entry.id }) {
                            vm.entities.excludedWorkScopes[idx] = entry
                        } else {
                            vm.entities.excludedWorkScopes.append(entry)
                        }
                        vm.saveEntities()
                    }
                    vm.updateItem(id: item.id, status: "ignored", allowUndo: true)
                    dismiss()
                }
                .buttonStyle(.borderedProminent)
                .disabled(vm.entitiesLoadError != nil || scopeText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
        }
        .padding(20)
        .frame(width: 440)
    }
}
