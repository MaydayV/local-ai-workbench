# 各渠道配置全指南（CHANNELS_SETUP）

本文说明如何在 `$ASSISTANT_HOME/monitor_config.json` 中安全配置各渠道与大模型。所有外部 ID 均使用脱敏占位符，请替换为你的真实值；**个人真实配置切勿提交到 Git**。

> 安全建议：首次配置任一渠道时，保持 `tasks.<task_id>.dry_run: true` 运行 1–2 轮确认采集与输出正常后，再单独将该任务切为 `dry_run: false`。

---

## 1. 飞书（Feishu / Lark）

飞书渠道承担两个角色：**消息/邮件/妙记采集源**（`collect_feishu` / `pipeline_voice`）以及**统一的交互入口**（卡片按钮确认、回复草稿、报销审批确认、私聊指令）。

### 1.1 创建自建应用并配置权限

1. 在飞书开放平台创建企业自建应用，记录 App ID（填入 `channels.feishu.bot_app_id`）及你的 `open_id`（填入 `channels.feishu.user_open_id`）。
2. 为应用开通**机器人**能力，并按实际启用的功能申请对应权限（遵循最小权限原则）：
   - **IM 会话与消息**：读取白名单群消息列表与历史（`im +chat-list` / `im +chat-messages-list`）、向机器人私聊发送交互卡片与回复消息
   - **邮箱（可选）**：读取收件箱/已发送邮件列表与线程（`mail +triage` / `mail +thread`）
   - **妙记（可选）**：搜索个人妙记（`minutes +search`）
   - **审批（可选，仅启用发票报销提交时需要）**：读取审批定义、发起审批实例、查询我发起的审批实例（`approval approvals get` / `approval instances create` / `approval instances initiated`）
3. 使用 `lark-cli` 完成用户身份授权登录（`--as user`），确保本机终端执行 `lark-cli im +chat-list --as user --json` 能返回数据。

### 1.2 长连接事件订阅说明

`daemon` 会启动 `lark-cli event consume` 订阅以下事件：

| 事件 Key | 是否必需 | 用途 |
| :--- | :--- | :--- |
| `card.action.trigger` | **必需** | 接收飞书 Card 2.0 按钮回调（发票分类、批量提交、分身规则确认、回复草稿确认） |
| `im.message.receive_v1` | **必需** | 接收你在机器人私聊中发送的指令或确认文本 |
| `approval.instance.status_changed_v4` | **可选** | 实时推送审批单状态变更 |

> **重要说明**：部分飞书租户或应用在开放平台后台不提供 `approval.instance.status_changed_v4` 事件订阅。**未开通该事件不影响完整功能**：后台 `pipeline_invoice::reconcile_pending_submit` 会自动通过 `lark-cli approval instances initiated` 轮询审批状态并更新本地台账。`daemon` 也已将其作为可选订阅处理，不会因缺失该事件而反复刷错。

### 1.3 群聊与邮件范围配置示例

```json
"feishu": {
  "bot_app_id": "<YOUR_APP_ID>",
  "user_open_id": "<YOUR_USER_OPEN_ID>",
  "self_email": "you@example.com",
  "public_mailboxes": ["info@example.com"],
  "internal_mail_domains": ["example.com"],
  "external_chat_ids": ["<YOUR_EXTERNAL_CHAT_ID>"],
  "monitored_chat_ids": ["<YOUR_EXTERNAL_CHAT_ID>", "<YOUR_INTERNAL_CHAT_ID>"],
  "mdm_chat_id": "",
  "p0_keywords": ["紧急", "故障"],
  "p1_keywords": ["确认", "审批"]
}
```

- `monitored_chat_ids`：仅拉取此白名单内的会话；超出批量阈值时优先拉取最近活跃群并轮转冷群。
- `external_chat_ids`：用于区分外部客户/协作群与内部群（供优先级判断与 AI 分身受众分桶使用）。
- 卡片按钮回调会校验 `operator_id`，非 `user_open_id` 本人的操作会被直接忽略并记录告警日志。

### 1.4 审批模板 `approval_code` 与 `widgets` ID（启用报销提交时）

若需启用发票自动发起审批，请在飞书审批管理后台创建报销审批定义，获取其 `approval_code` 并查看控件 ID：

```bash
lark-cli approval approvals get --approval-code "<YOUR_APPROVAL_CODE>" --as user --json
```

将返回的控件 ID 填入 `channels.invoice.widgets`（详见第 5 节）。

---

## 2. 微信（WeChat）

### 2.1 本地只读 MCP 端点

`collect_wechat` 通过本机 HTTP MCP 端点读取微信工作消息：

```json
"wechat": {
  "mcp_url": "http://127.0.0.1:<PORT>/mcp",
  "wave1_chat_ids": ["50000000001@chatroom"],
  "wave2_chat_ids": ["50000000002@chatroom"],
  "wave3_chat_ids": [],
  "excluded_chat_ids": ["50000000099@chatroom"],
  "excluded_names": ["Family"],
  "whitelist_dm_ids": ["wxid_demo_partner"],
  "excluded_tags": ["resigned", "family"],
  "p0_keywords": ["urgent", "投诉", "故障"],
  "p1_keywords": ["退费", "开班", "工单"],
  "attachment_keywords": ["课表", "说明", "合同"]
}
```

- **白名单分组（`wave1` / `wave2` / `wave3`）**：按重要度分级纳入工作群。
- **私聊白名单与 `excluded_tags`**：`whitelist_dm_ids` 仅允许登记工作联系人；任何命中 `excluded_tags`（如家人、离职人员）的联系人即使被误填也会在采集层强制过滤。
- **排除列表**：`excluded_chat_ids` 与 `excluded_names` 双重兜底排除私人/无关群聊。

### 2.2 严格只读边界

- 采集层仅封装并调用只读查询子集，**严禁**发消息、撤回、加/删好友、改群或收转账。
- **不修改微信进程内存**，**不使用界面自动化（Computer Use）点击微信客户端**。
- 如本机 MCP 端点绑定 `127.0.0.1` 且无鉴权，请确保端点已拒绝伪造 `Host` / 跨站 `Origin` 请求，且不要将其绑定到 `0.0.0.0` 或暴露到局域网。
- 需要对外回复时，一律先生成草稿发至飞书机器人私聊，由你本人确认后手动发送或显式授权。

---

## 3. WhatsApp

### 3.1 只读 SQLite 接入与完全磁盘访问权限

`collect_whatsapp` 调用 `workbench-helper` 通过系统 `/usr/lib/libsqlite3.dylib` 以 `SQLITE_OPEN_READONLY` 原地只读桌面端 `ChatStorage.sqlite`（**不复制整库、不使用 `immutable=1`、读取后立即关闭句柄**，不阻塞 WAL checkpoint）。

默认数据库路径：

```text
$HOME/Library/Group Containers/group.net.whatsapp.WhatsApp.shared/ChatStorage.sqlite
```

必须在 **系统设置 -> 隐私与安全性 -> 完全磁盘访问权限** 中为签名后的 `workbench-helper` 授权，否则会返回 `tcc_denied`。

### 3.2 仅群组白名单硬性规则（`@g.us`）

```json
"whatsapp": {
  "db_path": "$HOME/Library/Group Containers/group.net.whatsapp.WhatsApp.shared/ChatStorage.sqlite",
  "whitelist_jids": ["120363000000000001@g.us"],
  "max_batch_rows": 500
}
```

- **Fail-closed**：`whitelist_jids` 为空或不包含任何 `@g.us` 群组 JID 时，`collect_whatsapp` 直接拒绝运行。
- **严格仅群组**：即使误填个人号码 JID，采集层也会在纵深防御处过滤非 `@g.us` 会话，不读取私人 1v1 聊天。

---

## 4. 大模型（LLM）

支持任意兼容 OpenAI Chat Completions 接口的服务（官方 API、DeepSeek、本地 Ollama 或自建 HTTPS 代理网关）。

```json
"llm": {
  "base_url": "https://api.example.com/v1",
  "default_model": "gpt-4o-mini",
  "task_models": {
    "job_digest_and_health": "gpt-4o"
  },
  "daily_call_cap": 120,
  "monthly_call_cap": 2500,
  "max_response_bytes": 8388608,
  "max_output_tokens": 65536,
  "triage_prompt_max_bytes": 400000,
  "triage_hist_limit_per_chat": 50,
  "triage_new_events_per_group": 100,
  "timeout_sec": 180,
  "allow_insecure_local_test": false
}
```

### 4.1 API Key 存储

始终使用 macOS Keychain（不要写在 JSON 里）：

```bash
security add-generic-password -U -s "local-ai-workbench" -a "llm_api_key" -w
```

### 4.2 上下文与 Token 预算调优建议

- **配额保护**：`daily_call_cap` / `monthly_call_cap` 触发硬上限后停止调用，防止异常循环烧额度。
- **分任务选型**：在 `task_models` 中仅给 `job_digest_and_health`（晨报/周报/月报合成）配置更强模型，日常筛查走更便宜快速的 `default_model`。
- **输出上限**：`max_output_tokens` 允许设为 `0`（不传参数由服务端决定）或 `256..=131072`。若使用输出上限较小的模型，请相应调低。
- **分诊上下文**：`triage_hist_limit_per_chat` 与 `triage_new_events_per_group`（`1..=500`）控制每批带入的历史消息与新事件条数；若模型上下文窗口偏小，可下调 `triage_prompt_max_bytes`（例如 `120000`）。

### 4.3 `llm-test` 同源安全机制

- `assistant-core llm-test` 会通过 `same_url_origin` 校验目标 URL 与 `monitor_config.json` 中保存的 `llm.base_url` 是否同源（协议 + 主机 + 端口）。**若使用 `--base-url` 覆盖到不同源地址，CLI 不会携带 Keychain 中的 API Key**，防止密钥误发给其他端点。
- 默认 SSRF 策略拦截明文 `http://`、回环地址与私网 IP；若本地调试 Ollama 等仅监听回环地址的服务，需显式传入 `--allow-insecure-local-test`（或仅在确认安全时于本地配置开启 `allow_insecure_local_test: true`）。

---

## 5. 发票报销与 Excel 台账

```json
"invoice": {
  "chat_id": "50000000003@chatroom",
  "root_dir": "$ASSISTANT_HOME/invoices",
  "ledger_filename": "reimbursement_ledger.xlsx",
  "expected_buyer_name": "Acme Corp",
  "expected_buyer_tax_id": "<YOUR_COMPANY_TAX_ID>",
  "approval_code": "<YOUR_APPROVAL_CODE>",
  "widgets": {
    "expense_type": "widget_expense_type",
    "expense_content": "widget_expense_content",
    "summary": "widget_summary",
    "details": "widget_details",
    "attachment": "widget_attachment"
  },
  "max_archive_depth": 2,
  "max_extract_bytes": 31457280,
  "max_archive_entries": 100,
  "expense_type_options": [],
  "expense_content_options": [],
  "payment_method_options": [],
  "offset_folder_options": [],
  "allow_wechat_download": false
}
```

- **路径安全校验**：`root_dir` 禁止指向系统目录（如 `/`、`/etc`、`/Library`、`$HOME/Library`）或 `$HOME` / `$ASSISTANT_HOME` 根目录，请使用独立子目录；`ledger_filename` 禁止包含路径分隔符、`..` 或非 `.xlsx` 后缀。
- **买方校验**：建议同时配置 `expected_buyer_name` 与 `expected_buyer_tax_id`，避免误收抬头不符的发票。
- **自定义卡片下拉选项**：`expense_type_options`、`expense_content_options`、`payment_method_options`、`offset_folder_options` 均支持在配置文件或控制台「偏好设置 → 发票报销」中按需自定义（最多 50 项，留空时使用内置通用默认选项），无需重新编译。
- **未缓存微信附件处理**：`allow_wechat_download` 默认为 `false`（不主动触发微信 MCP 下载）。遇到 `cache_path_rejected` 时仅提醒一次并自动跳过重试（不刷失败告警）；如需允许 MCP 尝试下载未缓存附件，可改为 `true`。
- **压缩包防护**：`max_archive_depth`、`max_extract_bytes`（默认 30 MiB）、`max_archive_entries`（配置默认 500，示例保守设为 100）防止 zip 炸弹与超深嵌套。
- **Excel 安全写入**：通过 `scripts/excel_append.py`（依赖 `openpyxl`）原子写入，自动检测 `~$` / `.~` 锁文件，并对 `=` / `+` / `-` / `@` 开头文本做防公式注入转义。
- **安全解锁 `dry_run`**：
  1. 保持 `tasks.pipeline_invoice.dry_run: true`，在发票测试群发送 1 张测试样票。
  2. 检查识别字段、归档路径与模拟卡片输出是否正确。
  3. 确认无误后再将 `tasks.pipeline_invoice.enabled: true` 与 `dry_run: false`；即使实盘运行，最终创建飞书报销审批仍需你在飞书卡片中手动点击确认。

---

## 6. 研发与 Git

```json
"dev": {
  "github_orgs": ["example-org"],
  "github_users": ["demo-maintainer"],
  "include_participating": true,
  "local_git_roots": ["$HOME/Dev"],
  "local_git_max_depth": 4,
  "local_git_exclude_dirs": ["archive_dir"],
  "projects_doc_path": "",
  "ignore_ci_activity": true
}
```

- **GitHub 鉴权**：先在本机运行 `gh auth login` 完成登录，再用 `gh auth status` 确认令牌有效。`collect_dev` 仅调用 `gh` 执行只读查询。
- **本地仓库扫描**：`local_git_roots` 支持配置多个根目录，`local_git_max_depth` 范围 `1..=8`（默认 `4`）。配置校验会自动拒绝系统目录、`$HOME`、`$HOME/Library` 与 `$ASSISTANT_HOME` 自身；敏感或归档目录请加入 `local_git_exclude_dirs`。
