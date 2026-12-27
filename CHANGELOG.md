# Changelog

All notable changes to `local-ai-workbench` will be documented in this file.

## [0.2.1-pion] - 2026-12-27

周报与月报飞书卡片全面升级为 Card 2.0 结构化仪表盘排版，补齐按渠道精准查询、本人归属与已闭环统计、分身规则周合成顺序与证据计数，并完成两轮异构红队安全加固。

### Added

- **周报 / 月报 Card 2.0 结构化卡片**：飞书推送升级为顶部 4 列 KPI 指标栏（`column_set`：我的待办 / 本周或本月闭环 / 逾期承诺 / 分身采纳率）、置顶核心结论与优先行动、两张顶层原生 `table` 表格（逾期承诺与临期关键项、高频复发问题 Top 5）及默认收起的 `collapsible_panel` 折叠明细面板；收紧摘要 Prompt 避免重复复述统计数字与截断。
- **周报事项概览与已闭环统计**：新增 `list_done_items_since` 与 `jdh_item_is_potentially_mine`（与 macOS 控制台 `isPotentiallyMine(selfAliases:)` 1:1 对齐），周报与月报解除 `LIMIT 100` 截断并拆分展示「我的待处理 / 团队跟进 / 本周或本月已闭环」。
- **按渠道时间窗精准查询（`list_events_by_channel_since`）**：周报与月报直查 `feishu_task` 与 `local_git`，不再被全渠道混合 `LIMIT 500` 截断。

### Fixed

- **周报首次群聊基线与分身周合成闭环**：首次运行无 `weekly_seen_chats` 基线时输出基线建档提示，不再把全部存量群误报为新增；每周复盘改为先执行分身规则合成（带 `persona_weekly_synth_week` 幂等键）再写周报；合成规则支持按实际支撑样本数解析并硬封顶 `evidence_count`、提示已有 `[candidate]` 便于跨周累加证据触发确认卡。
- **异构红队安全与边界加固**：全路径改为先脱敏再截断（含手工修复说明入库脱敏与模型 24 KB 输入裁剪）；周报群聊基线、分身时间线重读与聚合查询严格隔离 G5 发票群（精确边界匹配不误排前缀相似群）；动态 Markdown 转义 `< > [ ] ~ \` *` 且按完整行预算裁剪；非标准截止日严格校验 ASCII `YYYY-MM-DD` 避免切出非法 UTF-8；飞书明确拒收保留本期槽位且不降级覆盖已有成功报告（超时不确定仍 fail closed）；无草稿评价时采纳率显示 `--`；聚焦表按逾期、优先级与统一日期时间轴排序。

## [0.2.0-pion] - 2026-12-26

核心引擎全面切换至原生 Pion 架构（与 `main`/`dev` 纯 Rust 技术栈分分支独立演进），补齐飞书双传输模式、AI 模型配置全闭环、动态日历日期归一化与全链路安全加固。

### Added

- **Pion 原生核心引擎（`pion/`）**：完整重构 `wb_core`、`wb_tasks`、`wb_cli`（含 SQLite/FTS5、SSRF/DNS-pinning 安全传输、三态通知与配额账本、全通道采集、发票审批、本地/云端语音纪要、定时调度与 IPC/FSEvents 守护进程），编译产出单一约 2.8 MB 原生 `assistant-core` 二进制；单测新增 `WORKBENCH_DISABLE_KEYCHAIN=1` 隔离，零真实钥匙串弹窗。
- **飞书双传输模式（`lark_cli` / `direct_api`）**：支持在设置页一键切换经典 CLI 模式与零外部常驻进程的原生 OpenAPI + Protobuf WebSocket 长连接模式（独立系统钥匙串凭据、Device Flow OAuth 授权与三态刷新）。
- **模型配置全习惯闭环**：将 `API Key` 与连通性测试提至首屏「模型连接」卡片；支持通过安全标准输入（`llm-test --api-key-stdin`）携带未保存或跨源密钥探测并一键拉取 `GET /models` 下拉选填；`KeychainStore` 按规范化 `origin`（`scheme://host[:port]`）分槽记忆密钥并与后端激活槽同步；进阶调优项折叠收口。
- **动态日历对照表与确定性日期归一化（`calendar_due.pion`）**：在 Triage 与语音纪要 System Prompt 按天注入 2 行本周/下周日历对照表（不破坏 KV Prefix Cache），并在落库及 P0 卡片渲染前对“今天/明天/下周X/N个工作日内/下个月N号”等相对时间执行纯代码 `YYYY-MM-DD` 归一化（支持跨年、闰年与 UTC→本地时区折算）。
- **AI 分身被动采样升级与样本管理**：10 分钟会话级聚合与跨轮就地更新、过滤系统通知与无结论短追问碎句、加强外部客户/供应商归类启发式，并在控制台支持一键剔除误采样本（`persona-episode-delete`）。

### Fixed

- **总览本人归属过滤**：修复控制台「总览」页紧急待办 KPI 与紧急聚焦列表混入他人事项的问题，统一通过 `ItemRecord.myOpenItems` 过滤。
- **WhatsApp TCC 健康状态防护**：`collect_whatsapp` 真实 SQLite 读取成功时自动恢复 `tcc_whatsapp_ok`，红灯时绕过 metadata-only `unchanged` 缓存，`fail`/`partial` 显式权限拒绝均打红；区分受管子进程与外部无权限 CLI，避免外部探测误覆盖存活守护进程状态。
- **跨模型红蓝对抗安全加固**：修复配置保存/回滚与 Keychain 激活槽同步顺序、草稿按 origin 绑定防跨源复用、模型 ID 回显探测密钥过滤、DP Keychain 访问组透传及非阻塞单行 stdin 协议校验。

## [0.1.2] - 2026-12-25

稳定性修复、待办归属与自动闭环严谨度提升、提示词与界面展示优化。

### Changed

- **研判提示词与同群去重优化**：在 `TRIAGE_SYSTEM_PROMPT` 中约束标题格式为 `对象+问题/动作`（10–22 字）、同批同一事件合并为单条待办、原样复制 `source_ref` 并跳过纯发文件通知；新增容器级 `source_refs_same_origin` 去重（区分单条任务/邮件 ID）。
- **构建与日志维护**：裁剪 dev/test 默认调试符号以减少本地磁盘写入；新增 `copytruncate` 日志轮转支持。
- **微信群附件降噪**：移除一处无用的 `messages.read_file` 空调用及死字段，并将未缓存/非普通文件拒绝（`allow_download: false`）告警由 `WARN` 降为 `DEBUG`。

### Fixed

- **修复待办跨渠道/串群归属**：`persist_triage_output` 在落库前按 `source_ref` 精确匹配或解析规范 `(channel, chat_id)`，不再回退到同批首条无关事件；`event_id` 仅在真实事件存在时写入（DB 错误照常上抛）；G5 发票隔离校验提前到覆盖前执行，并严格区分容器引用与单条任务/邮件 ID。
- **修复被动回复误自动闭环**：移除“群内仅 1 条待办即无条件闭环”逻辑；增加停用词/短 ASCII 过滤、未完结语境拦截（疑问句及延期/沟通中表述）、独立内容覆盖度校验与严格时间戳顺序（`item.occurred_at < first_ev.occurred_at`）。
- **修复富文本标签残留**：`clean_episode_reply_text` 清理 `<p>` / `<br/>` / `<div>` / `<span>` 等简单 HTML 标签（保留段落换行），同时不误伤带空格比较表达式。
- **修复飞书脏群策略与心跳节奏**：对齐事件流心跳周期，并在机器人不在群内时防护跳过冷群。
- **修复设置页空跑时间展示**：`ChannelsSettingsView` 取 `vm.runs` 最新 `ok` 完成时间与 `cursor`/`health` 的最大值展示，避免空跑任务时间停滞且不增加 SSD 写入。

## [0.1.1] - 2026-12-23

性能优化、稳定性修复与原生 macOS 设置体验升级。

### Added

- **研发监控仓库白名单（`channels.dev.github_repos`）**：支持指定 `owner/repo` 列表精确监控目标仓库（Rust/Swift 双向校验 parity 与控制台 `ChipTokenEditor` 配置项）。
- **发票流水线 `from_now` 时间游标**：与微信采集和飞书妙记对称，支持 RFC3339 / Unix 秒 / 毫秒及同秒边界，缺失时间戳 fail-safe 不丢件。
- **飞书旧卡片友好兜底**：`invoice_classify`、`invoice_batch`、`voice_confirm` 在操作者鉴权通过且记录已被清理时，回刷灰色「已清理 / 无需操作」状态卡。

### Changed

- **大幅降低采集与后台开销**：
  - `collect_dev`：增加本地 `.git` 递归指纹（`HEAD` / `index` / `packed-refs` / `refs/heads` / `refs/remotes`）短路与 GitHub 原生 `reqwest` Keep-Alive + `ETag` / `304 Not Modified` 缓存（实测空跑耗时由 42.4s 降至 4.4s，配合仓库白名单拉取条数下降 98%）。
  - `collect_feishu`：基于 `im.message.receive_v1` 长连接的单调代际脏群集合跳过冷群（4 小时全量兜底、断连自动 fail-open、自适应并发 `8 -> 4` 遇 429 降速），并在 `+chat-list` 缺时间戳时仍有效跳过冷群。
  - `job_digest_and_health`：`MAP_TRIAGE_CONCURRENCY` 提至 `6`，重排提示词结构保持固定前缀一致以适配网关 Prompt Caching。
  - `daemon`：引入常驻 `DaemonStorePool`（带 `(dev, ino)` 校验与毒化恢复），消除回调中重复 `Store::open_runtime`。
- **原生 macOS 设置界面升级**：全部设置视图重构为 `Form { Section { ... } }.formStyle(.grouped)` + `LabeledContent` + `.body` 字号；移除 30 处固定宽度占位并将 41 处 `TextField`/`SecureField` 迁移至 `prompt:` + `.labelsHidden()` + 左对齐。
- **菜单栏与细节汉化**：`MenuBarPopoverView` 待办角标及筛选计数对齐 `myOpenItemsCount` / `myOpenItems`；发票详情弹窗汉化 `reimburse_mode` 与 `doc_kind`。

### Fixed

- **修复微信 `opaque1.*` 轮换导致重复提醒**：`inv_wechat_seen` 与 `inv_wechat_rej` 改用稳定消息标识 `(chat_id, message_ref, att_idx, file_name)`，不再依赖每轮轮换的 `media_ref`。
- **修复 Tier-3 发票大模型 `null` 字符串校验失败**：`ParsedInvoiceCandidate` 支持将 `null` 字符串字段安全反序列化为 `""`。
- **修复 13 条红队审查问题**：包括 `ChatConcurrencyGate` 丢唤醒死锁、脏群代际 TOCTOU 擦除、`persist_dev_caches` 早于入库落盘、分页截断误存 ETag、心跳缺失误判健康、同秒 `from_now` 边界、异步线程同步查库等。

## [0.1.0] - Initial Open-Source Release

首个开源 MVP 版本，提供完整的 macOS 本地个人 AI 工作助理核心引擎与原生菜单栏控制台。

### Added

- **Rust 核心引擎（`core` / `tasks` / `cli`）**
  - `assistant-core` CLI：支持 `init`、`run`、`tick`、`daemon`、`health`、`llm-test`、`redact-test`、`watchdog`、`eval`、`launchd-templates`、`search`、`backfill`、`promises`、`issues`、`notifications`、`runs` 及事项/承诺/复发问题/分身规则管理子命令。
  - 配置校验与快照回滚（`config_snapshots/`，最多保留 10 份，`0600`/`0700` 权限）；强制 `global.redact_outbound = true`。
  - 本地敏感信息正则脱敏引擎（手机号、税号、银行账号、验证码、身份证号、地址、密钥片段）。
  - SSRF 防护与 DNS `PinningResolver`、`llm-test` 同源 Keychain API Key 保护、`SecretString` + 缓冲区清零。
  - SQLite + FTS5 本地持久化索引与备份、健康度与配额追踪。
- **7 大独立任务模块**
  - `collect_wechat`：通过本机只读 MCP 端点采集白名单工作群与派生私聊，强制 `excluded_tags` 过滤。
  - `collect_whatsapp`：通过 `workbench-helper` 原地只读 `ChatStorage.sqlite`，严格仅监控白名单 `@g.us` 群组。
  - `collect_feishu`：采集白名单会话与邮箱动态，配合 `daemon` 订阅 `card.action.trigger` 与 `im.message.receive_v1`（`approval.instance.status_changed_v4` 为可选订阅，后台自动轮询审批状态）。
  - `collect_dev`：聚合 GitHub（`gh`）动态与本地 Git 仓库扫描（`local_git_roots`）。
  - `pipeline_invoice`：发票新增件监控、压缩包防炸弹解包、Apple Vision OCR、买方抬头/税号校验、`scripts/excel_append.py` 原子写入与防公式注入、飞书卡片确认及审批对账；支持在配置与控制台自定义 4 组归类卡片下拉选项（`expense_type_options` / `expense_content_options` / `payment_method_options` / `offset_folder_options`）；支持 `allow_wechat_download` 配置项及 `cache_path_rejected` 一次性提醒与自动止损（避免无限重试与长 `media_ref` 日志污染）。
  - `pipeline_voice`：优先拉取飞书妙记（自动过滤简单 HTML 标签、解析多种日期格式、按 `from_now` 游标截断历史会议），集成 sherpa-onnx（SenseVoice INT8 + pyannote-segmentation-3-0 + CAM++ 声纹）与可选 `whisper.cpp` 备用引擎，含热词纠偏与 `dlopen` 来源校验。
  - `job_digest_and_health`：晨报/周报/月报 AI 合成、待办承诺与复发问题跟踪、AI 分身候选规则学习（`persona_learner`）与健康检查。
- **离线自动暂停与恢复**
  - `daemon` 实时检测网络接口与外部连通性，离线时自动暂停巡检、摘要与事件长连接并记录 `offline_since`，恢复联网后自动续跑。
- **原生 macOS 控制台（`macos-console/`）**
  - SwiftUI `MenuBarExtra` 菜单栏快捷弹窗与按需管理窗口（总览、事项、承诺、分身、白名单字典、渠道设置、引擎健康、执行日志）。
  - 待办事项支持归属筛选（`与我有关 / 他人跟进 / 全部`）及一键「不属于我」弹窗（可选忽略并持久化到 `entities.json` 的 `excluded_work_scopes`），侧边栏与总览角标同步排除仅他人负责事项。
  - `WorkbenchBridge`：`libsqlite3` 只读 WhatsApp 桥接、Apple Vision OCR、macOS Keychain 存储、Unix Domain Socket NDJSON IPC 客户端、`UNUserNotificationCenter` 通知。
  - `RealtimeAudioRecorder`：支持麦克风与 `ScreenCaptureKit` 免虚拟声卡双声道会议录音。
- **部署与工程规范**
  - `templates/launchd/` 后台服务模板、`templates/feishu_cards/` 飞书 Card 2.0 模板、`examples/` 脱敏示例与 18 条评测集样本。
  - 开源文档体系（`README.md`、`docs/SETUP_GUIDE.md`、`docs/CHANNELS_SETUP.md`、`docs/VOICE_MODELS_SETUP.md`、`SECURITY.md`、`CONTRIBUTING.md`）。
  - AI 自动部署 Skill（`skills/local-ai-workbench-setup/SKILL.md`）。
  - GitHub Actions CI（`.github/workflows/ci.yml`）与 `scripts/check_hygiene.sh` 静态隐私检查。
