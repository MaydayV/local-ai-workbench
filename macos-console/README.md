# Local AI Workbench — macOS Console & Native Bridges (`macos-console/`)

Native macOS SwiftUI menu-bar console and `WorkbenchBridge` / `workbench-helper` binaries providing:

1. **Read-Only WhatsApp SQLite WAL Bridge** (`WhatsAppReader`): Uses system `/usr/lib/libsqlite3.dylib` with `SQLITE_OPEN_READONLY` (never `immutable=1`, never `sqlite3_deserialize`, never copies database files) and closes descriptors immediately so WAL checkpoints are never blocked.
2. **Apple Vision OCR** (`VisionOCR`): `VNRecognizeTextRequest` (`.accurate`, `["zh-Hans", "en-US"]`, `usesLanguageCorrection = true`) with `2400px` pre-Vision downscaling and `<= 20` pages per PDF (`>= 200 dpi`).
3. **macOS Keychain Storage** (`KeychainStore`): `Security.framework` storage pinned to `service = "local-ai-workbench"` and `account = "llm_api_key"`.
4. **Native Notifications** (`LocalNotifier`): `UNUserNotificationCenter` in bundled `.app` builds with safe unbundled CLI/test fallback.
5. **Minimal 6-Module SwiftUI Console** (`LocalAIWorkbenchApp`): `MenuBarExtra` popover + on-demand management window backed by `$ASSISTANT_HOME`.

---

## 1. Build & Test with SwiftPM

```bash
cd macos-console
swift build
swift test
```

Release binaries:

```bash
swift build -c release --product workbench-helper
swift build -c release --product LocalAIWorkbenchApp
```

---

## 2. Optional Xcode Project (`XcodeGen` + Stable Signing)

Using a stable signing identity avoids losing macOS TCC permissions across rebuilds:

1. Copy `.xcconfig.local.example` to `.xcconfig.local` (gitignored):
   ```bash
   cp .xcconfig.local.example .xcconfig.local
   ```
2. Edit `.xcconfig.local` with your own Apple `DEVELOPMENT_TEAM` and `PRODUCT_BUNDLE_IDENTIFIER` (or keep `Sign to Run Locally` in Xcode for local-only builds).
3. Generate the Xcode project:
   ```bash
   xcodegen generate
   open LocalAIWorkbench.xcodeproj
   ```
4. If you do not have a paid Developer ID certificate, choose **Signing & Capabilities -> Sign to Run Locally** in Xcode. The default `Resources/LocalAIWorkbench.entitlements` is intentionally empty so local ad-hoc builds launch without AMFI SIGKILL; for Developer ID / Apple Development signed releases that share a Keychain access group, set `CODE_SIGN_ENTITLEMENTS = Resources/LocalAIWorkbench.release.entitlements` in `.xcconfig.local`. Note that ad-hoc signatures may require re-granting TCC Full Disk Access after clean rebuilds; a stable Developer ID / Apple Development certificate keeps TCC grants intact.

---

## 3. macOS TCC Full Disk Access Setup (WhatsApp Reader)

WhatsApp stores `ChatStorage.sqlite` inside its protected Group Container:

```text
~/Library/Group Containers/group.net.whatsapp.WhatsApp.shared/ChatStorage.sqlite
```

Because `launchd` child processes do not reliably inherit another app's TCC permissions:

1. Open **System Settings -> Privacy & Security -> Full Disk Access**.
2. Click `+` and grant **Full Disk Access** to the signed `workbench-helper` binary (and `LocalAIWorkbenchApp.app` if running the console directly).
3. Verify without printing message bodies (`--sessions-only` never queries `ZTEXT`):
   ```bash
   .build/debug/workbench-helper whatsapp-read \
     --db "$HOME/Library/Group Containers/group.net.whatsapp.WhatsApp.shared/ChatStorage.sqlite" \
     --after-pk 0 \
     --sessions-only
   ```
   If TCC is missing, `workbench-helper` returns `{"ok":false,"error_code":"tcc_denied",...}`.

---

## 4. Runtime Configuration (`ASSISTANT_HOME`)

Both `workbench-helper` and `LocalAIWorkbenchApp` read `ASSISTANT_HOME` from the environment (defaulting to `$HOME/.local-ai-workbench`) for:
- `monitor_config.json` (atomic `.tmp` + `rename` writes; `global.redact_outbound` is locked `true`)
- `entities.json`
- `health.json` (read-only)
- `assistant.db` (read-only)
- `run/ipc.sock` (`0700` Unix domain socket directory, NDJSON IPC)
- `voice_inbox/` (audio drag-and-drop destination)
