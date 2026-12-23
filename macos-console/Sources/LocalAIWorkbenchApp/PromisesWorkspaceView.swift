import SwiftUI
import WorkbenchBridge

public struct PromisesWorkspaceView: View {
    @ObservedObject var vm: WorkbenchViewModel

    @State private var directionFilter: DirectionFilter = .all
    @State private var includeClosed: Bool = false
    @State private var searchText: String = ""
    @State private var noteDraft: String = ""
    @State private var lastSyncedNote: String = ""
    @State private var draftOwnerPromiseId: Int64?
    @State private var pendingSwitchPromiseId: Int64?
    @State private var pendingSwitchSourceId: Int64?
    @State private var pendingSwitchDraft: String = ""
    @State private var showUnsavedNoteDialog: Bool = false
    @State private var isSavingNote: Bool = false
    @State private var pendingSelectionGuard: SelectionGuard = .none

    private enum SelectionGuard {
        case none, sync, skip
    }

    enum DirectionFilter: String, CaseIterable, Identifiable {
        case all = "全部"
        case iOwe = "我承诺对方"
        case theyOwe = "对方承诺我"

        var id: String { rawValue }
    }

    public init(vm: WorkbenchViewModel) {
        self.vm = vm
    }

    private var filteredPromises: [PromiseRecord] {
        let query = searchText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return vm.promises.filter { p in
            if !includeClosed && !p.isOpen { return false }
            switch directionFilter {
            case .all: break
            case .iOwe: if !p.isIOwe { return false }
            case .theyOwe: if !p.isTheyOwe { return false }
            }
            if query.isEmpty { return true }
            let source = vm.readableSourceName(channel: "", chatId: "", sourceRef: p.sourceRef).lowercased()
            return p.text.lowercased().contains(query)
                || p.counterpart.lowercased().contains(query)
                || p.owner.lowercased().contains(query)
                || p.resolutionNote.lowercased().contains(query)
                || source.contains(query)
        }
    }

    private var selectedPromise: PromiseRecord? {
        if hasUnsavedNoteDraft, let ownerId = draftOwnerPromiseId,
           let owner = vm.promises.first(where: { $0.id == ownerId }) {
            return owner
        }
        if let id = vm.selectedPromiseId, let found = filteredPromises.first(where: { $0.id == id }) {
            return found
        }
        return filteredPromises.first
    }

    private var hasUnsavedNoteDraft: Bool {
        guard draftOwnerPromiseId != nil else { return false }
        return WorkbenchViewModel.normalizeResolutionNote(noteDraft) != lastSyncedNote
    }

    private var listSelectionBinding: Binding<Int64?> {
        Binding<Int64?>(
            get: { vm.selectedPromiseId },
            set: { newId in
                requestSelectPromise(newId)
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
            let visibleIds = Set(filteredPromises.map(\.id))
            let targetId = filteredPromises.first?.id
            if vm.selectedPromiseId == nil || (vm.selectedPromiseId.map { !visibleIds.contains($0) } ?? false) {
                if vm.selectedPromiseId != targetId {
                    pendingSelectionGuard = .sync
                    vm.selectedPromiseId = targetId
                }
            }
            syncDraftFromSelected()
        }
        .onChange(of: vm.selectedPromiseId) { _, newId in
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
            if newId == draftOwnerPromiseId { return }
            if isSavingNote, let ownerId = draftOwnerPromiseId {
                pendingSelectionGuard = .skip
                vm.selectedPromiseId = ownerId
                return
            }
            if hasUnsavedNoteDraft, let ownerId = draftOwnerPromiseId {
                pendingSwitchPromiseId = newId
                pendingSwitchSourceId = ownerId
                pendingSwitchDraft = WorkbenchViewModel.normalizeResolutionNote(noteDraft)
                pendingSelectionGuard = .skip
                vm.selectedPromiseId = ownerId
                showUnsavedNoteDialog = true
            } else {
                syncDraftFromSelected()
            }
        }
        .onChange(of: vm.promises) { _, _ in
            reconcileSelectionWithFilter()
            if let current = selectedPromise {
                if !hasUnsavedNoteDraft {
                    syncDraft(from: current)
                }
            } else if !hasUnsavedNoteDraft {
                syncDraft(from: nil)
            }
        }
        .onChange(of: directionFilter) { _, _ in reconcileSelectionWithFilter() }
        .onChange(of: includeClosed) { _, _ in reconcileSelectionWithFilter() }
        .onChange(of: searchText) { _, _ in reconcileSelectionWithFilter() }
        .confirmationDialog(
            "处理备注尚未保存",
            isPresented: $showUnsavedNoteDialog,
            titleVisibility: .visible
        ) {
            Button("保存并切换") {
                guard !isSavingNote else { return }
                guard let sourceId = pendingSwitchSourceId else {
                    applyPendingPromiseSwitch()
                    return
                }
                let targetNext = pendingSwitchPromiseId
                let draftToSave = pendingSwitchDraft
                clearPendingPromiseSwitch()
                isSavingNote = true
                vm.updatePromise(id: sourceId, resolutionNote: draftToSave) { succeeded in
                    isSavingNote = false
                    if succeeded {
                        if draftOwnerPromiseId == sourceId && WorkbenchViewModel.normalizeResolutionNote(noteDraft) == draftToSave {
                            noteDraft = draftToSave
                            lastSyncedNote = draftToSave
                        }
                        if vm.selectedPromiseId != targetNext {
                            pendingSelectionGuard = .sync
                            vm.selectedPromiseId = targetNext
                        }
                        syncDraftFromSelected()
                    }
                }
            }
            Button("放弃更改并切换", role: .destructive) {
                applyPendingPromiseSwitch()
            }
            Button("留在当前承诺", role: .cancel) {
                clearPendingPromiseSwitch()
            }
        } message: {
            Text("当前承诺有未保存的处理备注，切换前是否保存？")
        }
    }

    // MARK: - Left List Pane

    private var leftListPane: some View {
        VStack(spacing: 0) {
            VStack(alignment: .leading, spacing: 10) {
                HStack(spacing: 6) {
                    Image(systemName: "magnifyingglass")
                        .foregroundStyle(.secondary)
                    TextField("搜索承诺内容、对方、负责人或来源...", text: $searchText)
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

                Picker("方向", selection: $directionFilter) {
                    ForEach(DirectionFilter.allCases) { f in
                        Text(f.rawValue).tag(f)
                    }
                }
                .labelsHidden()
                .pickerStyle(.segmented)
                .controlSize(.small)

                HStack {
                    Toggle("包含已结束", isOn: $includeClosed)
                        .toggleStyle(.checkbox)
                        .controlSize(.small)
                    Spacer()
                    let loadedOpenCount = vm.promises.filter(\.isOpen).count
                    let isPromisesCapped = vm.promises.count >= 200 || vm.openPromisesCount > loadedOpenCount
                    Text(isPromisesCapped ? "\(filteredPromises.count) 条 · 仅加载前 \(vm.promises.count)" : "\(filteredPromises.count) 条")
                        .font(.caption.monospacedDigit())
                        .foregroundStyle(.secondary)
                        .help(isPromisesCapped ? "当前快照已加载 \(vm.promises.count) 条记录，数据库未结承诺共 \(vm.openPromisesCount) 条" : "")
                }
            }
            .padding(12)

            Divider()

            if filteredPromises.isEmpty {
                ContentUnavailableView(
                    includeClosed ? "暂无承诺记录" : "当前无未兑现承诺",
                    systemImage: "person.2.slash",
                    description: Text(includeClosed ? "聊天与邮件中提取的承诺会自动汇总在此。" : "可勾选「包含已结束」查看历史承诺。")
                )
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                List(filteredPromises, selection: listSelectionBinding) { promise in
                    promiseRow(promise)
                        .tag(promise.id)
                }
                .listStyle(.inset)
            }
        }
        .background(Color(nsColor: .controlBackgroundColor))
    }

    private func promiseRow(_ promise: PromiseRecord) -> some View {
        let isDone = promise.status == "done"
        let isCancelled = promise.status == "cancelled"
        let isClosed = !promise.isOpen
        let dueColor = WorkspaceTheme.dueUrgencyColor(due: promise.due, status: promise.status)
        let source = vm.readableSourceName(channel: "", chatId: "", sourceRef: promise.sourceRef)
        let meta = [promise.counterpart, promise.owner, source]
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty && $0 != "—" }
            .joined(separator: " · ")

        return HStack(alignment: .top, spacing: 9) {
            Button {
                let nextStatus = (isDone || isCancelled) ? "todo" : "done"
                vm.updatePromise(id: promise.id, status: nextStatus, allowUndo: true)
            } label: {
                Image(systemName: isDone ? "checkmark.circle.fill" : (isCancelled ? "xmark.circle" : "circle"))
                    .font(.system(size: 16))
                    .foregroundStyle(isDone ? .green : .secondary)
                    .frame(width: 22, height: 22)
            }
            .buttonStyle(.plain)
            .help((isDone || isCancelled) ? "恢复为待办" : "标记已兑现")
            .accessibilityLabel((isDone || isCancelled) ? "恢复承诺为待办" : "标记承诺已兑现")

            VStack(alignment: .leading, spacing: 4) {
                HStack(spacing: 6) {
                    Text(promise.isIOwe ? "我承诺" : "承诺我")
                        .font(.caption2.weight(.semibold))
                        .padding(.horizontal, 6)
                        .padding(.vertical, 1.5)
                        .background((promise.isIOwe ? Color.orange : Color.blue).opacity(0.14))
                        .foregroundStyle(promise.isIOwe ? .orange : .blue)
                        .clipShape(Capsule())
                        .fixedSize()

                    if !promise.due.isEmpty {
                        Text(promise.due)
                            .font(.caption2.weight(dueColor == .red ? .semibold : .regular).monospacedDigit())
                            .foregroundStyle(dueColor)
                    }

                    Spacer(minLength: 4)

                    Menu {
                        Button("待办") { vm.updatePromise(id: promise.id, status: "todo", allowUndo: true) }
                        Button("进行中") { vm.updatePromise(id: promise.id, status: "doing", allowUndo: true) }
                        Button("已兑现") { vm.updatePromise(id: promise.id, status: "done", allowUndo: true) }
                        Button("已取消") { vm.updatePromise(id: promise.id, status: "cancelled", allowUndo: true) }
                    } label: {
                        Text(WorkspaceTheme.localizedPromiseStatus(promise.status))
                            .font(.caption2.weight(.medium))
                            .foregroundStyle(WorkspaceTheme.promiseStatusColor(promise.status))
                    }
                    .menuStyle(.borderlessButton)
                    .fixedSize()
                }

                Text(promise.text)
                    .font(.subheadline.weight(.medium))
                    .strikethrough(isClosed)
                    .foregroundStyle(isClosed ? .secondary : .primary)
                    .lineLimit(2)

                if !meta.isEmpty {
                    Text(meta)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }
            }
        }
        .padding(.vertical, 4)
        .contentShape(Rectangle())
    }

    // MARK: - Right Detail Pane

    @ViewBuilder
    private var rightDetailPane: some View {
        if let promise = selectedPromise {
            let source = vm.readableSourceName(channel: "", chatId: "", sourceRef: promise.sourceRef)
            let dueColor = WorkspaceTheme.dueUrgencyColor(due: promise.due, status: promise.status)
            let normalizedDraft = WorkbenchViewModel.normalizeResolutionNote(noteDraft)
            let normalizedSaved = WorkbenchViewModel.normalizeResolutionNote(promise.resolutionNote)
            let noteChanged = normalizedDraft != normalizedSaved

            ScrollView {
                VStack(alignment: .leading, spacing: 18) {
                    VStack(alignment: .leading, spacing: 8) {
                        HStack(spacing: 8) {
                            Text(promise.isIOwe ? "我承诺对方" : "对方承诺我")
                                .font(.caption.weight(.semibold))
                                .padding(.horizontal, 8)
                                .padding(.vertical, 3)
                                .background((promise.isIOwe ? Color.orange : Color.blue).opacity(0.14))
                                .foregroundStyle(promise.isIOwe ? .orange : .blue)
                                .clipShape(Capsule())

                            Text(WorkspaceTheme.localizedPromiseStatus(promise.status))
                                .font(.caption.weight(.semibold))
                                .padding(.horizontal, 8)
                                .padding(.vertical, 3)
                                .background(WorkspaceTheme.promiseStatusColor(promise.status).opacity(0.14))
                                .foregroundStyle(WorkspaceTheme.promiseStatusColor(promise.status))
                                .clipShape(Capsule())

                            Spacer()
                            Text("#\(promise.id)")
                                .font(.caption2.monospacedDigit())
                                .foregroundStyle(.quaternary)
                        }

                        Text(promise.text)
                            .font(.title3.bold())
                            .textSelection(.enabled)
                            .fixedSize(horizontal: false, vertical: true)
                    }

                    // Status Switcher Bar
                    HStack(spacing: 8) {
                        statusActionButton(title: "待办", targetStatus: "todo", current: promise.status, id: promise.id)
                        statusActionButton(title: "进行中", targetStatus: "doing", current: promise.status, id: promise.id)
                        statusActionButton(title: "已兑现", targetStatus: "done", current: promise.status, id: promise.id, prominent: true)
                        statusActionButton(title: "已取消", targetStatus: "cancelled", current: promise.status, id: promise.id)
                        Spacer()
                    }

                    // Metadata Grid
                    Grid(alignment: .leading, horizontalSpacing: 16, verticalSpacing: 8) {
                        GridRow {
                            metaCell(label: "承诺对象", value: promise.counterpart.isEmpty ? "—" : promise.counterpart)
                            metaCell(label: "负责人", value: promise.owner.isEmpty ? "—" : promise.owner)
                        }
                        GridRow {
                            metaCell(label: "截止日期", value: promise.due.isEmpty ? "—" : promise.due, valueColor: dueColor)
                            metaCell(label: "来源", value: source)
                        }
                        GridRow {
                            metaCell(label: "创建时间", value: promise.createdAt.isEmpty ? "—" : WorkspaceTheme.shortTimestamp(promise.createdAt))
                            metaCell(label: "更新时间", value: promise.updatedAt.isEmpty ? "—" : WorkspaceTheme.shortTimestamp(promise.updatedAt))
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

                    // Optional Resolution Note Editor
                    VStack(alignment: .leading, spacing: 8) {
                        HStack {
                            Text("处理备注 / 结果（选填）")
                                .font(.subheadline.weight(.semibold))
                            Spacer()
                            if noteChanged {
                                Button(isSavingNote ? "保存中..." : "保存备注") {
                                    guard !isSavingNote, let targetId = draftOwnerPromiseId else { return }
                                    let toSave = normalizedDraft
                                    isSavingNote = true
                                    vm.updatePromise(id: targetId, resolutionNote: toSave) { succeeded in
                                        isSavingNote = false
                                        if succeeded && draftOwnerPromiseId == targetId && WorkbenchViewModel.normalizeResolutionNote(noteDraft) == toSave {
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
                                Text("记录兑现凭证、跟进进展或取消原因（选填）")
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
                "选择一条承诺查看详情",
                systemImage: "person.2.fill",
                description: Text("在左侧列表中选择承诺，即可更新状态或补充兑现备注。")
            )
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .background(Color(nsColor: .windowBackgroundColor))
        }
    }

    @ViewBuilder
    private func statusActionButton(
        title: String,
        targetStatus: String,
        current: String,
        id: Int64,
        prominent: Bool = false
    ) -> some View {
        let isCurrent = current == targetStatus || (targetStatus == "todo" && current == "open")
        if prominent && !isCurrent {
            Button(title) {
                vm.updatePromise(id: id, status: targetStatus, allowUndo: true)
            }
            .buttonStyle(.borderedProminent)
        } else {
            Button(title) {
                vm.updatePromise(id: id, status: targetStatus, allowUndo: true)
            }
            .disabled(isCurrent)
        }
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

    private func requestSelectPromise(_ newId: Int64?) {
        if isSavingNote { return }
        if newId == vm.selectedPromiseId { return }
        if hasUnsavedNoteDraft, let ownerId = draftOwnerPromiseId {
            pendingSwitchPromiseId = newId
            pendingSwitchSourceId = ownerId
            pendingSwitchDraft = WorkbenchViewModel.normalizeResolutionNote(noteDraft)
            showUnsavedNoteDialog = true
            return
        }
        if vm.selectedPromiseId != newId {
            pendingSelectionGuard = .sync
            vm.selectedPromiseId = newId
        }
        syncDraftFromSelected()
    }

    private func applyPendingPromiseSwitch() {
        guard !isSavingNote else { return }
        let targetId = pendingSwitchPromiseId
        clearPendingPromiseSwitch()
        if vm.selectedPromiseId != targetId {
            pendingSelectionGuard = .sync
            vm.selectedPromiseId = targetId
        }
        syncDraftFromSelected()
    }

    private func clearPendingPromiseSwitch() {
        pendingSwitchPromiseId = nil
        pendingSwitchSourceId = nil
        pendingSwitchDraft = ""
    }

    private func reconcileSelectionWithFilter() {
        if showUnsavedNoteDialog || isSavingNote { return }
        let visibleIds = Set(filteredPromises.map(\.id))
        if let currentId = vm.selectedPromiseId, visibleIds.contains(currentId) {
            return
        }
        if hasUnsavedNoteDraft, let ownerId = draftOwnerPromiseId, vm.promises.contains(where: { $0.id == ownerId }) {
            return
        }
        let nextId = filteredPromises.first?.id
        if vm.selectedPromiseId != nextId {
            pendingSelectionGuard = .sync
            vm.selectedPromiseId = nextId
        }
        syncDraft(from: filteredPromises.first)
    }

    private func syncDraftFromSelected() {
        syncDraft(from: selectedPromise)
    }

    private func syncDraft(from promise: PromiseRecord?) {
        draftOwnerPromiseId = promise?.id
        let note = promise?.resolutionNote ?? ""
        noteDraft = note
        lastSyncedNote = WorkbenchViewModel.normalizeResolutionNote(note)
    }
}
