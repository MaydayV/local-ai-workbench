# local-ai-workbench

一个运行在 macOS 本地的个人 AI 工作助理：Pion 原生核心引擎 + 原生 SwiftUI 菜单栏控制台，把分散的沟通、研发、报销与会议语音收拢到本机统一处理。

![封面](./docs/images/cover.jpg)

## 分支与编程语言说明（接力开发必读）

本仓库按核心引擎技术栈**严格分分支维护**，不混入同一开发分支：

- **`main`（默认主分支，及本地 `pion/dev` 开发线）**：**Pion 原生核心引擎技术栈**（当前主力演进主线）；
- **`rust/main`（及历史标签 `v0.1.2`）**：**纯 Rust 核心引擎归档分支**（完整保留原 Rust 实现）。

### 当前分支使用的编程语言与模块分工

| 编程语言 | 代码目录 | 职责与产出 | 工具链要求 |
| :--- | :--- | :--- | :--- |
| **Pion** | `pion/wb_core`、`pion/wb_tasks`、`pion/wb_cli` | 核心引擎 `assistant-core`（Daemon、IPC、调度器、SQLite/FTS5、脱敏、飞书 `lark_cli` / 原生 OpenAPI + `pbbp2` WSS 长连接、7 大任务通道） | `pionc`（Pion toolchain） |
| **C11** | `pion/wb_core/csrc/` | macOS 底层极薄平台垫片（Keychain、FSEvents、`flock`、`O_NOFOLLOW`、`memset_s` 零化、SQLite/Sherpa-ONNX 桥接） | Apple Clang（随 Xcode 提供） |
| **Swift 5.10 / SwiftUI** | `macos-console/` | 原生菜单栏与设置控制台（`LocalAIWorkbenchApp`）、桥接库（`WorkbenchBridge`）与辅助程序（`workbench-helper`：WhatsApp 只读、PDF/Vision OCR、系统通知） | Xcode 16+ / `swift` / `xcodegen` |
| **Python 3 / Bash** | `scripts/` | Excel 报销台账回填（`openpyxl`）、仓库隐私/脱敏静态门禁（`check_hygiene.sh`）与发布脚本 | Python 3 + `openpyxl` |

> **接力开发必跑门禁**：
> ```bash
> (cd pion && pionc check --include-tests --json wb_core && pionc lint --json wb_core && pionc test --release --json wb_core)
> (cd pion && pionc check --include-tests --json wb_tasks && pionc lint --json wb_tasks && pionc test --release --json wb_tasks)
> (cd pion && pionc check --include-tests --json wb_cli && pionc lint --json wb_cli && pionc test --release --json wb_cli)
> (cd macos-console && swift test && swift build -c release)
> bash scripts/check_hygiene.sh
> ```

## 当前状态

**已完成全量 Pion 引擎重构与飞书双传输模式适配**：包含 Pion 3 包工作空间（`pion/wb_core` / `pion/wb_tasks` / `pion/wb_cli` + 薄 C11 macOS 平台垫片）、原生 macOS SwiftUI 菜单栏控制台（`LocalAIWorkbenchApp`）与原生桥接辅助程序（`WorkbenchBridge` / `workbench-helper`，含 `whatsapp-read`、`pdf-text`、`vision-ocr`、`notify`），支持 **7 个独立任务通道**、**飞书 `lark_cli` / 原生直连 `direct_api` 双模式隔离切换**、**离线自动暂停/恢复**、**本地语音转写 + 说话人分离 + 声纹匹配**、以及 **AI 分身规则学习**。

所有任务默认处于只读预览模式（`dry_run: true`），不会在未经确认的情况下对外发消息或提交审批单。

## 核心能力

| 模块 | 任务 ID | 说明 |
| :--- | :--- | :--- |
| **微信采集** | `collect_wechat` | 通过本机只读 MCP 端点采集白名单工作群与派生私聊，强制排除指定标签（如 `family` / `resigned`） |
| **WhatsApp 采集** | `collect_whatsapp` | 通过系统 `libsqlite3` 以 `SQLITE_OPEN_READONLY` 原地只读 `ChatStorage.sqlite`，严格仅监控白名单群组（`@g.us`） |
| **飞书采集** | `collect_feishu` | 支持 `lark_cli` 与原生直连 `direct_api`（Keychain 单所有权 OAuth Device Flow + OpenAPI + 纯 Pion `pbbp2` WebSocket 长连接）严格隔离双模式，采集会话/邮件/日历/待办并接收交互卡片与私聊指令 |
| **研发与 Git** | `collect_dev` | 聚合 GitHub 通知/仓库动态（`gh`）与本地 Git 目录状态（`local_git_roots`） |
| **发票报销** | `pipeline_invoice` | 监控指定发票群新增件、解压与 Apple Vision OCR 提取、按买方抬头/税号校验、写入 Excel 台账并在飞书卡片确认后提交报销审批 |
| **语音与纪要** | `pipeline_voice` | 优先拉取飞书妙记，配合本地 SenseVoice / `whisper.cpp` 转写、pyannote 分段、CAM++ 声纹匹配与热词纠偏；控制台支持 ScreenCaptureKit 双声道会议录音 |
| **日报与健康检查** | `job_digest_and_health` | 结合历史上下文与本地 FTS5 索引生成晨报/周报/月报、追踪承诺与复发问题、监控配额与组件健康 |

![整体流程](./docs/images/how-it-works.png)

### 其他亮点

- **原生 macOS 控制台**：提供菜单栏快捷弹窗与按需管理窗口（总览、事项、承诺、分身、白名单字典、渠道设置、引擎健康、执行日志）。
- **离线自动暂停与恢复**：`daemon` 实时检测网络接口与连通性，断网期间自动暂停巡检、摘要与事件长连接并记录 `offline_since`，恢复联网后自动续跑。
- **AI 分身与风格学习**：根据你在不同对象分桶（`audience_overrides`）中的真实回复习惯沉淀候选规则，经确认后供回复草稿复用。
- **省额度与不伤硬盘**：去重、脱敏、解包、OCR、写表格全部由本地脚本完成；读取本地数据库前先校验文件变更，避免定时整库复制。

## 隐私与安全不变量

- **`<untrusted_data>` 隔离**：所有外部聊天、邮件、Issue/PR、OCR 文本与语音转写均包裹在 `<untrusted_data>` 标签内送给大模型，分析阶段零写工具权限。
- **出站强制本地脱敏**：`global.redact_outbound` 在配置校验层强制锁死为 `true`（fail-closed），在入库及调用云端模型前于本地将敏感信息替换为 `[PHONE_N]`、`[TAX_ID_N]`、`[BANK_ACCT_N]`、`[OTP_N]`、`[ID_CARD_N]`、`[ADDR_N]`、`[SECRET_N]`。
- **默认 `dry_run` 预览保护**：新建或示例配置中的任务默认 `dry_run: true`，需在单样本验证通过后手动逐渠道解锁实盘。
- **白名单 fail-closed**：WhatsApp 严格拒绝空名单与非 `@g.us` 会话；微信与飞书仅读取显式登记的工作会话与邮件范围。
- **代码与个人数据分离**：仓库仅包含通用代码与脱敏示例；个人配置、密钥、数据库、模型与日志全部位于 `$ASSISTANT_HOME`（默认 `~/.local-ai-workbench`）。

更多安全边界与漏洞报告方式见 [SECURITY.md](./SECURITY.md)。

## 5 分钟快速开始

> 想让 Claude Code / Codex / Antigravity 等 AI 编程助手自动带你完成环境检查、编译、配置与冒烟测试？直接把本仓库的 [`skills/local-ai-workbench-setup/SKILL.md`](./skills/local-ai-workbench-setup/SKILL.md) 交给它执行。

### 1. 构建核心引擎与 macOS 控制台

```bash
# 环境要求：macOS 14+ (Apple Silicon)、Pion toolchain (pionc)、Xcode 16+ / xcodegen、ffmpeg、python3
(cd pion && mkdir -p target/release && pionc build --release wb_cli -o target/release/assistant-core)

cd macos-console
swift build -c release --product workbench-helper
swift build -c release --product LocalAIWorkbenchApp
# 或使用 xcodegen 生成 Xcode 工程并构建 .app（详见 docs/SETUP_GUIDE.md）
```

### 2. 初始化运行时目录 `$ASSISTANT_HOME`

```bash
export ASSISTANT_HOME="$HOME/.local-ai-workbench"
./pion/target/release/assistant-core init --demo
```

`init --demo` 会创建目录骨架（含 `0700` 权限的 `locks/`、`run/`）、初始化 `assistant.db` 与 `health.json`，并写入可直接修改的脱敏示例 `monitor_config.json` 和 `entities.json`。

### 3. 配置模型与冒烟测试（保持 `dry_run: true`）

```bash
# 1) 将 LLM API Key 存入 macOS Keychain（service: local-ai-workbench, account: llm_api_key）
security add-generic-password -U -s "local-ai-workbench" -a "llm_api_key" -w

# 2) 编辑 $ASSISTANT_HOME/monitor_config.json 填入你的 llm.base_url 和 default_model
# 3) 执行连通性、脱敏与健康自检
./pion/target/release/assistant-core llm-test --json
./pion/target/release/assistant-core redact-test --text "联系手机 13800138000，验证码 123456" --json
./pion/target/release/assistant-core --dry-run watchdog --json
./pion/target/release/assistant-core --dry-run tick
```

完成冒烟验证后，再参照 [docs/SETUP_GUIDE.md](./docs/SETUP_GUIDE.md) 安装 `launchd` 服务、签署 `.app` 并授予系统权限，以及参照 [docs/CHANNELS_SETUP.md](./docs/CHANNELS_SETUP.md) 按需开启各渠道。

## 文档索引

| 文档 | 内容 |
| :--- | :--- |
| [docs/SETUP_GUIDE.md](./docs/SETUP_GUIDE.md) | 从零编译、签名（ad-hoc vs Developer ID）、`$ASSISTANT_HOME` 初始化、权限、`launchd` 与排障 FAQ |
| [docs/CHANNELS_SETUP.md](./docs/CHANNELS_SETUP.md) | 飞书、微信、WhatsApp、LLM、发票报销与 Excel 台账、研发与 Git 全渠道配置指南 |
| [docs/VOICE_MODELS_SETUP.md](./docs/VOICE_MODELS_SETUP.md) | sherpa-onnx、SenseVoice、pyannote、CAM++、whisper.cpp 模型下载、SHA-256 校验与权限说明 |
| [skills/local-ai-workbench-setup/SKILL.md](./skills/local-ai-workbench-setup/SKILL.md) | 标准 Agent Skill：引导 AI 助手分步完成安全部署、校验与按渠道解锁 |
| [SECURITY.md](./SECURITY.md) | 支持版本、漏洞报告流程、威胁模型与内置纵深防御 |
| [CONTRIBUTING.md](./CONTRIBUTING.md) | 开发流程、必跑检查命令、脱敏与中立性规范 |
| [CHANGELOG.md](./CHANGELOG.md) | `v0.1.0` 版本变更记录 |

## 目录结构

```text
local-ai-workbench/
├── pion/
│   ├── wb_core/                  # 基础库（C11 macOS 垫片、配置校验、Keychain、脱敏、SSRF 防护、SQLite/FTS5、通知）
│   ├── wb_tasks/                 # 7 大任务模块（渠道采集、发票流水线、语音与声纹、摘要、AI 分身）
│   └── wb_cli/                   # assistant-core 入口（daemon、IPC、FSEvents、tick、watchdog、eval、检索与维护）
├── macos-console/                # SwiftUI 菜单栏控制台、WorkbenchBridge 与 workbench-helper
├── scripts/                      # hygiene 静态扫描脚本、openpyxl 报销台账追加脚本
├── examples/                     # 脱敏示例配置、实体词典与 18 条评测集样本
├── templates/                    # launchd plist 模板与飞书 Card 2.0 交互卡片模板
├── skills/                       # AI 助手自动部署 Skill（local-ai-workbench-setup）
├── docs/                         # 安装、渠道、语音模型文档与配图
└── .github/workflows/            # CI 自动检查（hygiene、Pion、Swift 联调）
```

## 开源协议

[MIT License](./LICENSE)
