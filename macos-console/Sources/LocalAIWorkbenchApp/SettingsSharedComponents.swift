import AppKit
import SwiftUI
import WorkbenchBridge

/// Shared wrapping chip/token editor supporting Enter-to-add, batch delimiter splitting,
/// case-insensitive deduplication, and accessible delete buttons.
struct ChipTokenEditor: View {
    let title: String
    let placeholder: String
    @Binding var draft: String
    let items: [String]
    var tint: Color = .accentColor
    var emptyText: String = "暂无条目"
    var addButtonTitle: String = "添加"
    var splitBatch: Bool = true
    var transform: (String) -> String = { $0 }
    var onAdd: (String) -> Void
    var onDelete: (String) -> Void

    private var parsedPending: [String] {
        let parts = splitBatch
            ? Self.splitTerms(draft)
            : [draft.trimmingCharacters(in: .whitespacesAndNewlines)].filter { !$0.isEmpty }
        var seen = Set<String>()
        var out: [String] = []
        for raw in parts {
            let cleaned = transform(raw).trimmingCharacters(in: .whitespacesAndNewlines)
            guard !cleaned.isEmpty else { continue }
            if seen.insert(cleaned.lowercased()).inserted {
                out.append(cleaned)
            }
        }
        return out
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("\(title) (\(items.count))")
                .font(.body)
            HStack(spacing: 6) {
                TextField("", text: $draft, prompt: Text(placeholder))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .multilineTextAlignment(.leading)
                    .frame(maxWidth: .infinity)
                    .accessibilityLabel(title)
                    .onSubmit {
                        commitDraft()
                    }
                Button(addButtonTitle) {
                    commitDraft()
                }
                .fixedSize()
                .disabled(parsedPending.isEmpty)
            }
            if items.isEmpty {
                Text(emptyText)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } else {
                ChipFlowLayout(spacing: 6, lineSpacing: 6) {
                    ForEach(items, id: \.self) { item in
                        HStack(spacing: 4) {
                            Text(item)
                                .font(.caption)
                            Button {
                                onDelete(item)
                            } label: {
                                Image(systemName: "xmark.circle.fill")
                                    .font(.caption2)
                                    .foregroundStyle(tint.opacity(0.78))
                            }
                            .buttonStyle(.plain)
                            .help("移除「\(item)」")
                            .accessibilityLabel("移除 \(item)")
                        }
                        .padding(.horizontal, 8)
                        .padding(.vertical, 3)
                        .background(tint.opacity(0.13))
                        .foregroundStyle(tint)
                        .clipShape(Capsule())
                    }
                }
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private func commitDraft() {
        let terms = parsedPending
        guard !terms.isEmpty else { return }
        let existingLower = Set(items.map { $0.lowercased() })
        for term in terms where !existingLower.contains(term.lowercased()) {
            onAdd(term)
        }
        draft = ""
    }

    static func splitTerms(_ raw: String) -> [String] {
        let normalized = raw
            .replacingOccurrences(of: "，", with: ",")
            .replacingOccurrences(of: "、", with: ",")
            .replacingOccurrences(of: "；", with: ",")
            .replacingOccurrences(of: ";", with: ",")
            .replacingOccurrences(of: "\r", with: ",")
            .replacingOccurrences(of: "\n", with: ",")
        var seen = Set<String>()
        var out: [String] = []
        for part in normalized.split(separator: ",") {
            let trimmed = part.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmed.isEmpty && seen.insert(trimmed.lowercased()).inserted {
                out.append(trimmed)
            }
        }
        return out
    }
}

/// Compact macOS file/directory chooser that stores `$ASSISTANT_HOME/...` when inside assistantHome.
struct FinderPathPickerButton: View {
    enum Mode {
        case directory
        case file
    }

    let title: String
    let mode: Mode
    let assistantHome: URL
    var label: String = "选择…"
    let onSelect: (String) -> Void

    var body: some View {
        Button(label) {
            presentPanel()
        }
    }

    private func presentPanel() {
        let panel = NSOpenPanel()
        panel.title = title
        panel.allowsMultipleSelection = false
        panel.canChooseDirectories = (mode == .directory)
        panel.canChooseFiles = (mode == .file)
        panel.canCreateDirectories = (mode == .directory)
        guard panel.runModal() == .OK, let url = panel.url else { return }
        let chosen = url.path
        guard !chosen.isEmpty, !chosen.contains("\0") else { return }

        let homeCanonical = assistantHome.resolvingSymlinksInPath().path
        let chosenCanonical = url.resolvingSymlinksInPath().path
        if !homeCanonical.isEmpty && chosenCanonical.hasPrefix(homeCanonical + "/") {
            let rel = String(chosenCanonical.dropFirst(homeCanonical.count))
            onSelect("$ASSISTANT_HOME\(rel)")
        } else {
            onSelect(chosen)
        }
    }
}

func formatReadableDuration(_ seconds: Int) -> String {
    if seconds >= 3600 && seconds % 3600 == 0 {
        return "\(seconds / 3600) 小时"
    }
    if seconds >= 3600 {
        let h = seconds / 3600
        let m = (seconds % 3600) / 60
        return m > 0 ? "\(h) 小时 \(m) 分" : "\(h) 小时"
    }
    if seconds >= 60 {
        let m = seconds / 60
        let s = seconds % 60
        return s > 0 ? "\(m) 分 \(s) 秒" : "\(m) 分钟"
    }
    return "\(seconds) 秒"
}

private let snapshotDateFormatter: DateFormatter = {
    let fmt = DateFormatter()
    fmt.locale = Locale(identifier: "zh_CN")
    fmt.dateFormat = "MM-dd HH:mm:ss"
    return fmt
}()

private let snapshotByteFormatter: ByteCountFormatter = {
    let bf = ByteCountFormatter()
    bf.countStyle = .file
    bf.allowedUnits = [.useBytes, .useKB, .useMB]
    return bf
}()

func formatSnapshotLabel(_ snap: ConfigSnapshotInfo) -> String {
    let dateText: String
    if let d = snap.modifiedAt {
        dateText = snapshotDateFormatter.string(from: d)
    } else {
        dateText = snap.filename
    }
    if let sizeBytes = snap.sizeBytes, sizeBytes > 0 {
        return "\(dateText)（\(snapshotByteFormatter.string(fromByteCount: Int64(sizeBytes)))）"
    }
    return dateText
}
