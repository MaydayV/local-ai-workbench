import SwiftUI
import WorkbenchBridge

public struct WhitelistDictionaryView: View {
    public enum DisplayMode {
        case all
        case scopeOnly
        case dictionaryOnly
    }

    @ObservedObject var vm: WorkbenchViewModel
    let mode: DisplayMode
    let embedded: Bool
    let externalTab: WhitelistTab?

    @State private var activeTab: WhitelistTab = .wechat
    @State private var searchText: String = ""
    @State private var newWechatChatId: String = ""
    @State private var newWechatChatName: String = ""
    @State private var targetWechatBucket: WechatBucket = .wave1

    @State private var feishuSearchText: String = ""
    @State private var feishuFilter: FeishuFilter = .all
    @State private var feishuAppSecretDraft: String = ""
    @State private var dmCandidateSearchText: String = ""

    @State private var whatsappSearchText: String = ""
    @State private var whatsappFilter: WhatsappFilter = .all
    @State private var showWhatsappDbPath: Bool = false

    @State private var newAliasKey: String = ""
    @State private var newAliasValues: String = ""
    @State private var newDepartedName: String = ""
    @State private var newDepartedRole: String = ""
    @State private var newDepartedWechatId: String = ""
    @State private var newExcludedTag: String = ""
    @State private var newExcludedName: String = ""
    @State private var newAttachmentKeyword: String = ""
    @State private var newPublicMailbox: String = ""
    @State private var newExcludedScope: String = ""
    @State private var newExcludedOwner: String = ""
    @State private var newExcludedNote: String = ""
    @State private var pendingConfirm: DestructiveConfirm?

    private enum DestructiveConfirm {
        case clearFeishu([String])
        case clearWhatsapp([String])
        case clearWechatDm([String])
        case excludeAllUnassignedWechat([String])
        case clearWechatBucket(WechatBucket, [String])
        case deleteProductAlias(String)
        case removeDepartedMember(Int, String)
        case removeExcludedScope(ExcludedWorkScope)

        var title: String {
            switch self {
            case .clearFeishu(let ids): return "确认取消勾选当前 \(ids.count) 个飞书群？"
            case .clearWhatsapp(let jids): return "确认取消勾选当前 \(jids.count) 个 WhatsApp 群？"
            case .clearWechatDm(let ids): return "确认取消勾选当前 \(ids.count) 位工作好友私聊？"
            case .excludeAllUnassignedWechat(let ids): return "确认将 \(ids.count) 个未分配群全部排除？"
            case .clearWechatBucket(let bucket, let ids): return "确认清空「\(bucket.rawValue)」当前显示的 \(ids.count) 项？"
            case .deleteProductAlias(let model): return "确认删除产品别名「\(model)」？"
            case .removeDepartedMember(_, let name): return "确认移除离职成员「\(name)」？"
            case .removeExcludedScope(let target): return "确认移除过滤规则「\(target.scope)」？"
            }
        }

        var message: String {
            switch self {
            case .clearFeishu: return "将从飞书监控列表及外部群标记中移除当前筛选出的群聊，保存配置后生效。"
            case .clearWhatsapp: return "将从 WhatsApp 白名单中移除当前筛选出的群聊，保存配置后生效。"
            case .clearWechatDm: return "将从微信工作好友私聊白名单中移除当前筛选出的联系人，保存配置后生效。"
            case .excludeAllUnassignedWechat: return "这些群聊将被移动到排除列表，不再进入待分配提示。"
            case .clearWechatBucket: return "仅清空当前筛选显示的列表项，保存配置后生效。"
            case .deleteProductAlias: return "删除后会立即保存到实体词典。"
            case .removeDepartedMember: return "移除后不再保留此离职记录，并会立即保存到实体词典。"
            case .removeExcludedScope: return "移除后不再自动排除相关职责事项，并会立即保存到实体词典。"
            }
        }

        var actionLabel: String {
            switch self {
            case .clearFeishu, .clearWhatsapp, .clearWechatDm: return "确认取消全选"
            case .excludeAllUnassignedWechat: return "确认全部排除"
            case .clearWechatBucket: return "确认清空"
            case .deleteProductAlias: return "确认删除"
            case .removeDepartedMember, .removeExcludedScope: return "确认移除"
            }
        }
    }

    public enum WhitelistTab: String, CaseIterable, Identifiable {
        case wechat = "微信白名单"
        case feishu = "飞书白名单"
        case whatsapp = "WhatsApp 白名单"
        case dev = "研发与 Git"
        case dictionary = "产品别名与人员过滤"

        public var id: String { rawValue }
    }

    private var visibleTabs: [WhitelistTab] {
        switch mode {
        case .all: return [.wechat, .feishu, .whatsapp, .dictionary]
        case .scopeOnly: return [.wechat, .feishu, .whatsapp, .dev]
        case .dictionaryOnly: return [.dictionary]
        }
    }

    public enum FeishuFilter: String, CaseIterable, Identifiable {
        case all = "全部"
        case monitored = "已监控"
        case external = "外部合作"
        case internalGroup = "内部群"

        public var id: String { rawValue }
    }

    public enum WhatsappFilter: String, CaseIterable, Identifiable {
        case all = "全部群聊"
        case selected = "已勾选"

        public var id: String { rawValue }
    }

    public enum WechatBucket: String, CaseIterable, Identifiable {
        case wave1 = "核心群"
        case wave2 = "业务群"
        case wave3 = "观察群"
        case unassigned = "未分配工作群"
        case dm = "工作好友私聊"
        case excluded = "排除列表"

        public var id: String { rawValue }
    }

    private var effectiveTab: WhitelistTab {
        externalTab ?? activeTab
    }

    public init(
        vm: WorkbenchViewModel,
        mode: DisplayMode = .all,
        embedded: Bool = false,
        externalTab: WhitelistTab? = nil
    ) {
        self.vm = vm
        self.mode = mode
        self.embedded = embedded
        self.externalTab = externalTab
        _activeTab = State(initialValue: mode == .dictionaryOnly ? .dictionary : .wechat)
    }

    public var body: some View {
        Group {
            if mode == .dictionaryOnly {
                if let entitiesErr = vm.entitiesLoadError {
                    Section {
                        entitiesErrorBanner(entitiesErr)
                    }
                }
                dictionaryTabSections
            } else {
                VStack(spacing: 0) {
                    if externalTab == nil {
                        HStack(spacing: 12) {
                            Picker("分类", selection: $activeTab) {
                                ForEach(visibleTabs) { tab in
                                    Text(tab.rawValue).tag(tab)
                                }
                            }
                            .labelsHidden()
                            .pickerStyle(.segmented)
                            .fixedSize()

                            Spacer(minLength: 12)

                            if !embedded && vm.hasUnsavedConfigEdits {
                                Button("放弃未保存更改") {
                                    vm.resetUnsavedConfigEdits()
                                }
                                Button("保存配置变更") {
                                    vm.saveConfig()
                                }
                                .buttonStyle(.borderedProminent)
                            }
                        }
                        .padding(.horizontal, embedded ? 20 : 16)
                        .padding(.vertical, 10)

                        Divider()
                    }

                    if let entitiesErr = vm.entitiesLoadError {
                        entitiesErrorBanner(entitiesErr)
                            .padding(.horizontal, embedded ? 20 : 16)
                            .padding(.top, 12)
                    }

                    if !embedded && vm.hasUnsavedConfigEdits {
                        unsavedDiffBanner
                            .padding(.horizontal, 16)
                            .padding(.top, 10)
                    }

                    Form {
                        switch effectiveTab {
                        case .wechat:
                            wechatTabSections
                        case .feishu:
                            feishuTabSections
                        case .whatsapp:
                            whatsappTabSections
                        case .dev:
                            ChannelsSettingsView(vm: vm, mode: .devOnly, embedded: true)
                        case .dictionary:
                            dictionaryTabSections
                        }
                    }
                    .formStyle(.grouped)
                    .id(effectiveTab)
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
            }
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
                    executeConfirm(action)
                }
            }
            Button("取消", role: .cancel) {
                pendingConfirm = nil
            }
        } message: {
            Text(pendingConfirm?.message ?? "")
        }
    }

    private func executeConfirm(_ action: DestructiveConfirm) {
        switch action {
        case .clearFeishu(let ids):
            let idSet = Set(ids)
            vm.config.channels.feishu.monitoredChatIds.removeAll { idSet.contains($0) }
            vm.config.channels.feishu.externalChatIds.removeAll { idSet.contains($0) }
        case .clearWhatsapp(let jids):
            let jidSet = Set(jids)
            vm.config.channels.whatsapp.whitelistJids.removeAll { jidSet.contains($0) }
        case .clearWechatDm(let ids):
            let idSet = Set(ids)
            vm.config.channels.wechat.whitelistDmIds.removeAll { idSet.contains($0) }
        case .excludeAllUnassignedWechat(let ids):
            for cid in ids { appendToBucket(cid, bucket: .excluded) }
        case .clearWechatBucket(let bucket, let ids):
            for cid in ids { removeFromBucket(cid, bucket: bucket) }
        case .deleteProductAlias(let model):
            vm.entities.products.removeAll { $0.model == model }
            vm.saveEntities()
        case .removeDepartedMember(let idx, _):
            removeDepartedMember(at: idx)
        case .removeExcludedScope(let target):
            removeExcludedWorkScope(target)
        }
    }

    // MARK: - Banners

    private func entitiesErrorBanner(_ message: String) -> some View {
        HStack(alignment: .top, spacing: 10) {
            Image(systemName: "exclamationmark.triangle.fill")
                .foregroundStyle(.red)
            VStack(alignment: .leading, spacing: 3) {
                Text("实体词典文件解析异常（已启用防覆盖保护）")
                    .font(.subheadline.bold())
                    .foregroundStyle(.red)
                Text(message)
                    .font(.caption)
                    .foregroundStyle(.primary)
            }
            Spacer()
            Button("重新加载") {
                vm.reloadEntitiesFromDisk()
            }
        }
        .padding(10)
        .background(Color.red.opacity(0.10))
        .clipShape(RoundedRectangle(cornerRadius: 8))
    }

    private var unsavedDiffBanner: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack {
                Image(systemName: "doc.badge.gearshape")
                    .foregroundStyle(.orange)
                Text("未保存变更摘要（后台自动刷新已锁定，不会覆盖当前编辑）")
                    .font(.caption.bold())
                Spacer()
            }
            Text(vm.unsavedConfigDiffSummary.joined(separator: " · "))
                .font(.caption2)
                .foregroundStyle(.secondary)
        }
        .padding(10)
        .background(Color.orange.opacity(0.10))
        .clipShape(RoundedRectangle(cornerRadius: 8))
    }

    // MARK: - WeChat Whitelist Tab

    @ViewBuilder
    private var wechatTabSections: some View {
        Section {
            HStack(spacing: 8) {
                Label("仅只读", systemImage: "lock.fill")
                    .font(.caption.weight(.semibold))
                    .padding(.horizontal, 8)
                    .padding(.vertical, 3)
                    .background(Color.green.opacity(0.14))
                    .foregroundStyle(.green)
                    .clipShape(Capsule())
                Spacer()
                Button {
                    vm.syncWechatGroups()
                } label: {
                    Label(vm.isSyncingWechatGroups ? "同步中..." : "从微信同步群列表", systemImage: "arrow.triangle.2.circlepath")
                }
                .disabled(vm.isSyncingWechatGroups)
            }

            HStack(spacing: 10) {
                TextField("", text: $searchText, prompt: Text("按群名、分类标签或会话编号搜索..."))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .multilineTextAlignment(.leading)
                    .frame(minWidth: 160, maxWidth: .infinity)
                    .accessibilityLabel("搜索微信会话")
            }

            Picker("分组", selection: $targetWechatBucket) {
                ForEach(WechatBucket.allCases) { b in
                    Text("\(b.rawValue) (\(wechatBucketCount(b)))").tag(b)
                }
            }

            if targetWechatBucket != .unassigned {
                HStack(spacing: 8) {
                    TextField("", text: $newWechatChatId, prompt: Text("输入微信群或好友会话编号"))
                        .labelsHidden()
                        .textFieldStyle(.roundedBorder)
                        .multilineTextAlignment(.leading)
                        .accessibilityLabel("微信群或好友会话编号")
                    TextField("", text: $newWechatChatName, prompt: Text("原始群名或备注（选填）"))
                        .labelsHidden()
                        .textFieldStyle(.roundedBorder)
                        .multilineTextAlignment(.leading)
                        .frame(maxWidth: 220)
                        .accessibilityLabel("原始群名或备注")
                    Button("添加") {
                        addWechatChatId()
                    }
                    .fixedSize()
                    .disabled(newWechatChatId.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }
            }
        } header: {
            Text("微信群聊与工作私聊白名单（按会话编号精确匹配）")
        } footer: {
            Text("核心群为最高频关注的工作群；业务群为一般项目/合作群；观察群为低频参考群。")
        }

        if targetWechatBucket == .unassigned {
            unassignedWechatGroupsSection
        } else {
            wechatIdListSection(
                title: "当前分组：\(targetWechatBucket.rawValue)",
                bucket: targetWechatBucket,
                ids: currentWechatList()
            )
            if targetWechatBucket == .dm {
                dmCandidatesChecklistSection
            }
        }

        Section {
            HStack(alignment: .top, spacing: 16) {
                ChipTokenEditor(
                    title: "微信自动排除标签",
                    placeholder: "如：家人、离职",
                    draft: $newExcludedTag,
                    items: vm.config.channels.wechat.excludedTags,
                    tint: .secondary,
                    addButtonTitle: "添加",
                    onAdd: { vm.config.channels.wechat.excludedTags.append($0) },
                    onDelete: { tag in vm.config.channels.wechat.excludedTags.removeAll { $0 == tag } }
                )
                ChipTokenEditor(
                    title: "排除会话名称关键词",
                    placeholder: "命中名称则自动跳过",
                    draft: $newExcludedName,
                    items: vm.config.channels.wechat.excludedNames,
                    tint: .orange,
                    addButtonTitle: "添加",
                    onAdd: { vm.config.channels.wechat.excludedNames.append($0) },
                    onDelete: { name in vm.config.channels.wechat.excludedNames.removeAll { $0 == name } }
                )
            }
            ChipTokenEditor(
                title: "附件重点关键词",
                placeholder: "如：报价、合同、规格书",
                draft: $newAttachmentKeyword,
                items: vm.config.channels.wechat.attachmentKeywords,
                tint: .blue,
                addButtonTitle: "添加",
                onAdd: { vm.config.channels.wechat.attachmentKeywords.append($0) },
                onDelete: { kw in vm.config.channels.wechat.attachmentKeywords.removeAll { $0 == kw } }
            )
        } header: {
            Text("排除与附件规则")
        } footer: {
            Text("概览：核心群 \(vm.config.channels.wechat.wave1ChatIds.count) · 业务群 \(vm.config.channels.wechat.wave2ChatIds.count) · 观察群 \(vm.config.channels.wechat.wave3ChatIds.count) · 未分配 \(unassignedWechatGroups().count) · 私聊 \(vm.config.channels.wechat.whitelistDmIds.count) · 排除 \(vm.config.channels.wechat.excludedChatIds.count)")
        }
    }

    // MARK: - Feishu Whitelist Tab

    @ViewBuilder
    private var feishuOAuthStatusPill: some View {
        let status = vm.feishuAuthStatus?.oauth.status ?? vm.health.checks.feishuUserOAuthStatus
        let days = vm.feishuAuthStatus?.oauth.refreshDaysLeft ?? 0
        let (label, color): (String, Color) = {
            switch status {
            case "ok":
                return (days > 0 ? "已授权（剩余 \(days) 天）" : "已授权", .green)
            case "expiring_soon":
                return ("即将过期（剩余 \(days) 天）", .orange)
            case "refreshing":
                return ("自动续期中...", .blue)
            case "expired", "uncertain_refresh":
                return ("已失效，需重新授权", .red)
            case "missing_app_secret":
                return ("未写入 App Secret", .orange)
            case "keychain_error", "error":
                return ("钥匙串读取异常", .red)
            case "missing":
                return ("未授权", .secondary)
            default:
                return ("待检测", .secondary)
            }
        }()
        Text(label)
            .font(.caption.weight(.semibold))
            .padding(.horizontal, 8)
            .padding(.vertical, 3)
            .background(color.opacity(0.14))
            .foregroundStyle(color)
            .clipShape(Capsule())
    }

    @ViewBuilder
    private var feishuTabSections: some View {
        let allGroups = vm.feishuCatalogGroups
        let filtered = filteredFeishuGroups(from: allGroups)
        let monitoredSet = Set(vm.config.channels.feishu.monitoredChatIds)

        Section {
            Picker("连接模式", selection: $vm.config.channels.feishu.transportMode) {
                ForEach(FeishuTransportMode.allCases) { m in
                    Text(m.displayName).tag(m)
                }
            }
            .pickerStyle(.segmented)

            if vm.config.channels.feishu.transportMode == .directApi {
                LabeledContent("飞书 App ID") {
                    TextField("", text: $vm.config.channels.feishu.botAppId, prompt: Text("cli_xxxxxxxx"))
                        .labelsHidden()
                        .textFieldStyle(.roundedBorder)
                        .font(.system(.body, design: .monospaced))
                }
                LabeledContent("本人 open_id") {
                    TextField("", text: $vm.config.channels.feishu.userOpenId, prompt: Text("ou_demo_..."))
                        .labelsHidden()
                        .textFieldStyle(.roundedBorder)
                        .font(.system(.body, design: .monospaced))
                }
                LabeledContent("App Secret") {
                    HStack(spacing: 8) {
                        SecureField("", text: $feishuAppSecretDraft, prompt: Text(vm.feishuAuthStatus?.oauth.hasAppSecret == true ? "已存入系统钥匙串（留空不变）" : "粘贴自建应用 App Secret"))
                            .labelsHidden()
                            .textFieldStyle(.roundedBorder)
                        Button("写入钥匙串") {
                            let val = feishuAppSecretDraft
                            vm.saveFeishuAppSecret(val) {
                                feishuAppSecretDraft = ""
                            }
                        }
                        .disabled(vm.isFeishuAuthBusy || feishuAppSecretDraft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    }
                }
                LabeledContent("个人 OAuth 授权") {
                    HStack(spacing: 8) {
                        feishuOAuthStatusPill
                        Spacer()
                        Button(vm.isFeishuAuthBusy ? "处理中..." : "浏览器一键授权 / 续期") {
                            vm.startFeishuDirectAuth()
                        }
                        .disabled(vm.isFeishuAuthBusy)
                        Button("刷新状态") {
                            vm.refreshFeishuAuthStatus(reportErrors: true)
                        }
                        .disabled(vm.isFeishuAuthBusy)
                        if vm.feishuAuthStatus?.oauth.authorized == true || vm.feishuAuthStatus?.oauth.status == "expired" || vm.feishuAuthStatus?.oauth.status == "uncertain_refresh" {
                            Button("注销", role: .destructive) {
                                vm.logoutFeishuDirectAuth()
                            }
                            .disabled(vm.isFeishuAuthBusy || vm.hasUnsavedFeishuIdentityEdits)
                        }
                    }
                }
                if let ch = vm.feishuAuthChallenge {
                    HStack(spacing: 8) {
                        Image(systemName: "safari")
                            .foregroundStyle(.blue)
                        Text("等待浏览器确认授权（验证码：\(ch.userCode)）")
                            .font(.caption)
                            .textSelection(.enabled)
                    }
                }
            }
        } header: {
            Text("飞书连接模式（严格二选一，授权完全隔离）")
        } footer: {
            if vm.config.channels.feishu.transportMode == .directApi {
                Text("原生直连模式通过系统钥匙串独立维护凭据、零 lark-cli 常驻进程且绝不读取 ~/.lark-cli/；云端飞书妙记自动搜索仅在 lark-cli 模式下可用（本地语音投递箱正常）。切换后请点击底部「保存并生效」。")
            } else {
                Text("当前使用 lark-cli 模式，由本机 lark-cli 统一管理飞书授权；如需零常驻进程与原生高速采集，可切换至「原生直连模式」。")
            }
        }
        .onAppear {
            if vm.config.channels.feishu.transportMode == .directApi && vm.feishuAuthStatus == nil {
                vm.refreshFeishuAuthStatus()
            }
        }
        .onChange(of: vm.config.channels.feishu.transportMode) { _, newMode in
            if newMode == .directApi {
                vm.refreshFeishuAuthStatus()
            }
        }

        Section {
            HStack(spacing: 8) {
                Text("已监控 \(monitoredSet.count) / 共 \(allGroups.count) 群")
                    .font(.caption.weight(.semibold))
                    .padding(.horizontal, 8)
                    .padding(.vertical, 3)
                    .background(Color.blue.opacity(0.14))
                    .foregroundStyle(.blue)
                    .clipShape(Capsule())
                Spacer()
                Button {
                    vm.syncFeishuGroups()
                } label: {
                    Label(vm.isSyncingFeishuGroups ? "同步中..." : "从飞书同步群列表", systemImage: "arrow.triangle.2.circlepath")
                }
                .disabled(vm.isSyncingFeishuGroups)
            }

            TextField("", text: $feishuSearchText, prompt: Text("按飞书群名、分类或群编号搜索..."))
                .labelsHidden()
                .textFieldStyle(.roundedBorder)
                .multilineTextAlignment(.leading)
                .accessibilityLabel("搜索飞书群")

            Picker("筛选", selection: $feishuFilter) {
                ForEach(FeishuFilter.allCases) { f in
                    Text(f.rawValue).tag(f)
                }
            }
        } header: {
            Text("飞书群聊监控白名单（严格区分外部合作群与内部群）")
        } footer: {
            Text("外部合作群共 \(allGroups.filter { $0.external }.count) 个（优先级自动 +1，对外回复仅出草稿）。")
        }

        Section {
            HStack(spacing: 8) {
                Text("当前显示 \(filtered.count) 个飞书群")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Spacer()
                if !filtered.isEmpty {
                    Button("全选当前 (\(filtered.count))") {
                        for group in filtered {
                            toggleFeishuGroup(group, enabled: true)
                        }
                    }
                    .controlSize(.small)
                    Button("取消全选") {
                        pendingConfirm = .clearFeishu(filtered.map(\.chatId))
                    }
                    .controlSize(.small)
                }
            }

            if filtered.isEmpty {
                Text("暂无匹配的飞书群。可点击上方「从飞书同步群列表」拉取最新全量群聊。")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } else {
                ForEach(filtered) { group in
                    let isMonitored = monitoredSet.contains(group.chatId)
                    HStack(spacing: 10) {
                        Toggle(
                            "",
                            isOn: Binding(
                                get: { isMonitored },
                                set: { enabled in
                                    toggleFeishuGroup(group, enabled: enabled)
                                }
                            )
                        )
                        .labelsHidden()
                        .toggleStyle(.checkbox)
                        .accessibilityLabel("监控飞书群 \(group.name)")

                        VStack(alignment: .leading, spacing: 3) {
                            HStack(spacing: 6) {
                                Text(group.name)
                                    .font(.body)
                                    .lineLimit(1)
                                Text(group.external ? "外部合作" : "内部群")
                                    .font(.caption2.bold())
                                    .padding(.horizontal, 6)
                                    .padding(.vertical, 2)
                                    .background((group.external ? Color.orange : Color.secondary).opacity(0.14))
                                    .foregroundStyle(group.external ? .orange : .secondary)
                                    .clipShape(Capsule())
                                    .fixedSize()
                                if !group.category.isEmpty {
                                    Text(group.category)
                                        .font(.caption2)
                                        .padding(.horizontal, 6)
                                        .padding(.vertical, 2)
                                        .background(Color.secondary.opacity(0.10))
                                        .foregroundStyle(.secondary)
                                        .clipShape(Capsule())
                                        .fixedSize()
                                }
                            }
                            Text(group.chatId)
                                .font(.system(.caption, design: .monospaced))
                                .foregroundStyle(.secondary)
                                .textSelection(.enabled)
                        }
                        Spacer(minLength: 8)
                    }
                }
            }
        }

        Section("邮件识别规则") {
            LabeledContent("本人邮箱") {
                TextField("", text: $vm.config.channels.feishu.selfEmail, prompt: Text("用于区分自己发出的邮件（如 name@company.com）"))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .multilineTextAlignment(.leading)
                    .frame(minWidth: 240, maxWidth: 420)
                    .accessibilityLabel("本人邮箱")
            }
            ChipTokenEditor(
                title: "公共邮箱排除列表（不计入客户往来）",
                placeholder: "如：support@company.com、noreply@",
                draft: $newPublicMailbox,
                items: vm.config.channels.feishu.publicMailboxes,
                tint: .secondary,
                emptyText: "尚未配置公共邮箱",
                transform: { $0.lowercased() },
                onAdd: { vm.config.channels.feishu.publicMailboxes.append($0) },
                onDelete: { mail in vm.config.channels.feishu.publicMailboxes.removeAll { $0 == mail } }
            )
        }
    }

    // MARK: - WhatsApp Whitelist Tab

    @ViewBuilder
    private var whatsappTabSections: some View {
        let allRows = allWhatsappSessionRows()
        let filteredRows = filterWhatsappRows(allRows)
        let selectedSet = Set(vm.config.channels.whatsapp.whitelistJids.filter { WhatsAppReader.isGroupJid($0) })

        Section {
            HStack(spacing: 8) {
                Text("已勾选 \(selectedSet.count) / 共 \(allRows.count) 群")
                    .font(.caption.weight(.semibold))
                    .padding(.horizontal, 8)
                    .padding(.vertical, 3)
                    .background(Color.blue.opacity(0.14))
                    .foregroundStyle(.blue)
                    .clipShape(Capsule())
                Spacer()
                Button {
                    vm.loadWhatsAppSessions()
                } label: {
                    Label(vm.isLoadingWhatsAppSessions ? "刷新中..." : "刷新群聊列表", systemImage: "arrow.triangle.2.circlepath")
                }
                .disabled(vm.isLoadingWhatsAppSessions)
            }

            TextField("", text: $whatsappSearchText, prompt: Text("按群聊名称或群编号搜索..."))
                .labelsHidden()
                .textFieldStyle(.roundedBorder)
                .multilineTextAlignment(.leading)
                .accessibilityLabel("搜索 WhatsApp 群聊")

            Picker("筛选", selection: $whatsappFilter) {
                ForEach(WhatsappFilter.allCases) { f in
                    Text(f.rawValue).tag(f)
                }
            }

            if let err = vm.whatsappSessionError {
                HStack(spacing: 8) {
                    Text("读取提示：\(err)")
                        .font(.caption)
                        .foregroundStyle(.orange)
                    if err.localizedCaseInsensitiveContains("tcc") {
                        Spacer()
                        Button("打开完全磁盘访问权限") {
                            vm.openFullDiskAccessSettings()
                        }
                        .controlSize(.small)
                    }
                }
            }
        } header: {
            Text("WhatsApp 群聊白名单（仅监控群聊，不读取私聊和系统通知）")
        }

        Section {
            HStack(spacing: 8) {
                Text("当前显示 \(filteredRows.count) 个群聊")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Spacer()
                if !filteredRows.isEmpty {
                    Button("全选当前 (\(filteredRows.count))") {
                        for row in filteredRows {
                            toggleWhatsappJid(row.jid, enabled: true)
                        }
                    }
                    .controlSize(.small)
                    Button("取消全选") {
                        pendingConfirm = .clearWhatsapp(filteredRows.map(\.jid))
                    }
                    .controlSize(.small)
                }
            }

            if filteredRows.isEmpty {
                Text("暂无匹配的 WhatsApp 群聊。可点击上方「刷新群聊列表」同步本机群组列表。")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } else {
                ForEach(filteredRows) { row in
                    let isSelected = selectedSet.contains(row.jid)
                    HStack(spacing: 10) {
                        Toggle(
                            "",
                            isOn: Binding(
                                get: { isSelected },
                                set: { checked in
                                    toggleWhatsappJid(row.jid, enabled: checked)
                                }
                            )
                        )
                        .labelsHidden()
                        .toggleStyle(.checkbox)
                        .accessibilityLabel("监控 WhatsApp 群 \(row.displayName)")

                        VStack(alignment: .leading, spacing: 3) {
                            HStack(spacing: 6) {
                                Text(row.displayName)
                                    .font(.body)
                                    .lineLimit(1)
                                Text("群聊")
                                    .font(.caption2.bold())
                                    .padding(.horizontal, 6)
                                    .padding(.vertical, 2)
                                    .background(Color.blue.opacity(0.14))
                                    .foregroundStyle(.blue)
                                    .clipShape(Capsule())
                                    .fixedSize()
                                if row.messageCount > 0 {
                                    Text("\(row.messageCount) 条")
                                        .font(.caption2)
                                        .padding(.horizontal, 6)
                                        .padding(.vertical, 2)
                                        .background(Color.secondary.opacity(0.10))
                                        .foregroundStyle(.secondary)
                                        .clipShape(Capsule())
                                        .fixedSize()
                                }
                            }
                            Text(row.jid)
                                .font(.system(.caption, design: .monospaced))
                                .foregroundStyle(.secondary)
                                .textSelection(.enabled)
                        }

                        Spacer(minLength: 8)

                        Text("最近活跃：\(row.lastActiveText)")
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(.secondary)
                            .fixedSize()
                    }
                }
            }
        } footer: {
            Text("共 \(allRows.count) 个群聊 · 已勾选 \(selectedSet.count) 个")
        }

        Section("高级") {
            DisclosureGroup("WhatsApp 数据库路径设置", isExpanded: $showWhatsappDbPath) {
                LabeledContent("数据库路径") {
                    HStack(spacing: 8) {
                        TextField("", text: $vm.config.channels.whatsapp.dbPath, prompt: Text("WhatsApp 数据库文件路径"))
                            .labelsHidden()
                            .textFieldStyle(.roundedBorder)
                            .multilineTextAlignment(.leading)
                            .accessibilityLabel("WhatsApp 数据库路径")
                        FinderPathPickerButton(
                            title: "选择 WhatsApp 数据库文件",
                            mode: .file,
                            assistantHome: vm.configStore.assistantHome
                        ) { selected in
                            vm.config.channels.whatsapp.dbPath = selected
                        }
                    }
                    .frame(minWidth: 240, maxWidth: 420)
                }
                .padding(.top, 6)
            }
        }
    }

    // MARK: - Entities & Departed Members Dictionary Tab

    @ViewBuilder
    private var dictionaryTabSections: some View {
        let locked = (vm.entitiesLoadError != nil)

        Section {
            LabeledContent("公司名称") {
                HStack(spacing: 10) {
                    TextField("", text: $vm.entities.company, prompt: Text("填写公司全称"))
                        .labelsHidden()
                        .textFieldStyle(.roundedBorder)
                        .multilineTextAlignment(.leading)
                        .disabled(locked)
                        .accessibilityLabel("公司名称")
                    Text("已登记 \(vm.entities.contacts.count) 人")
                        .font(.caption.monospacedDigit())
                        .foregroundStyle(.secondary)
                        .fixedSize()
                }
                .frame(minWidth: 240, maxWidth: 420)
            }

            HStack(spacing: 8) {
                TextField("", text: $newAliasKey, prompt: Text("产品或项目主名称（例如：Model-A）"))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .multilineTextAlignment(.leading)
                    .frame(maxWidth: 220)
                    .disabled(locked)
                    .accessibilityLabel("产品或项目主名称")
                TextField("", text: $newAliasValues, prompt: Text("别名列表（用逗号分隔）"))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .multilineTextAlignment(.leading)
                    .disabled(locked)
                    .accessibilityLabel("别名列表")
                Button("添加/更新型号") {
                    let modelName = newAliasKey.trimmingCharacters(in: .whitespacesAndNewlines)
                    guard !modelName.isEmpty else { return }
                    let vals = newAliasValues
                        .split(separator: ",")
                        .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
                        .filter { !$0.isEmpty }
                    if let idx = vm.entities.products.firstIndex(where: { $0.model == modelName }) {
                        vm.entities.products[idx].aliases = vals
                    } else {
                        vm.entities.products.append(ProductEntity(model: modelName, aliases: vals))
                    }
                    vm.saveEntities()
                    newAliasKey = ""
                    newAliasValues = ""
                }
                .disabled(locked || newAliasKey.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }

            if vm.entities.products.isEmpty {
                Text("暂无产品型号别名")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } else {
                ForEach(vm.entities.products) { product in
                    HStack(spacing: 10) {
                        Text(product.model)
                            .font(.body.weight(.medium))
                        Text(product.aliases.joined(separator: ", "))
                            .font(.caption)
                            .foregroundStyle(.secondary)
                        Spacer()
                        Button("删除", role: .destructive) {
                            pendingConfirm = .deleteProductAlias(product.model)
                        }
                        .disabled(locked)
                    }
                }
            }
        } header: {
            Text("产品 / 项目别名词典")
        } footer: {
            Text("将产品型号、项目代号及常用简称归并到统一名称，便于晨报和待办自动聚合。")
        }

        // Departed / Offboarded Members Section
        Section("离职 / 已退出成员名单（避免误分配待办与私聊追踪）") {
            HStack(spacing: 8) {
                TextField("", text: $newDepartedName, prompt: Text("姓名（例如：张三）"))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .multilineTextAlignment(.leading)
                    .frame(maxWidth: 180)
                    .disabled(locked)
                    .accessibilityLabel("离职成员姓名")
                TextField("", text: $newDepartedRole, prompt: Text("原岗位或备注（选填）"))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .multilineTextAlignment(.leading)
                    .frame(maxWidth: 180)
                    .disabled(locked)
                    .accessibilityLabel("原岗位或备注")
                TextField("", text: $newDepartedWechatId, prompt: Text("微信或飞书编号（选填）"))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .multilineTextAlignment(.leading)
                    .disabled(locked)
                    .accessibilityLabel("微信或飞书编号")
                Button("标记离职") {
                    addDepartedMember()
                }
                .disabled(locked || newDepartedName.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }

            let departedIndices = departedContactIndices()
            if departedIndices.isEmpty {
                Text("当前无已登记的离职成员")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } else {
                ForEach(departedIndices, id: \.self) { idx in
                    let contact = vm.entities.contacts[idx]
                    let name = contact["name"]?.stringValue ?? "未命名"
                    let role = contact["role"]?.stringValue ?? ""
                    let departedAt = contact["departed_at"]?.stringValue ?? ""
                    let wechatId = contact["wechat_id"]?.stringValue ?? ""

                    HStack(spacing: 8) {
                        Text("已离职")
                            .font(.caption2.bold())
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(Color.secondary.opacity(0.18))
                            .clipShape(Capsule())
                        Text(name)
                            .font(.body.weight(.medium))
                        if !role.isEmpty {
                            Text("· \(role)")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        if !wechatId.isEmpty {
                            Text("(\(wechatId))")
                                .font(.system(.caption, design: .monospaced))
                                .foregroundStyle(.secondary)
                        }
                        if !departedAt.isEmpty {
                            Text("登记 \(departedAt)")
                                .font(.caption.monospacedDigit())
                                .foregroundStyle(.secondary)
                        }
                        Spacer()
                        Button("恢复在职") {
                            restoreDepartedMember(at: idx)
                        }
                        .disabled(locked)
                        Button("移除", role: .destructive) {
                            pendingConfirm = .removeDepartedMember(idx, name)
                        }
                        .disabled(locked)
                    }
                }
            }
        }

        // Excluded Work Scopes / Team Role Boundaries
        Section {
            HStack(spacing: 8) {
                TextField("", text: $newExcludedScope, prompt: Text("工作范围（如：财务打款、预付款、退款、水单）"))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .multilineTextAlignment(.leading)
                    .frame(minWidth: 200, maxWidth: .infinity)
                    .disabled(locked)
                    .accessibilityLabel("工作范围")
                TextField("", text: $newExcludedOwner, prompt: Text("负责人（如：财务部 / 行政同事）"))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .multilineTextAlignment(.leading)
                    .frame(maxWidth: 180)
                    .disabled(locked)
                    .accessibilityLabel("负责人")
                TextField("", text: $newExcludedNote, prompt: Text("补充规则（选填）"))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .multilineTextAlignment(.leading)
                    .frame(maxWidth: 170)
                    .disabled(locked)
                    .accessibilityLabel("补充规则")
                Button("添加") {
                    addExcludedWorkScope()
                }
                .disabled(locked || newExcludedScope.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }

            if vm.entities.excludedWorkScopes.isEmpty {
                Text("暂未配置非本人职责过滤规则")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } else {
                ForEach(vm.entities.excludedWorkScopes) { item in
                    HStack(alignment: .center, spacing: 8) {
                        VStack(alignment: .leading, spacing: 2) {
                            HStack(spacing: 6) {
                                Text(item.scope)
                                    .font(.body)
                                if !item.owner.isEmpty {
                                    Text(item.owner)
                                        .font(.caption2.weight(.medium))
                                        .padding(.horizontal, 7)
                                        .padding(.vertical, 2)
                                        .background(Color.blue.opacity(0.12))
                                        .foregroundStyle(.blue)
                                        .clipShape(Capsule())
                                        .fixedSize()
                                }
                            }
                            if !item.note.isEmpty {
                                Text(item.note)
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                            }
                        }
                        Spacer(minLength: 8)
                        Button {
                            pendingConfirm = .removeExcludedScope(item)
                        } label: {
                            Image(systemName: "xmark.circle.fill")
                                .foregroundStyle(.secondary)
                        }
                        .buttonStyle(.plain)
                        .disabled(locked)
                        .help("移除此过滤规则")
                        .accessibilityLabel("移除非本人职责过滤规则")
                    }
                }
            }
        } header: {
            Text("非本人职责过滤（团队分工）")
        } footer: {
            Text("明确归其他同事负责的工作（如财务打款、行政等），AI 分诊时不会自动派进你的待办、承诺或复发问题（除非有人明确 @你 审批或拍板）。")
        }
    }

    // MARK: - WeChat Bucket Helpers

    private func wechatBucketIds(_ bucket: WechatBucket) -> [String] {
        switch bucket {
        case .wave1: return vm.config.channels.wechat.wave1ChatIds
        case .wave2: return vm.config.channels.wechat.wave2ChatIds
        case .wave3: return vm.config.channels.wechat.wave3ChatIds
        case .unassigned: return unassignedWechatGroups().map(\.chatId)
        case .dm: return vm.config.channels.wechat.whitelistDmIds
        case .excluded: return vm.config.channels.wechat.excludedChatIds
        }
    }

    private func wechatBucketCount(_ bucket: WechatBucket) -> Int {
        wechatBucketIds(bucket).count
    }

    private func unassignedWechatGroups() -> [ChatCatalogItem] {
        let assigned = Set(vm.config.channels.wechat.wave1ChatIds)
            .union(vm.config.channels.wechat.wave2ChatIds)
            .union(vm.config.channels.wechat.wave3ChatIds)
            .union(vm.config.channels.wechat.excludedChatIds)
        let query = searchText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return vm.wechatCatalogGroups.filter { item in
            guard !assigned.contains(item.chatId) else { return false }
            if query.isEmpty { return true }
            return item.chatId.lowercased().contains(query)
                || item.name.lowercased().contains(query)
                || item.category.lowercased().contains(query)
        }
    }

    private func filteredFeishuGroups(from all: [ChatCatalogItem]) -> [ChatCatalogItem] {
        let monitored = Set(vm.config.channels.feishu.monitoredChatIds)
        let query = feishuSearchText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return all.filter { g in
            switch feishuFilter {
            case .all: break
            case .monitored: if !monitored.contains(g.chatId) { return false }
            case .external: if !g.external { return false }
            case .internalGroup: if g.external { return false }
            }
            if query.isEmpty { return true }
            return g.name.lowercased().contains(query)
                || g.chatId.lowercased().contains(query)
                || g.category.lowercased().contains(query)
        }
    }

    private func toggleFeishuGroup(_ group: ChatCatalogItem, enabled: Bool) {
        if enabled {
            if !vm.config.channels.feishu.monitoredChatIds.contains(group.chatId) {
                vm.config.channels.feishu.monitoredChatIds.append(group.chatId)
            }
            if group.external && !vm.config.channels.feishu.externalChatIds.contains(group.chatId) {
                vm.config.channels.feishu.externalChatIds.append(group.chatId)
            }
        } else {
            vm.config.channels.feishu.monitoredChatIds.removeAll { $0 == group.chatId }
            vm.config.channels.feishu.externalChatIds.removeAll { $0 == group.chatId }
        }
    }

    @ViewBuilder
    private var unassignedWechatGroupsSection: some View {
        let groups = unassignedWechatGroups()
        Section {
            HStack(spacing: 8) {
                Text("待分配的已登记微信工作群（\(groups.count) 个）")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Spacer()
                if !groups.isEmpty {
                    Button("全部加入业务群 (\(groups.count))") {
                        for item in groups { appendToBucket(item.chatId, bucket: .wave2) }
                    }
                    .controlSize(.small)
                    Button("全部加入观察群") {
                        for item in groups { appendToBucket(item.chatId, bucket: .wave3) }
                    }
                    .controlSize(.small)
                    Button("全部排除") {
                        pendingConfirm = .excludeAllUnassignedWechat(groups.map(\.chatId))
                    }
                    .controlSize(.small)
                    .foregroundStyle(.secondary)
                }
            }

            if groups.isEmpty {
                Text("没有未分配的工作群（可点击上方「从微信同步群列表」发现新群）。")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } else {
                ForEach(groups) { item in
                    HStack(spacing: 10) {
                        VStack(alignment: .leading, spacing: 3) {
                            HStack(spacing: 6) {
                                Text(item.name)
                                    .font(.body)
                                    .lineLimit(1)
                                if !item.category.isEmpty {
                                    Text(item.category)
                                        .font(.caption2)
                                        .padding(.horizontal, 6)
                                        .padding(.vertical, 2)
                                        .background(Color.secondary.opacity(0.12))
                                        .foregroundStyle(.secondary)
                                        .clipShape(Capsule())
                                        .fixedSize()
                                }
                                if item.activeTier == "low_freq" {
                                    Text("低频")
                                        .font(.caption2)
                                        .padding(.horizontal, 5)
                                        .padding(.vertical, 2)
                                        .background(Color.secondary.opacity(0.08))
                                        .foregroundStyle(.tertiary)
                                        .clipShape(Capsule())
                                        .fixedSize()
                                }
                                if !item.lastActive.isEmpty {
                                    Text(item.lastActive)
                                        .font(.caption2.monospacedDigit())
                                        .foregroundStyle(.tertiary)
                                        .fixedSize()
                                }
                            }
                            Text(item.chatId)
                                .font(.system(.caption, design: .monospaced))
                                .foregroundStyle(.secondary)
                                .textSelection(.enabled)
                        }
                        Spacer(minLength: 8)
                        Button("核心群") { appendToBucket(item.chatId, bucket: .wave1) }
                            .controlSize(.small)
                        Button("业务群") { appendToBucket(item.chatId, bucket: .wave2) }
                            .controlSize(.small)
                        Button("观察群") { appendToBucket(item.chatId, bucket: .wave3) }
                            .controlSize(.small)
                        Button("排除") { appendToBucket(item.chatId, bucket: .excluded) }
                            .controlSize(.small)
                            .foregroundStyle(.secondary)
                    }
                }
            }
        }
    }

    @ViewBuilder
    private var dmCandidatesChecklistSection: some View {
        let query = dmCandidateSearchText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let candidates = vm.dmCandidates.filter { c in
            query.isEmpty
                || c.name.lowercased().contains(query)
                || c.chatId.lowercased().contains(query)
                || c.source.lowercased().contains(query)
        }
        let dmSet = Set(vm.config.channels.wechat.whitelistDmIds)
        Section {
            HStack(spacing: 8) {
                TextField("", text: $dmCandidateSearchText, prompt: Text("筛选姓名、来源标签或群名..."))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .multilineTextAlignment(.leading)
                    .accessibilityLabel("筛选候选联系人")
                if !candidates.isEmpty {
                    Button("全选当前 (\(candidates.count))") {
                        for c in candidates { appendToBucket(c.chatId, bucket: .dm) }
                    }
                    .controlSize(.small)
                    Button("取消全选") {
                        pendingConfirm = .clearWechatDm(candidates.map(\.chatId))
                    }
                    .controlSize(.small)
                }
            }

            if candidates.isEmpty {
                Text("暂无匹配候选联系人。")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } else {
                ForEach(candidates) { c in
                    let checked = dmSet.contains(c.chatId)
                    HStack(spacing: 8) {
                        Toggle(
                            "",
                            isOn: Binding(
                                get: { checked },
                                set: { on in
                                    if on {
                                        appendToBucket(c.chatId, bucket: .dm)
                                    } else {
                                        removeFromBucket(c.chatId, bucket: .dm)
                                    }
                                }
                            )
                        )
                        .labelsHidden()
                        .toggleStyle(.checkbox)
                        .accessibilityLabel("监控工作好友私聊 \(c.name)")

                        VStack(alignment: .leading, spacing: 2) {
                            HStack(spacing: 6) {
                                Text(c.name)
                                    .font(.body)
                                    .lineLimit(1)
                                Text(c.priority)
                                    .font(.caption2.bold())
                                    .padding(.horizontal, 5)
                                    .padding(.vertical, 1)
                                    .background((c.priority == "P0" ? Color.orange : Color.blue).opacity(0.14))
                                    .foregroundStyle(c.priority == "P0" ? .orange : .blue)
                                    .clipShape(Capsule())
                                    .fixedSize()
                                if !c.source.isEmpty {
                                    Text(c.source)
                                        .font(.caption2)
                                        .foregroundStyle(.secondary)
                                        .lineLimit(1)
                                }
                            }
                            Text(c.chatId)
                                .font(.system(.caption, design: .monospaced))
                                .foregroundStyle(.tertiary)
                        }
                        Spacer()
                    }
                }
            }
        } header: {
            Text("安全候选工作好友（\(candidates.count) / \(vm.dmCandidates.count) 人，已自动排除私人标签）")
        }
    }

    private func currentWechatList() -> [String] {
        let raw = wechatBucketIds(targetWechatBucket)
        let query = searchText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !query.isEmpty else { return raw }
        return raw.filter { cid in
            if cid.lowercased().contains(query) { return true }
            if let name = vm.originalChatName(for: cid), name.lowercased().contains(query) {
                return true
            }
            if vm.groupTags(for: cid).contains(where: { $0.lowercased().contains(query) }) {
                return true
            }
            return false
        }
    }

    private func addWechatChatId() {
        let chatId = newWechatChatId.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !chatId.isEmpty else { return }
        appendToBucket(chatId, bucket: targetWechatBucket)
        let chatName = newWechatChatName.trimmingCharacters(in: .whitespacesAndNewlines)
        if !chatName.isEmpty {
            vm.setChatName(chatName, for: chatId)
        }
        newWechatChatId = ""
        newWechatChatName = ""
    }

    private func appendToBucket(_ chatId: String, bucket: WechatBucket) {
        switch bucket {
        case .wave1:
            if !vm.config.channels.wechat.wave1ChatIds.contains(chatId) {
                vm.config.channels.wechat.wave1ChatIds.append(chatId)
            }
        case .wave2:
            if !vm.config.channels.wechat.wave2ChatIds.contains(chatId) {
                vm.config.channels.wechat.wave2ChatIds.append(chatId)
            }
        case .wave3:
            if !vm.config.channels.wechat.wave3ChatIds.contains(chatId) {
                vm.config.channels.wechat.wave3ChatIds.append(chatId)
            }
        case .unassigned:
            break
        case .dm:
            if !vm.config.channels.wechat.whitelistDmIds.contains(chatId) {
                vm.config.channels.wechat.whitelistDmIds.append(chatId)
            }
        case .excluded:
            if !vm.config.channels.wechat.excludedChatIds.contains(chatId) {
                vm.config.channels.wechat.excludedChatIds.append(chatId)
            }
        }
    }

    private func removeFromBucket(_ chatId: String, bucket: WechatBucket) {
        switch bucket {
        case .wave1: vm.config.channels.wechat.wave1ChatIds.removeAll { $0 == chatId }
        case .wave2: vm.config.channels.wechat.wave2ChatIds.removeAll { $0 == chatId }
        case .wave3: vm.config.channels.wechat.wave3ChatIds.removeAll { $0 == chatId }
        case .unassigned: break
        case .dm: vm.config.channels.wechat.whitelistDmIds.removeAll { $0 == chatId }
        case .excluded: vm.config.channels.wechat.excludedChatIds.removeAll { $0 == chatId }
        }
    }

    private func moveWechatChatId(_ chatId: String, from source: WechatBucket, to destination: WechatBucket) {
        guard source != destination else { return }
        removeFromBucket(chatId, bucket: source)
        appendToBucket(chatId, bucket: destination)
    }

    @ViewBuilder
    private func wechatIdListSection(title: String, bucket: WechatBucket, ids: [String]) -> some View {
        Section {
            if !ids.isEmpty {
                HStack(spacing: 8) {
                    Text("共 \(ids.count) 项")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Spacer()
                    Button("清空当前显示 (\(ids.count))", role: .destructive) {
                        pendingConfirm = .clearWechatBucket(bucket, ids)
                    }
                    .controlSize(.small)
                }
            }

            if ids.isEmpty {
                Text("暂无记录")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } else {
                ForEach(ids, id: \.self) { cid in
                    let originalName = vm.originalChatName(for: cid)
                    let tags = vm.groupTags(for: cid)
                    HStack(spacing: 10) {
                        VStack(alignment: .leading, spacing: 3) {
                            if originalName != nil || !tags.isEmpty {
                                HStack(spacing: 6) {
                                    if let originalName {
                                        Text(originalName)
                                            .font(.body)
                                            .lineLimit(1)
                                    } else {
                                        Text("未登记群名")
                                            .font(.body)
                                            .foregroundStyle(.secondary)
                                    }
                                    ForEach(tags, id: \.self) { tag in
                                        Text(tag)
                                            .font(.caption2)
                                            .padding(.horizontal, 6)
                                            .padding(.vertical, 2)
                                            .background(Color.secondary.opacity(0.12))
                                            .foregroundStyle(.secondary)
                                            .clipShape(Capsule())
                                            .fixedSize()
                                    }
                                }
                            }
                            Text(cid)
                                .font(.system(.caption, design: .monospaced))
                                .foregroundStyle((originalName == nil && tags.isEmpty) ? .primary : .secondary)
                                .textSelection(.enabled)
                        }
                        Spacer(minLength: 8)

                        Menu(bucket == .excluded ? "恢复到..." : "移动到...") {
                            ForEach(WechatBucket.allCases.filter { $0 != bucket && $0 != .unassigned }) { dest in
                                Button(dest == .excluded ? "移入排除列表" : dest.rawValue) {
                                    moveWechatChatId(cid, from: bucket, to: dest)
                                }
                            }
                        }
                        .fixedSize()

                        Button("移出", role: .destructive) {
                            removeFromBucket(cid, bucket: bucket)
                        }
                    }
                }
            }
        } header: {
            Text("\(title)（\(ids.count) 项）")
        }
    }

    // MARK: - WhatsApp Helpers

    private struct WhatsappDisplayRow: Identifiable {
        var id: String { jid }
        let jid: String
        let displayName: String
        let isGroup: Bool
        let lastActiveText: String
        let messageCount: Int
    }

    private func allWhatsappSessionRows() -> [WhatsappDisplayRow] {
        var byJid: [String: WhatsappDisplayRow] = [:]

        // 1. Live --sessions-only results from WhatsApp ChatStorage.sqlite (strictly @g.us groups only)
        for session in vm.whatsappSessions where WhatsAppReader.isGroupJid(session.jid) {
            let meta = vm.whatsappSessionMeta[session.jid]
            let name = session.partnerName.isEmpty ? session.jid : session.partnerName
            let liveDate = formatWhatsappDate(session.lastMessageDate)
            let lastActive: String
            if liveDate != "—" {
                lastActive = liveDate
            } else if let metaDate = meta?.lastMessageAt, !metaDate.isEmpty {
                lastActive = metaDate
            } else {
                lastActive = "—"
            }
            byJid[session.jid] = WhatsappDisplayRow(
                jid: session.jid,
                displayName: name,
                isGroup: true,
                lastActiveText: lastActive,
                messageCount: meta?.messageCount ?? 0
            )
        }

        // 2. DashboardSnapshot.whatsappSessions metadata (from assistant.db events, strictly @g.us groups only)
        for (jid, meta) in vm.whatsappSessionMeta where WhatsAppReader.isGroupJid(jid) && byJid[jid] == nil {
            let name = vm.humanReadableChatName(for: jid) ?? jid
            let lastActive = meta.lastMessageAt.isEmpty ? "—" : meta.lastMessageAt
            byJid[jid] = WhatsappDisplayRow(
                jid: jid,
                displayName: name,
                isGroup: true,
                lastActiveText: lastActive,
                messageCount: meta.messageCount
            )
        }

        // 3. Configured whitelist group JIDs not yet seen in sessions/events
        for jid in vm.config.channels.whatsapp.whitelistJids where WhatsAppReader.isGroupJid(jid) && byJid[jid] == nil {
            let name = vm.humanReadableChatName(for: jid) ?? jid
            byJid[jid] = WhatsappDisplayRow(
                jid: jid,
                displayName: name,
                isGroup: true,
                lastActiveText: "—",
                messageCount: 0
            )
        }

        return byJid.values.sorted { a, b in
            let aHasActivity = a.lastActiveText != "—" && !a.lastActiveText.isEmpty
            let bHasActivity = b.lastActiveText != "—" && !b.lastActiveText.isEmpty
            if aHasActivity != bHasActivity {
                return aHasActivity
            }
            if a.lastActiveText != b.lastActiveText {
                return a.lastActiveText > b.lastActiveText
            }
            return a.jid < b.jid
        }
    }

    private func filterWhatsappRows(_ rows: [WhatsappDisplayRow]) -> [WhatsappDisplayRow] {
        let selected = Set(vm.config.channels.whatsapp.whitelistJids.filter { WhatsAppReader.isGroupJid($0) })
        let query = whatsappSearchText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return rows.filter { row in
            switch whatsappFilter {
            case .all: break
            case .selected: if !selected.contains(row.jid) { return false }
            }
            if query.isEmpty { return true }
            return row.jid.lowercased().contains(query)
                || row.displayName.lowercased().contains(query)
        }
    }

    private func formatWhatsappDate(_ rawTimestamp: Double) -> String {
        guard rawTimestamp > 0 else { return "—" }
        // Support both Apple CFAbsoluteTime (seconds since 2001) and Unix epoch seconds defensively.
        let date: Date
        if rawTimestamp > 1_200_000_000 {
            date = Date(timeIntervalSince1970: rawTimestamp)
        } else {
            date = Date(timeIntervalSinceReferenceDate: rawTimestamp)
        }
        return Self.dateFormatter.string(from: date)
    }

    private func toggleWhatsappJid(_ jid: String, enabled: Bool) {
        if enabled {
            guard WhatsAppReader.isGroupJid(jid) else { return }
            if !vm.config.channels.whatsapp.whitelistJids.contains(jid) {
                vm.config.channels.whatsapp.whitelistJids.append(jid)
            }
        } else {
            vm.config.channels.whatsapp.whitelistJids.removeAll { $0 == jid }
        }
    }

    // MARK: - Departed Member Helpers

    private func isDepartedContact(_ contact: [String: JSONValue]) -> Bool {
        if contact["departed"]?.boolValue == true {
            return true
        }
        let status = (contact["status"]?.stringValue ?? "").lowercased()
        return ["departed", "offboarded", "resigned", "inactive"].contains(status)
    }

    private func departedContactIndices() -> [Int] {
        vm.entities.contacts.indices.filter { isDepartedContact(vm.entities.contacts[$0]) }
    }

    private func addDepartedMember() {
        let name = newDepartedName.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !name.isEmpty, vm.entitiesLoadError == nil else { return }
        let role = newDepartedRole.trimmingCharacters(in: .whitespacesAndNewlines)
        let wechatId = newDepartedWechatId.trimmingCharacters(in: .whitespacesAndNewlines)
        let today = Self.dayFormatter.string(from: Date())

        let loweredName = name.lowercased()
        let loweredWechatId = wechatId.lowercased()

        // Update an existing contact row matching name or wechat_id instead of appending duplicates.
        if let existingIdx = vm.entities.contacts.firstIndex(where: { contact in
            let cName = contact["name"]?.stringValue?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() ?? ""
            let cWid = contact["wechat_id"]?.stringValue?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() ?? ""
            return (!loweredName.isEmpty && cName == loweredName)
                || (!loweredWechatId.isEmpty && cWid == loweredWechatId)
        }) {
            vm.entities.contacts[existingIdx]["name"] = .string(name)
            vm.entities.contacts[existingIdx]["status"] = .string("departed")
            vm.entities.contacts[existingIdx]["departed"] = .bool(true)
            vm.entities.contacts[existingIdx]["departed_at"] = .string(today)
            if !role.isEmpty {
                vm.entities.contacts[existingIdx]["role"] = .string(role)
            }
            if !wechatId.isEmpty {
                vm.entities.contacts[existingIdx]["wechat_id"] = .string(wechatId)
            }
        } else {
            var record: [String: JSONValue] = [
                "name": .string(name),
                "status": .string("departed"),
                "departed": .bool(true),
                "departed_at": .string(today)
            ]
            if !role.isEmpty {
                record["role"] = .string(role)
            }
            if !wechatId.isEmpty {
                record["wechat_id"] = .string(wechatId)
            }
            vm.entities.contacts.append(record)
        }
        vm.saveEntities()

        // Strip any matching WeChat IDs or names from DM monitoring atomically without flushing unrelated config drafts.
        var matchTokens: Set<String> = [loweredName]
        if !wechatId.isEmpty {
            matchTokens.insert(loweredWechatId)
        }
        for contact in vm.entities.contacts {
            let cName = contact["name"]?.stringValue?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            if cName.lowercased() == loweredName {
                for key in ["wechat_id", "chat_id"] {
                    if let cid = contact[key]?.stringValue?.trimmingCharacters(in: .whitespacesAndNewlines), !cid.isEmpty {
                        matchTokens.insert(cid.lowercased())
                    }
                }
            }
        }
        for candidate in vm.dmCandidates where candidate.name.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() == loweredName {
            matchTokens.insert(candidate.chatId.lowercased())
        }
        vm.stripWhitelistDmIds(matchingTokens: matchTokens)

        newDepartedName = ""
        newDepartedRole = ""
        newDepartedWechatId = ""
    }

    private func restoreDepartedMember(at index: Int) {
        guard vm.entities.contacts.indices.contains(index), vm.entitiesLoadError == nil else { return }
        vm.entities.contacts[index]["status"] = .string("active")
        vm.entities.contacts[index]["departed"] = .bool(false)
        vm.saveEntities()
    }

    private func removeDepartedMember(at index: Int) {
        guard vm.entities.contacts.indices.contains(index), vm.entitiesLoadError == nil else { return }
        vm.entities.contacts.remove(at: index)
        vm.saveEntities()
    }

    private func addExcludedWorkScope() {
        let scope = newExcludedScope.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !scope.isEmpty, vm.entitiesLoadError == nil else { return }
        let owner = newExcludedOwner.trimmingCharacters(in: .whitespacesAndNewlines)
        let note = newExcludedNote.trimmingCharacters(in: .whitespacesAndNewlines)
        let entry = ExcludedWorkScope(scope: scope, owner: owner, note: note)
        if let existingIdx = vm.entities.excludedWorkScopes.firstIndex(where: { $0.id == entry.id }) {
            vm.entities.excludedWorkScopes[existingIdx] = entry
        } else {
            vm.entities.excludedWorkScopes.append(entry)
        }
        vm.saveEntities()
        newExcludedScope = ""
        newExcludedOwner = ""
        newExcludedNote = ""
    }

    private func removeExcludedWorkScope(_ target: ExcludedWorkScope) {
        guard vm.entitiesLoadError == nil else { return }
        vm.entities.excludedWorkScopes.removeAll { $0.scope == target.scope && $0.owner == target.owner }
        vm.saveEntities()
    }

    private static let dateFormatter: DateFormatter = {
        let f = DateFormatter()
        f.locale = Locale(identifier: "en_US_POSIX")
        f.dateFormat = "yyyy-MM-dd HH:mm"
        return f
    }()

    private static let dayFormatter: DateFormatter = {
        let f = DateFormatter()
        f.locale = Locale(identifier: "en_US_POSIX")
        f.dateFormat = "yyyy-MM-dd"
        return f
    }()
}
