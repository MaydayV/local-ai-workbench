import AppKit
import Carbon.HIToolbox
import Darwin
import SwiftUI
import UserNotifications
import WorkbenchBridge

@main
struct LocalAIWorkbenchApp: App {
    @NSApplicationDelegateAdaptor(WorkbenchAppDelegate.self) private var appDelegate
    @StateObject private var vm: WorkbenchViewModel
    @Environment(\.openWindow) private var openWindow

    init() {
        let viewModel = WorkbenchViewModel()
        _vm = StateObject(wrappedValue: viewModel)
        WorkbenchAppDelegate.bootstrap(viewModel: viewModel)
    }

    var body: some Scene {
        MenuBarExtra {
            MenuBarPopoverView(vm: vm) { section in
                if let section {
                    vm.selectedSection = section
                }
                openConsoleWindow()
            }
            .onAppear {
                appDelegate.bind(viewModel: vm, openConsole: openConsoleWindow)
                vm.setSurfaceVisible("popover", true)
                vm.startPolling(intervalSeconds: 15)
            }
            .onDisappear {
                vm.setSurfaceVisible("popover", false)
            }
        } label: {
            MenuBarStatusLabel(vm: vm) {
                appDelegate.bind(viewModel: vm, openConsole: openConsoleWindow)
            }
        }
        .menuBarExtraStyle(.window)

        Window("AI助理", id: "console") {
            MainWorkspaceView(vm: vm)
                .onAppear {
                    appDelegate.bind(viewModel: vm, openConsole: openConsoleWindow)
                    vm.setSurfaceVisible("console", true)
                    vm.startPolling(intervalSeconds: 15)
                }
                .onDisappear {
                    vm.setSurfaceVisible("console", false)
                }
        }
        .defaultSize(width: 1120, height: 740)
        .commands {
            CommandMenu("工作台") {
                Button("刷新数据") {
                    Task { await vm.refreshAll() }
                }
                .keyboardShortcut("r", modifiers: .command)

                Button("保存更改") {
                    if vm.hasUnsavedConfigOrKeyEdits {
                        vm.saveConfig()
                    }
                    if vm.hasUnsavedEntitiesEdits && vm.entitiesLoadError == nil {
                        vm.saveEntities()
                    }
                }
                .keyboardShortcut("s", modifiers: .command)
                .disabled(vm.isMutatingConfigOrKeychain || (!vm.hasUnsavedConfigOrKeyEdits && (!vm.hasUnsavedEntitiesEdits || vm.entitiesLoadError != nil)))

                Divider()

                Button("今日总览") { vm.selectedSection = .overview }
                    .keyboardShortcut("1", modifiers: .command)
                Button("待办事项") { vm.selectedSection = .items }
                    .keyboardShortcut("2", modifiers: .command)
                Button("承诺雷达") { vm.selectedSection = .promises }
                    .keyboardShortcut("3", modifiers: .command)
                Button("录音纪要") { vm.selectedSection = .voice }
                    .keyboardShortcut("4", modifiers: .command)
                Button("发票报销") { vm.selectedSection = .invoices }
                    .keyboardShortcut("5", modifiers: .command)
                Divider()
                Button("复发问题") { vm.selectedSection = .issues }
                    .keyboardShortcut("6", modifiers: .command)
                Button("AI 分身") { vm.selectedSection = .persona }
                    .keyboardShortcut("7", modifiers: .command)
                Button("通道与运行") { vm.selectedSection = .runtime }
                    .keyboardShortcut("8", modifiers: .command)
            }
        }

        Settings {
            SettingsWindowView(vm: vm)
                .onAppear {
                    NSApp.activate(ignoringOtherApps: true)
                    vm.setSurfaceVisible("settings", true)
                    vm.refreshMaskedApiKey()
                    vm.startPolling(intervalSeconds: 15)
                }
                .onDisappear {
                    vm.setSurfaceVisible("settings", false)
                }
        }
    }

    private func openConsoleWindow() {
        NSApp.activate(ignoringOtherApps: true)
        openWindow(id: "console")
    }
}

private struct MenuBarStatusLabel: View {
    @ObservedObject var vm: WorkbenchViewModel
    let onReady: () -> Void

    var body: some View {
        let paused = vm.config.global.paused || vm.health.globalPaused || vm.isOfflinePaused
        Image(nsImage: MenuBarSquirrelIcon.image(for: vm.overallStatus, paused: paused))
            .renderingMode(.template)
            .accessibilityLabel("AI助理：\(vm.overallStatus.shortLabel(paused: paused))")
            .onAppear {
                onReady()
            }
    }
}

private enum MenuBarSquirrelIcon {
    enum Variant {
        case normal
        case paused
        case alert
    }

    private static let normalImage = makeTemplateImage(variant: .normal)
    private static let pausedImage = makeTemplateImage(variant: .paused)
    private static let alertImage = makeTemplateImage(variant: .alert)

    static func image(for status: OverallStatusLevel, paused: Bool) -> NSImage {
        if paused { return pausedImage }
        switch status {
        case .green: return normalImage
        case .yellow, .red: return alertImage
        }
    }

    private static func makeTemplateImage(variant: Variant) -> NSImage {
        let iconSize = NSSize(width: 18, height: 18)
        let img = NSImage(size: iconSize, flipped: false) { rect in
            guard let ctx = NSGraphicsContext.current?.cgContext else { return false }
            ctx.setShouldAntialias(true)
            ctx.setAllowsAntialiasing(true)
            ctx.saveGState()
            if variant == .paused {
                ctx.setAlpha(0.45)
                ctx.beginTransparencyLayer(auxiliaryInfo: nil)
            }

            let scale = min(rect.width, rect.height) / 24.0
            ctx.translateBy(x: rect.minX, y: rect.maxY)
            ctx.scaleBy(x: scale, y: -scale)

            // Iconic bushy S-curved squirrel tail
            let tail = CGMutablePath()
            tail.move(to: CGPoint(x: 11.4, y: 19.6))
            tail.addCurve(to: CGPoint(x: 2.0, y: 12.6), control1: CGPoint(x: 5.2, y: 20.4), control2: CGPoint(x: 1.8, y: 17.2))
            tail.addCurve(to: CGPoint(x: 6.4, y: 4.3), control1: CGPoint(x: 2.2, y: 8.2), control2: CGPoint(x: 3.6, y: 5.0))
            tail.addCurve(to: CGPoint(x: 10.2, y: 5.8), control1: CGPoint(x: 8.2, y: 3.8), control2: CGPoint(x: 10.2, y: 4.5))
            tail.addCurve(to: CGPoint(x: 7.3, y: 8.6), control1: CGPoint(x: 9.0, y: 6.2), control2: CGPoint(x: 7.7, y: 7.2))
            tail.addCurve(to: CGPoint(x: 10.8, y: 15.6), control1: CGPoint(x: 6.8, y: 11.2), control2: CGPoint(x: 8.2, y: 14.0))
            tail.closeSubpath()

            // Sitting squirrel body, rounded head, perked ear, snout & tucked paws
            let body = CGMutablePath()
            body.move(to: CGPoint(x: 10.4, y: 19.8))
            body.addCurve(to: CGPoint(x: 12.7, y: 10.2), control1: CGPoint(x: 9.7, y: 15.8), control2: CGPoint(x: 10.7, y: 12.4))
            body.addCurve(to: CGPoint(x: 13.4, y: 4.8), control1: CGPoint(x: 12.4, y: 8.2), control2: CGPoint(x: 12.1, y: 5.8))
            body.addCurve(to: CGPoint(x: 15.9, y: 6.3), control1: CGPoint(x: 14.5, y: 4.0), control2: CGPoint(x: 15.6, y: 5.0))
            body.addCurve(to: CGPoint(x: 20.8, y: 9.5), control1: CGPoint(x: 18.0, y: 6.4), control2: CGPoint(x: 20.6, y: 7.7))
            body.addCurve(to: CGPoint(x: 17.6, y: 12.2), control1: CGPoint(x: 20.9, y: 11.0), control2: CGPoint(x: 19.4, y: 12.2))
            body.addCurve(to: CGPoint(x: 20.1, y: 14.4), control1: CGPoint(x: 18.8, y: 12.7), control2: CGPoint(x: 20.2, y: 13.4))
            body.addCurve(to: CGPoint(x: 17.5, y: 15.7), control1: CGPoint(x: 20.0, y: 15.4), control2: CGPoint(x: 18.7, y: 15.7))
            body.addCurve(to: CGPoint(x: 19.3, y: 19.1), control1: CGPoint(x: 18.4, y: 16.9), control2: CGPoint(x: 19.7, y: 18.0))
            body.addQuadCurve(to: CGPoint(x: 17.5, y: 20.1), control: CGPoint(x: 19.1, y: 20.1))
            body.addLine(to: CGPoint(x: 11.0, y: 20.1))
            body.closeSubpath()

            ctx.setFillColor(NSColor.black.cgColor)
            ctx.addPath(tail)
            ctx.fillPath()
            ctx.addPath(body)
            ctx.fillPath()

            // Crisp negative-space eye & tail separation curve
            ctx.setBlendMode(.clear)
            ctx.fillEllipse(in: CGRect(x: 16.1, y: 7.8, width: 1.85, height: 1.85))
            ctx.setLineWidth(1.1)
            ctx.setLineCap(.round)
            let gap = CGMutablePath()
            gap.move(to: CGPoint(x: 9.8, y: 17.4))
            gap.addCurve(to: CGPoint(x: 10.6, y: 12.0), control1: CGPoint(x: 9.2, y: 15.2), control2: CGPoint(x: 9.7, y: 13.3))
            ctx.addPath(gap)
            ctx.strokePath()

            if variant == .alert {
                ctx.setBlendMode(.clear)
                ctx.fillEllipse(in: CGRect(x: 17.6, y: 1.4, width: 5.4, height: 5.4))
                ctx.setBlendMode(.normal)
                ctx.setFillColor(NSColor.black.cgColor)
                ctx.fillEllipse(in: CGRect(x: 18.5, y: 2.3, width: 3.6, height: 3.6))
            }

            if variant == .paused {
                ctx.endTransparencyLayer()
            }
            ctx.restoreGState()
            return true
        }
        img.isTemplate = true
        return img
    }
}

enum HealthLightState {
    case ok
    case warn
    case error
    case idle
}

struct HealthStatusIndicator: View {
    let state: HealthLightState

    var body: some View {
        Group {
            switch state {
            case .ok:
                Circle()
                    .fill(Color.green)
                    .frame(width: 7, height: 7)
            case .warn:
                Image(systemName: "exclamationmark.triangle.fill")
                    .font(.system(size: 10, weight: .semibold))
                    .foregroundStyle(.orange)
            case .error:
                Image(systemName: "xmark.circle.fill")
                    .font(.system(size: 10, weight: .semibold))
                    .foregroundStyle(.red)
            case .idle:
                Circle()
                    .strokeBorder(Color.secondary.opacity(0.45), lineWidth: 1.25)
                    .frame(width: 7, height: 7)
            }
        }
        .frame(width: 12, height: 12, alignment: .center)
    }
}

struct TaskStatusIndicator: View {
    let enabled: Bool
    let fails: Int
    let running: Bool
    var blocked: Bool = false
    var pendingFirstRun: Bool = false

    var body: some View {
        Group {
            if running {
                ProgressView()
                    .controlSize(.mini)
                    .scaleEffect(0.75)
            } else if !enabled {
                HealthStatusIndicator(state: .idle)
            } else if blocked || fails >= 2 {
                HealthStatusIndicator(state: .error)
            } else if fails == 1 {
                HealthStatusIndicator(state: .warn)
            } else if pendingFirstRun {
                HealthStatusIndicator(state: .idle)
            } else {
                HealthStatusIndicator(state: .ok)
            }
        }
        .frame(width: 12, height: 12, alignment: .center)
    }
}

struct OverallStatusBadge: View {
    let status: OverallStatusLevel
    let paused: Bool
    var customLabel: String? = nil
    var customHelp: String? = nil

    var body: some View {
        HStack(spacing: 5) {
            if paused {
                Image(systemName: "pause.circle.fill")
                    .font(.system(size: 10, weight: .semibold))
                    .foregroundStyle(.orange)
            } else {
                switch status {
                case .green:
                    Circle()
                        .fill(Color.green)
                        .frame(width: 7, height: 7)
                case .yellow:
                    Image(systemName: "exclamationmark.triangle.fill")
                        .font(.system(size: 10, weight: .semibold))
                        .foregroundStyle(.orange)
                case .red:
                    Image(systemName: "xmark.circle.fill")
                        .font(.system(size: 10, weight: .semibold))
                        .foregroundStyle(.red)
                }
            }
            Text(customLabel ?? status.shortLabel(paused: paused))
                .font(.caption)
                .foregroundStyle(paused ? .orange : (status == .green ? .secondary : status.tintColor))
        }
        .help(customHelp ?? status.label)
    }
}

private struct MainWorkspaceView: View {
    @ObservedObject var vm: WorkbenchViewModel
    @Environment(\.openSettings) private var openSettings
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var expandBannerError: Bool = false

    private var sidebarSelection: Binding<WorkspaceSection?> {
        Binding(
            get: { vm.selectedSection },
            set: { next in
                if let next {
                    vm.selectedSection = next
                }
            }
        )
    }

    var body: some View {
        let paused = vm.config.global.paused || vm.health.globalPaused
        let unresolvedIssuesCount = vm.recurringIssues.filter {
            $0.rootCauseOrFix.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        }.count

        NavigationSplitView {
            List(selection: sidebarSelection) {
                Section("日常工作") {
                    sidebarRow(.overview, badge: 0)
                    sidebarRow(.items, badge: vm.myOpenItemsCount)
                    sidebarRow(.promises, badge: vm.openPromisesCount)
                    sidebarRow(.voice, badge: 0)
                    sidebarRow(.invoices, badge: vm.invoiceSummary.totalActive)
                }

                Section("知识与系统") {
                    sidebarRow(.issues, badge: unresolvedIssuesCount)
                    sidebarRow(.persona, badge: vm.candidatePersonaRulesCount)
                    sidebarRow(
                        .runtime,
                        badge: vm.queuedPendingCount,
                        attentionColor: vm.hasRuntimeAttention ? (vm.overallStatus == .red ? .red : .orange) : nil
                    )
                }
            }
            .listStyle(.sidebar)
            .navigationSplitViewColumnWidth(min: 185, ideal: 205, max: 245)
        } detail: {
            ZStack(alignment: .bottom) {
                VStack(spacing: 0) {
                    if vm.errorBanner != nil || vm.statusBanner != nil || (!vm.statusReasons.isEmpty && (vm.selectedSection == .overview || vm.selectedSection == .runtime)) {
                        workspaceBannerStrip
                        Divider()
                    }

                    Group {
                        switch vm.selectedSection {
                        case .overview:
                            OverviewWorkspaceView(vm: vm)
                        case .items:
                            ItemsWorkspaceView(vm: vm)
                        case .promises:
                            PromisesWorkspaceView(vm: vm)
                        case .issues:
                            RecurringIssuesWorkspaceView(vm: vm)
                        case .persona:
                            PersonaWorkspaceView(vm: vm)
                        case .invoices:
                            InvoicesWorkspaceView(vm: vm)
                        case .voice:
                            VoiceWorkspaceView(vm: vm)
                        case .runtime:
                            RuntimeMonitorWorkspaceView(vm: vm)
                        }
                    }
                    .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
                }

                if let undo = vm.undoBanner {
                    UndoToastBar(
                        toast: undo,
                        onUndo: { vm.undoLastStatusChange() },
                        onDismiss: { vm.dismissUndoBanner() }
                    )
                    .frame(maxWidth: 360)
                    .padding(.bottom, 16)
                    .transition(.move(edge: .bottom).combined(with: .opacity))
                }
            }
            .animation(reduceMotion ? nil : .easeInOut(duration: 0.18), value: vm.undoBanner?.id)
            .navigationTitle(vm.selectedSection.rawValue)
            .toolbar {
                if vm.hasUnsavedConfigOrKeyEdits || vm.hasUnsavedEntitiesEdits {
                    ToolbarItem(placement: .primaryAction) {
                        HStack(spacing: 6) {
                            Text("未保存")
                                .font(.caption2.bold())
                                .padding(.horizontal, 7)
                                .padding(.vertical, 2)
                                .background(Color.orange.opacity(0.16))
                                .foregroundStyle(.orange)
                                .clipShape(Capsule())
                            Button("保存") {
                                if vm.hasUnsavedConfigOrKeyEdits {
                                    vm.saveConfig()
                                }
                                if vm.hasUnsavedEntitiesEdits && vm.entitiesLoadError == nil {
                                    vm.saveEntities()
                                }
                            }
                            .buttonStyle(.borderedProminent)
                            .controlSize(.small)
                            .disabled(vm.isMutatingConfigOrKeychain || (!vm.hasUnsavedConfigOrKeyEdits && (!vm.hasUnsavedEntitiesEdits || vm.entitiesLoadError != nil)))
                        }
                    }
                }

                ToolbarItem(placement: .primaryAction) {
                    Button {
                        vm.selectedSection = .runtime
                    } label: {
                        OverallStatusBadge(
                            status: vm.overallStatus,
                            paused: paused,
                            customLabel: vm.overallStatusShortLabel,
                            customHelp: nil
                        )
                        .padding(.horizontal, 8)
                        .fixedSize()
                    }
                    .help(vm.statusReasons.isEmpty ? vm.overallStatus.label : vm.statusReasons.joined(separator: "；"))
                }

                ToolbarItem(placement: .primaryAction) {
                    Button {
                        Task { await vm.refreshAll() }
                    } label: {
                        Label("刷新", systemImage: "arrow.clockwise")
                    }
                    .help("刷新本地数据与后台状态 (⌘R)")
                }

                ToolbarItem(placement: .primaryAction) {
                    Button {
                        NSApp.activate(ignoringOtherApps: true)
                        openSettings()
                    } label: {
                        Label("偏好设置", systemImage: "gearshape")
                    }
                    .keyboardShortcut(",", modifiers: .command)
                    .help("打开偏好设置 (⌘,)")
                }
            }
        }
        .frame(minWidth: 960, minHeight: 640)
    }

    private func sidebarRow(
        _ section: WorkspaceSection,
        badge: Int,
        attentionColor: Color? = nil
    ) -> some View {
        HStack(spacing: 6) {
            Label(section.rawValue, systemImage: section.systemImage)
            if let attentionColor {
                Spacer(minLength: 4)
                Image(systemName: attentionColor == .red ? "exclamationmark.circle.fill" : "exclamationmark.triangle.fill")
                    .font(.caption2)
                    .foregroundStyle(attentionColor)
                    .accessibilityLabel(attentionColor == .red ? "有紧急异常" : "有待关注事项")
            }
        }
        .badge(badge > 0 ? badge : 0)
        .tag(section)
    }

    @ViewBuilder
    private var workspaceBannerStrip: some View {
        let paused = vm.config.global.paused || vm.health.globalPaused
        HStack(alignment: expandBannerError ? .top : .center, spacing: 10) {
            if let err = vm.errorBanner {
                let humanized = RuntimeDisplayFormatter.humanizeError(err, chatNames: vm.chatNameLookup)
                let isVoiceError = err.localizedCaseInsensitiveContains("voice")
                    || err.localizedCaseInsensitiveContains("sensevoice")
                    || err.localizedCaseInsensitiveContains("cam++")
                    || err.localizedCaseInsensitiveContains("pyannote")
                    || err.localizedCaseInsensitiveContains("ggml")
                    || err.localizedCaseInsensitiveContains("sherpa")
                    || err.contains("本地模型")
                    || err.contains("录音")
                    || err.contains("麦克风")
                    || err.contains("声纹")
                Label(humanized, systemImage: "exclamationmark.circle.fill")
                    .font(.caption)
                    .foregroundStyle(.red)
                    .lineLimit(expandBannerError ? nil : 1)
                    .textSelection(.enabled)
                    .help(humanized)
                    .onTapGesture { expandBannerError.toggle() }
                Spacer()
                if isVoiceError {
                    Button("打开录音设置") {
                        vm.selectedSettingsPane = .voice
                        NSApp.activate(ignoringOtherApps: true)
                        openSettings()
                    }
                    .font(.caption2)
                    .controlSize(.small)
                }
                Button {
                    expandBannerError.toggle()
                } label: {
                    Image(systemName: expandBannerError ? "chevron.up" : "chevron.down")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .frame(width: 24, height: 24)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .help(expandBannerError ? "收起详情" : "展开完整错误")
                .accessibilityLabel(expandBannerError ? "收起错误详情" : "展开错误详情")
                Button {
                    expandBannerError = false
                    vm.errorBanner = nil
                } label: {
                    Image(systemName: "xmark")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .frame(width: 24, height: 24)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel("关闭错误提示")
            } else if let status = vm.statusBanner {
                Label(status, systemImage: "info.circle")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .help(status)
                Spacer()
                Button {
                    vm.statusBanner = nil
                } label: {
                    Image(systemName: "xmark")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .frame(width: 24, height: 24)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel("关闭状态提示")
            } else if !vm.statusReasons.isEmpty {
                let offlineOnly = vm.isOfflinePaused
                    && !paused
                    && vm.overallStatus != .red
                    && vm.isDaemonAlive
                    && !vm.isLlmCircuitBreakerTripped
                    && vm.statusReasons.count == 1
                Image(
                    systemName: offlineOnly
                        ? "wifi.slash"
                        : (vm.overallStatus == .red ? "exclamationmark.circle.fill" : "exclamationmark.triangle.fill")
                )
                    .font(.caption)
                    .foregroundStyle(offlineOnly ? Color.secondary : (vm.overallStatus == .red ? Color.red : Color.orange))
                Text(vm.statusReasons.joined(separator: " · "))
                    .font(.caption)
                    .foregroundStyle(vm.overallStatus == .red ? .red : .secondary)
                    .lineLimit(1)
                    .help(vm.statusReasons.joined(separator: "；"))
                Spacer()
                if paused {
                    Button("恢复运行") {
                        vm.toggleGlobalPause()
                    }
                    .font(.caption2)
                    .controlSize(.small)
                }
                if (vm.config.tasks[WorkbenchTaskID.collectWhatsapp.rawValue]?.enabled ?? false) && !vm.health.checks.tccWhatsappOk {
                    Button("打开磁盘权限") {
                        vm.openFullDiskAccessSettings()
                    }
                    .font(.caption2)
                    .controlSize(.small)
                }
            }
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 6)
        .background(Color(nsColor: .controlBackgroundColor))
    }
}

@MainActor
final class WorkbenchAppDelegate: NSObject, NSApplicationDelegate, UNUserNotificationCenterDelegate {
    private static weak var pendingBootstrapViewModel: WorkbenchViewModel?
    private static weak var activeDelegate: WorkbenchAppDelegate?
    static var shared: WorkbenchAppDelegate? { activeDelegate }

    private weak var viewModel: WorkbenchViewModel?
    private var openConsoleHandler: (() -> Void)?
    private var didFinishLaunching: Bool = false
    private var allowImmediateTermination: Bool = false
    private var isQuitPromptOpen: Bool = false
    private var powerOffObserver: NSObjectProtocol?
    private var sigtermSource: DispatchSourceSignal?

    static func bootstrap(viewModel: WorkbenchViewModel) {
        pendingBootstrapViewModel = viewModel
        // Start polling eagerly on app launch so LSUIElement menu-bar mode monitors health & DB
        // immediately without waiting for the user to click the popover.
        viewModel.startPolling(intervalSeconds: 15)
        if let delegate = activeDelegate {
            delegate.viewModel = viewModel
        }
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        Self.activeDelegate = self
        didFinishLaunching = true

        if let vm = viewModel ?? Self.pendingBootstrapViewModel {
            self.viewModel = vm
            vm.startPolling(intervalSeconds: 15)
        }

        powerOffObserver = NSWorkspace.shared.notificationCenter.addObserver(
            forName: NSWorkspace.willPowerOffNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            Task { @MainActor in
                self?.allowImmediateTermination = true
            }
        }

        signal(SIGTERM, SIG_IGN)
        let termSource = DispatchSource.makeSignalSource(signal: SIGTERM, queue: .main)
        termSource.setEventHandler { [weak self] in
            Task { @MainActor in
                self?.allowImmediateTermination = true
                self?.viewModel?.stopPolling()
                NSApp.terminate(nil)
            }
        }
        termSource.resume()
        sigtermSource = termSource

        if LocalNotifier.isBundledAppContext() {
            let center = UNUserNotificationCenter.current()
            center.delegate = self
            Task {
                await LocalNotifier.requestAuthorizationIfBundled()
            }
        }
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        if allowImmediateTermination || Self.isSystemTriggeredQuit() || viewModel == nil {
            return .terminateNow
        }
        if !isQuitPromptOpen {
            DispatchQueue.main.async { [weak self] in
                self?.requestQuitWithChoice()
            }
        }
        return .terminateCancel
    }

    func applicationWillTerminate(_ notification: Notification) {
        if let observer = powerOffObserver {
            NSWorkspace.shared.notificationCenter.removeObserver(observer)
            powerOffObserver = nil
        }
        sigtermSource?.cancel()
        sigtermSource = nil
        viewModel?.stopPolling()
    }

    func requestQuitWithChoice() {
        guard !isQuitPromptOpen else { return }
        guard let vm = viewModel ?? Self.pendingBootstrapViewModel else {
            allowImmediateTermination = true
            NSApp.terminate(nil)
            return
        }
        isQuitPromptOpen = true
        NSApp.activate(ignoringOtherApps: true)

        let alreadyPaused = vm.config.global.paused || vm.health.globalPaused
        if alreadyPaused {
            let alert = NSAlert()
            alert.alertStyle = .informational
            alert.messageText = "确定退出「AI助理」客户端？"
            alert.informativeText = "后台巡检当前已处于「全局总暂停」状态。退出仅关闭顶部菜单栏图标与桌面窗口，随时可重新打开应用。"
            alert.addButton(withTitle: "直接退出")
            alert.addButton(withTitle: "取消")
            let response = alert.runModal()
            if response == .alertFirstButtonReturn {
                allowImmediateTermination = true
                isQuitPromptOpen = false
                NSApp.terminate(nil)
            } else {
                isQuitPromptOpen = false
            }
            return
        }

        let alert = NSAlert()
        alert.alertStyle = .informational
        alert.messageText = "退出「AI助理」客户端"
        alert.informativeText = "请选择退出后的后台巡检方式：仅关闭界面时，后台定时采集与飞书监听会继续运行；选择「全局暂停并退出」会先暂停全部后台任务后再关闭界面。"
        alert.addButton(withTitle: "后台继续运行并退出")
        alert.addButton(withTitle: "全局暂停并退出")
        alert.addButton(withTitle: "取消")
        let response = alert.runModal()
        switch response {
        case .alertFirstButtonReturn:
            allowImmediateTermination = true
            isQuitPromptOpen = false
            NSApp.terminate(nil)
        case .alertSecondButtonReturn:
            Task { @MainActor [weak self] in
                guard let self else { return }
                let pauseResult = await vm.pauseGloballyBeforeQuit()
                switch pauseResult {
                case .success:
                    self.allowImmediateTermination = true
                    self.isQuitPromptOpen = false
                    NSApp.terminate(nil)
                case .failure(let err):
                    NSApp.activate(ignoringOtherApps: true)
                    let errAlert = NSAlert()
                    errAlert.alertStyle = .warning
                    errAlert.messageText = "暂停后台失败，已取消退出"
                    errAlert.informativeText = err.localizedDescription
                    errAlert.addButton(withTitle: "好")
                    errAlert.runModal()
                    self.isQuitPromptOpen = false
                }
            }
        default:
            isQuitPromptOpen = false
        }
    }

    private static func isSystemTriggeredQuit() -> Bool {
        guard let event = NSAppleEventManager.shared().currentAppleEvent,
              let reasonDesc = event.attributeDescriptor(forKeyword: AEKeyword(kAEQuitReason)) else {
            return false
        }
        let reason = reasonDesc.enumCodeValue
        let systemReasons: Set<OSType> = [
            OSType(kAELogOut),
            OSType(kAEReallyLogOut),
            OSType(kAEShowShutdownDialog),
            OSType(kAEShutDown),
            OSType(kAEShowRestartDialog),
            OSType(kAERestart)
        ]
        return systemReasons.contains(reason)
    }

    func bind(viewModel: WorkbenchViewModel, openConsole: @escaping () -> Void) {
        self.viewModel = viewModel
        self.openConsoleHandler = openConsole
        if didFinishLaunching {
            viewModel.startPolling(intervalSeconds: 15)
        }
    }

    nonisolated func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        willPresent notification: UNNotification,
        withCompletionHandler completionHandler: @escaping (UNNotificationPresentationOptions) -> Void
    ) {
        completionHandler([.banner, .sound, .list])
    }

    nonisolated func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        didReceive response: UNNotificationResponse,
        withCompletionHandler completionHandler: @escaping () -> Void
    ) {
        let targetTabRaw = response.notification.request.content.userInfo["tab"] as? String
        Task { @MainActor [weak self] in
            if let targetTabRaw, let tab = ConsoleTab(rawValue: targetTabRaw) {
                self?.viewModel?.selectedTab = tab
                switch tab {
                case .logs:
                    self?.viewModel?.selectedRuntimeTab = .runs
                    self?.viewModel?.selectedSection = .runtime
                case .channels:
                    self?.viewModel?.selectedRuntimeTab = .channels
                    self?.viewModel?.selectedSection = .runtime
                case .engine:
                    self?.viewModel?.selectedEngineSubTab = .diagnostics
                    self?.viewModel?.selectedSettingsPane = .engine
                    NSApp.activate(ignoringOtherApps: true)
                    NSApp.sendAction(Selector(("showSettingsWindow:")), to: nil, from: nil)
                case .whitelist:
                    self?.viewModel?.selectedSettingsPane = .scope
                    NSApp.activate(ignoringOtherApps: true)
                    NSApp.sendAction(Selector(("showSettingsWindow:")), to: nil, from: nil)
                }
            } else {
                self?.viewModel?.selectedSection = .runtime
            }
            if let openConsole = self?.openConsoleHandler {
                openConsole()
            } else {
                NSApp.activate(ignoringOtherApps: true)
            }
        }
        completionHandler()
    }
}
