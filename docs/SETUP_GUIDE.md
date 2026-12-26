# 从零编译、签名与部署指南（SETUP_GUIDE）

本文介绍如何在 macOS（Apple Silicon）本机从零构建 `assistant-core` 与 `LocalAIWorkbenchApp.app`，完成签名、权限授权、`$ASSISTANT_HOME` 初始化、`launchd` 后台部署与常见排障。

---

## 1. 环境要求

### 必需依赖
- **操作系统**：macOS 14.0（Sonoma）及以上，推荐 Apple Silicon（`arm64`）
- **Pion 工具链**：`pionc`（`https://github.com/AFK-surf/pion` 安装至 `~/.pion/bin/pionc`）
- **Xcode**：Xcode 16+ 及 Command Line Tools（用于 Swift 5.10 / ScreenCaptureKit / Vision OCR）
- **XcodeGen**：`brew install xcodegen`（用于生成 `.xcodeproj` 并打包 `.app`）
- **Python 3**：用于报销台账写入脚本 `scripts/excel_append.py`；启用发票台账时需安装 `openpyxl`：
  ```bash
  python3 -m pip install openpyxl
  ```
- **ffmpeg**：`brew install ffmpeg`（用于音频切分与格式转换）

### 可选依赖（按启用渠道安装）
- **`lark-cli`**：飞书采集、邮件、妙记、审批与长连接事件监听
- **`gh`**：GitHub CLI（研发动态监控）
- **`whisper-cpp`**：`brew install whisper-cpp`（语音转写备用引擎 `whisper_cpp`）
- **sherpa-onnx 与本地语音模型**：见 [VOICE_MODELS_SETUP.md](./VOICE_MODELS_SETUP.md)

---

## 2. 编译 `assistant-core` 与 `LocalAIWorkbenchApp.app`

### 2.1 编译 Pion 核心 CLI（Release）

在仓库根目录执行：

```bash
mkdir -p pion/target/release
(cd pion && pionc build --release wb_cli -o target/release/assistant-core)
ls -lh pion/target/release/assistant-core
./pion/target/release/assistant-core --version
```

> 说明：`LocalAIWorkbenchApp` 的 Xcode post-compile 脚本强制检查并嵌入 `pion/target/release/assistant-core` 到 `.app/Contents/MacOS/assistant-core`（若二进制缺失将直接构建失败），因此必须**先编 Pion，再编 Xcode**。

### 2.2 方式 A：使用 SwiftPM 快速验证（开发/测试）

```bash
cd macos-console
swift build -c release --product workbench-helper
swift build -c release --product LocalAIWorkbenchApp
swift test
```

### 2.3 方式 B：使用 XcodeGen 构建完整 `.app`（推荐日常使用）

```bash
cd macos-console
xcodegen generate

# Release 构建（默认使用 LocalAIWorkbench.entitlements，支持本地 ad-hoc 签名）
xcodebuild -project LocalAIWorkbench.xcodeproj \
  -scheme LocalAIWorkbenchApp \
  -configuration Release \
  -derivedDataPath build \
  CODE_SIGN_IDENTITY="-" \
  CODE_SIGNING_ALLOWED=YES \
  build
```

产物位于：

```text
macos-console/build/Build/Products/Release/LocalAIWorkbenchApp.app
```

可将其复制到 `/Applications/` 或个人应用目录：

```bash
cp -R macos-console/build/Build/Products/Release/LocalAIWorkbenchApp.app /Applications/
```

---

## 3. 签名指南（本地 Ad-hoc vs Developer ID）

### 3.1 本地 Ad-hoc 签名（无付费开发者证书）

仓库默认的 `macos-console/Resources/LocalAIWorkbench.entitlements` **仅包含** `com.apple.security.device.audio-input`，刻意不包含受限权限：

> **重要警告**：在没有有效 `DEVELOPMENT_TEAM` 和 Provisioning Profile 的情况下，**绝对不要**在 entitlements 中加入 `keychain-access-groups`！否则 macOS 的 AMFI（Apple Mobile File Integrity）会在启动时直接 `SIGKILL` 终止进程。

ad-hoc 签名每次重新干净构建后，macOS 可能会重置 TCC 权限（如「完全磁盘访问权限」「屏幕与系统音频录制」），需要重新勾选一次。

### 3.2 Developer ID / Apple Development 签名（推荐长期运行）

稳定的团队签名身份可以在升级构建后保留 TCC 授权，并安全启用共享 Keychain 访问组。

1. 在 `macos-console/` 下创建被 Git 忽略的 `.xcconfig.local`：
   ```xcconfig
   DEVELOPMENT_TEAM = <YOUR_TEAM_ID>
   PRODUCT_BUNDLE_IDENTIFIER = com.example.local-ai-workbench
   HELPER_BUNDLE_IDENTIFIER = com.example.local-ai-workbench.helper
   CODE_SIGN_ENTITLEMENTS = Resources/LocalAIWorkbench.release.entitlements
   ```
   > 提示：`LocalAIWorkbench.release.entitlements` 额外声明了 `$(AppIdentifierPrefix)com.local-ai-workbench.shared`。若使用 Keychain Access Group，请确保运行时环境变量 `WORKBENCH_KEYCHAIN_GROUP` 与之匹配。
2. 执行 `xcodegen generate` 重新生成工程。
3. 如需手动以 Developer ID + Hardened Runtime 签名打包好的 `.app`，**必须严格遵循由内到外（inside-out）顺序**：
   ```bash
   IDENTITY="Developer ID Application: <YOUR_NAME> (<YOUR_TEAM_ID>)"
   APP="/Applications/LocalAIWorkbenchApp.app"
   ENT="macos-console/Resources/LocalAIWorkbench.release.entitlements"

   # 1. 内嵌 Framework
   codesign --force --options runtime --timestamp --sign "$IDENTITY" \
     "$APP/Contents/Frameworks/WorkbenchBridge.framework"

   # 2. 内嵌 Helper 可执行文件
   codesign --force --options runtime --timestamp --entitlements "$ENT" --sign "$IDENTITY" \
     "$APP/Contents/MacOS/workbench-helper"

   # 3. 内嵌 Pion 核心 CLI
   codesign --force --options runtime --timestamp --sign "$IDENTITY" \
     "$APP/Contents/MacOS/assistant-core"

   # 4. 外层 App Bundle
   codesign --force --options runtime --timestamp --entitlements "$ENT" --sign "$IDENTITY" \
     "$APP"

   # 5. 校验完整性
   codesign --verify --deep --strict --verbose=2 "$APP"
   ```

---

## 4. 初始化 `$ASSISTANT_HOME` 与 Keychain

### 4.1 创建运行时数据目录

默认路径为 `~/.local-ai-workbench`，也可通过 `ASSISTANT_HOME` 或 `--home` 指定：

```bash
export ASSISTANT_HOME="$HOME/.local-ai-workbench"
/Applications/LocalAIWorkbenchApp.app/Contents/MacOS/assistant-core init --demo
```

`init` 会创建以下目录结构并设置关键目录权限：
- `daily/`、`weekly/`、`monthly/`：生成的晨报/周报/月报
- `backups/`、`config_snapshots/`：数据库备份与配置快照（最多保留 10 份，`0700`）
- `voice_inbox/archive/`、`voice_text/`：语音投递箱与转写文本
- `logs/`：后台进程标准输出/错误日志
- `locks/`（`0700`）：跨进程文件锁
- `run/`（`0700`）：Unix Domain Socket `ipc.sock`
- `assistant.db`：SQLite + FTS5 本地数据库
- `health.json`：运行健康状态快照

若不使用 `--demo`，也可手动从示例文件拷贝：

```bash
cp examples/monitor_config.example.json "$ASSISTANT_HOME/monitor_config.json"
cp examples/entities.example.json "$ASSISTANT_HOME/entities.json"
chmod 600 "$ASSISTANT_HOME/monitor_config.json"
```

编辑 `$ASSISTANT_HOME/monitor_config.json` 时请确保 `global.redact_outbound` 保持为 `true`（配置校验强制要求），并保留各任务 `dry_run: true` 直到冒烟验证完毕。

### 4.2 将大模型 API Key 存入 macOS Keychain

`assistant-core` 与控制台固定读取 Keychain 条目：
- `service`：`local-ai-workbench`
- `account`：`llm_api_key`

```bash
# 交互式输入密钥（-w 不带参数避免命令历史泄露）
security add-generic-password -U -s "local-ai-workbench" -a "llm_api_key" -w
```

> 也可在测试环境临时通过环境变量 `LLM_API_KEY` 传入；长期运行建议仅使用 macOS Keychain，严禁写入 JSON 配置或 Git 仓库。

---

## 5. macOS 系统权限配置

打开 **系统设置 -> 隐私与安全性**，按需授予以下权限：

1. **麦克风**（`LocalAIWorkbenchApp`）
   - 用于控制台本地实时录制会议或口述语音，音频仅保存在本机。
2. **录屏与系统音频录音（Screen & System Audio Recording）**（`LocalAIWorkbenchApp`）
   - 用于通过 ScreenCaptureKit 采集会议系统音频（不录屏），实现免虚拟声卡的双声道会议录音。
3. **完全磁盘访问权限（Full Disk Access）**（`workbench-helper`，以及直接操作控制台时的 `LocalAIWorkbenchApp.app`）
   - 仅启用 **WhatsApp** 渠道时需要。因为 `launchd` 子进程不保证继承父进程权限，请将最终签名的 `workbench-helper` 路径加入列表。
   - 验证（`--sessions-only` 不会读取消息正文）：
     ```bash
     /Applications/LocalAIWorkbenchApp.app/Contents/MacOS/workbench-helper whatsapp-read \
       --db "$HOME/Library/Group Containers/group.net.whatsapp.WhatsApp.shared/ChatStorage.sqlite" \
       --after-pk 0 \
       --sessions-only
     ```

---

## 6. 安装 `launchd` 后台服务

`templates/launchd/` 提供了 3 个后台任务的参考模板，由 CLI 安全生成（**不会**自动修改 `~/Library/LaunchAgents/` 或调用 `launchctl`）：

| 任务 | 子命令 | 调度策略 | 作用 |
| :--- | :--- | :--- | :--- |
| `<prefix>.daemon` | `daemon` | `KeepAlive`（异常退出重启） | 维护 IPC Unix Socket（`run/ipc.sock`）、飞书长连接事件、离线检测 |
| `<prefix>.scheduler` | `tick` | 每 900 秒 | 按各任务 `interval_sec` 触发到期采集、流水线与摘要 |
| `<prefix>.watchdog` | `watchdog` | 每 3600 秒 | 检查 daemon 存活、DB 完整性、磁盘剩余空间与告警状态 |

生成并加载示例：

```bash
export ASSISTANT_HOME="$HOME/.local-ai-workbench"
BIN="/Applications/LocalAIWorkbenchApp.app/Contents/MacOS/assistant-core"
PREFIX="com.example.local-ai-workbench"

mkdir -p /tmp/wb-launchd
"$BIN" --home "$ASSISTANT_HOME" launchd-templates \
  --out /tmp/wb-launchd \
  --bin "$BIN" \
  --label-prefix "$PREFIX"

# 审阅生成内容无误后复制到 LaunchAgents 并加载
cp /tmp/wb-launchd/*.plist "$HOME/Library/LaunchAgents/"
for f in daemon scheduler watchdog; do
  launchctl bootout "gui/$(id -u)" "$HOME/Library/LaunchAgents/${PREFIX}.${f}.plist" 2>/dev/null || true
  launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/${PREFIX}.${f}.plist"
done
```

### 离线自动暂停与恢复行为

`daemon` 会周期性检查活跃非回环网络接口及外部连通性（`has_active_external_interface` / `is_network_online`）：
- **断网/合盖离线时**：自动将健康状态标记为 `network_online = false` 并记录 `offline_since`，暂停巡检、摘要调用与 `lark-cli event consume` 长连接，避免无效报错和消耗重试配额。
- **联网恢复时**：自动清空 `offline_since`，恢复巡检并重新拉起事件监听。

---

## 7. 验证与冒烟测试

```bash
BIN="/Applications/LocalAIWorkbenchApp.app/Contents/MacOS/assistant-core"

# 1. 验证 LLM 连通性（与配置同源时才会携带 Keychain API Key）
"$BIN" --home "$ASSISTANT_HOME" llm-test --json

# 2. 验证本地脱敏
"$BIN" --home "$ASSISTANT_HOME" redact-test --text "手机号 13800138000，验证码 654321" --json

# 3. 检查守护进程与数据库完整性
"$BIN" --home "$ASSISTANT_HOME" --dry-run watchdog --json

# 4. 手动跑一轮 dry-run 调度
"$BIN" --home "$ASSISTANT_HOME" --dry-run tick

# 5. 查看最近任务执行记录
"$BIN" --home "$ASSISTANT_HOME" runs --limit 10 --json

# 6. 运行评测集（含紧急度判断、Prompt Injection 与脱敏边界 18 条样本）
"$BIN" --home "$ASSISTANT_HOME" eval --fixtures examples/eval
```

---

## 8. 常见问题排障 FAQ

- **App 启动瞬间退出（`SIGKILL` / `Code Signature Invalid`）**：检查是否误用了含 `keychain-access-groups` 的 entitlements 进行 ad-hoc 签名。本地构建请使用 `Resources/LocalAIWorkbench.entitlements`。
- **`whatsapp-read` 返回 `error_code: "tcc_denied"`**：前往系统设置「完全磁盘访问权限」确认勾选的是**当前实际运行的** `workbench-helper` 二进制路径（重新构建或更换路径后需重新授权）。
- **`llm-test` 提示 SSRF 或 HTTP 被拦截**：默认仅允许 `https://` 公网域名/IP，禁止明文 `http://`、回环地址与内网 IP。若本地测试 Ollama / 代理网关，请在测试命令显式添加 `--allow-insecure-local-test` 或在配置中按需设置（见 [CHANNELS_SETUP.md](./CHANNELS_SETUP.md)）。
- **`launchd` 任务找不到 `lark-cli` / `gh` / `ffmpeg`**：模板中的 `PATH` 默认为 `/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin`。若工具安装在其他路径，请在 `channels.integrations.*` 中填绝对路径。
- **日志在哪里查看？**：`$ASSISTANT_HOME/logs/daemon.stderr.log`、`scheduler.stderr.log`、`watchdog.stderr.log`；或直接在控制台「执行日志」页面查看。
