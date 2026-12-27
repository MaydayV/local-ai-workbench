---
name: local-ai-workbench-setup
description: Guide an AI coding agent (Claude Code, Codex, Antigravity) through deterministic, privacy-safe local installation, configuration, signing, launchd setup, and dry-run verification of local-ai-workbench on macOS.
---

# local-ai-workbench 自动部署与校验 Skill

本 Skill 用于引导 AI 助手在用户的 macOS 本机安全、分步地部署 `local-ai-workbench`。**严格按阶段顺序执行，每涉及密钥、外部写操作、系统权限或 `dry_run: false` 解锁时，必须先向用户确认。**

## 硬性安全护栏（不可突破）

1. **禁止硬编码与提交敏感信息**：API Key 必须由用户本人交互式存入 macOS Keychain（`service="local-ai-workbench"`，`account="llm_api_key"`）；不得把真实密钥、个人群名/ID、税号、手机号、邮箱、公司名或本机用户主目录绝对路径写入 Git 仓库文件。
2. **默认 `dry_run: true`**：初始化与冒烟测试期间所有任务必须保持 `dry_run: true`，`global.redact_outbound` 必须保持 `true`。
3. **写操作先确认**：未经用户当次明确确认，严禁：
   - 修改 `~/Library/LaunchAgents/` 或执行 `launchctl bootstrap`
   - 将任一任务从 `dry_run: true` 切为 `false`
   - 发送外部消息、创建飞书报销审批单（`approval instances create`）
   - 执行 `git push` 或修改远程仓库
4. **微信只读红线**：严禁修改微信内存、使用界面自动化点击微信客户端，或将未登记私人会话加入白名单。
5. **WhatsApp 仅群组红线**：`whitelist_jids` 仅允许 `@g.us` 群组 JID，禁止填入个人号码会话。
6. **签名安全**：无付费开发者团队证书时，仅使用 `macos-console/Resources/LocalAIWorkbench.entitlements`，严禁在 ad-hoc 签名中添加 `keychain-access-groups`。

---

## 执行步骤

### Step 1：环境预检（Preflight）

运行只读检查并向用户汇报缺失项：

```bash
sw_vers
uname -m
command -v pionc swift xcodebuild xcodegen python3 ffmpeg || true
command -v lark-cli gh whisper-cli || true
python3 -c "import openpyxl; print('openpyxl ok')" 2>/dev/null || echo "openpyxl missing"
```

- 确认 macOS `>= 14.0`（推荐 `arm64`）。
- 若缺少 `xcodegen`、`ffmpeg` 等必需工具，告知用户安装命令（`brew install xcodegen ffmpeg`），经确认后再执行或由用户安装。
- `lark-cli`、`gh`、`whisper-cli` 与 `openpyxl` 仅在启用对应渠道时需要。

### Step 2：克隆与编译

在仓库根目录依次编译 Pion 核心与 macOS 控制台：

```bash
# 1. 先编 Pion（Xcode post-compile 脚本严格要求 pion/target/release/assistant-core 存在）
mkdir -p pion/target/release
(cd pion && pionc build --release wb_cli -o target/release/assistant-core)
./pion/target/release/assistant-core --version

# 2. 编译并验证 Swift 桥接与控制台
cd macos-console
swift build -c release --product workbench-helper
swift test
xcodegen generate
xcodebuild -project LocalAIWorkbench.xcodeproj \
  -scheme LocalAIWorkbenchApp \
  -configuration Release \
  -derivedDataPath build \
  CODE_SIGN_IDENTITY="-" \
  CODE_SIGNING_ALLOWED=YES \
  build
cd ..
```

若用户拥有 Developer ID / Apple Development 证书，改按 `docs/SETUP_GUIDE.md` 第 3.2 节创建 gitignored 的 `macos-console/.xcconfig.local` 并执行由内到外签名。

### Step 3：初始化 `$ASSISTANT_HOME`

向用户确认数据目录路径（默认 `$HOME/.local-ai-workbench`），执行：

```bash
export ASSISTANT_HOME="${ASSISTANT_HOME:-$HOME/.local-ai-workbench}"
./pion/target/release/assistant-core --home "$ASSISTANT_HOME" init --demo
```

确认生成了 `assistant.db`、`health.json`、`monitor_config.json`、`entities.json`，且 `locks/` 与 `run/` 权限为 `0700`。

### Step 4：交互式配置（LLM + Keychain + 渠道白名单）

逐项向用户采集信息（一次只问必需项，未启用的渠道保持 `enabled: false`）：

1. **LLM 端点与模型**：更新 `$ASSISTANT_HOME/monitor_config.json` 的 `llm.base_url`、`llm.default_model`、`llm.task_models`、`daily_call_cap` / `monthly_call_cap`。
2. **LLM API Key**：提示用户**在自己的终端**执行（不要让用户把密钥粘贴到对话中）：
   ```bash
   security add-generic-password -U -s "local-ai-workbench" -a "llm_api_key" -w
   ```
3. **按需启用渠道白名单**（参考 `docs/CHANNELS_SETUP.md`）：
   - 飞书：`bot_app_id`、`user_open_id`、`monitored_chat_ids`、`external_chat_ids`；提示 `approval.instance.status_changed_v4` 为可选订阅，后台会自动轮询审批状态。
   - 微信：`mcp_url`、工作群 `wave1_chat_ids`/`wave2_chat_ids`、派生 `whitelist_dm_ids` 与 `excluded_tags`。
   - WhatsApp：确认仅填 `@g.us` 群组 JID 到 `whitelist_jids`。
   - 研发与 Git：`github_orgs` / `github_users` / `local_git_roots`（确认 `gh auth status` 已登录）。
   - 发票报销：`chat_id`、`root_dir`、`ledger_filename`、`expected_buyer_name`、`expected_buyer_tax_id`、`approval_code`、`widgets`。
4. **校验硬规则**：确认修改后 `global.redact_outbound == true`，且所有任务仍为 `dry_run: true`。

### Step 5（可选）：本地语音模型下载与 SHA-256 校验

仅当用户希望启用本地语音转写或声纹匹配时执行。严格按照 `docs/VOICE_MODELS_SETUP.md` 下载到 `$ASSISTANT_HOME/sherpa-onnx/` 和 `$ASSISTANT_HOME/models/`，**每个压缩包或 ONNX 文件必须运行 `shasum -a 256 -c -` 校验通过**；若下载 `ggml-medium.bin`，提醒用户前往 Hugging Face 官方发布页核对校验值。

### Step 6：安装与系统权限引导

引导用户：
1. 将 `macos-console/build/Build/Products/Release/LocalAIWorkbenchApp.app` 复制到 `/Applications/`（或用户指定路径）。
2. 在 **系统设置 -> 隐私与安全性** 中按需勾选：
   - **麦克风**（本地语音录制）
   - **录屏与系统音频录音**（ScreenCaptureKit 双声道会议录音）
   - **完全磁盘访问权限**（仅启用 WhatsApp 时，添加实际签名的 `workbench-helper`）
3. 若启用 WhatsApp，运行 `--sessions-only` 验证（不读取正文）：
   ```bash
   /Applications/LocalAIWorkbenchApp.app/Contents/MacOS/workbench-helper whatsapp-read \
     --db "$HOME/Library/Group Containers/group.net.whatsapp.WhatsApp.shared/ChatStorage.sqlite" \
     --after-pk 0 \
     --sessions-only
   ```

### Step 7：`launchd` 后台服务（确认后安装）

先输出到临时目录供用户审阅，**不要**未经确认直接写入 `~/Library/LaunchAgents/`：

```bash
BIN="/Applications/LocalAIWorkbenchApp.app/Contents/MacOS/assistant-core"
PREFIX="com.example.local-ai-workbench"
"$BIN" --home "$ASSISTANT_HOME" launchd-templates \
  --out /tmp/wb-launchd \
  --bin "$BIN" \
  --label-prefix "$PREFIX"
```

用户确认后，再复制 `*.plist` 到 `~/Library/LaunchAgents/` 并执行 `launchctl bootstrap`。

### Step 8：`dry_run: true` 冒烟测试

```bash
BIN="/Applications/LocalAIWorkbenchApp.app/Contents/MacOS/assistant-core"
"$BIN" --home "$ASSISTANT_HOME" llm-test --json
"$BIN" --home "$ASSISTANT_HOME" redact-test --text "测试手机 13800138000，验证码 123456" --json
"$BIN" --home "$ASSISTANT_HOME" --dry-run watchdog --json
"$BIN" --home "$ASSISTANT_HOME" --dry-run tick
"$BIN" --home "$ASSISTANT_HOME" runs --limit 10 --json
```

向用户汇总每项自检结果（脱敏展示，不打印密钥或原文消息）。

### Step 9：逐渠道引导解锁实盘

仅在对应渠道 `dry_run: true` 验证通过且获得用户**显式逐项确认**后，再建议用户将单个 `tasks.<task_id>.dry_run` 改为 `false`（推荐顺序：`collect_dev` -> `collect_feishu` -> `job_digest_and_health` -> `collect_wechat` / `collect_whatsapp` -> `pipeline_voice` -> `pipeline_invoice`）。对于 `pipeline_invoice`，务必先用 1 张测试样票核对 OCR、归档与 Excel 写入后再解锁。
