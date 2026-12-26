# Security Policy

## 支持版本

| 版本 | 支持状态 |
| :--- | :--- |
| `0.1.x` | 积极维护与安全修复 |

## 漏洞报告流程

如果你发现了安全漏洞（例如脱敏绕过、Prompt Injection 越权、SSRF、IPC 越权、路径穿越或秘密泄露风险）：

1. **请勿**在公开 Issue、PR 或社交平台披露漏洞细节。
2. 请通过 GitHub **Security Advisories（Private vulnerability reporting）** 私密提交报告，或联系仓库维护者获取私密沟通渠道。
3. 报告中请尽量包含：受影响模块/文件、最小复现步骤、预期与实际行为、影响评估。**请勿附带真实个人聊天记录、API Key 或公司凭证。**

我们会在收到报告后尽快确认，并在验证修复后发布补丁与致谢说明。

---

## 威胁模型与内置纵深防御

`local-ai-workbench` 假设所有外部输入均可能恶意或被污染，并围绕**本机数据主权**与**零未授权外部写操作**设计了以下安全边界：

| 风险面 | 内置防御机制 |
| :--- | :--- |
| **外部内容 Prompt Injection** | 微信、WhatsApp、飞书外部群、邮件、Issue/PR、OCR 与语音转写全部包裹在 `<untrusted_data>` 标签内送入 LLM；摘要与分诊阶段零写工具权限，无法直接发消息、改规则或创建审批单。 |
| **敏感信息外发泄露** | `global.redact_outbound` 在配置校验层强制锁死为 `true`（fail-closed）；出站与入库前本地正则脱敏手机号、税号、银行账号、验证码、身份证号、地址与密钥片段。 |
| **未授权写操作与误触** | 所有任务默认 `dry_run: true`；飞书卡片按钮校验 `operator_id == user_open_id`；报销审批创建与对外回复必须经人工确认。 |
| **本地 IPC 提权/伪造** | `run/` 与 `locks/` 目录权限强制 `0700`，`ipc.sock`、配置、快照与暂存文件权限强制 `0600`；`daemon` 校验 Unix Socket `peer_cred().uid() == current_euid()`。 |
| **符号链接与文件竞态** | 原子写入与临时录音文件使用 `O_NOFOLLOW` + `0600` 创建，避免 symlink 覆盖与竞态泄露。 |
| **动态库劫持（`dlopen`）** | 加载 `libsherpa-onnx-c-api.dylib` 前校验来源（`verify_dylib_provenance`）：拒绝符号链接、限定受信任根目录、检查属主为当前用户或 root、禁止 group/world 可写。 |
| **SSRF 与密钥误发** | LLM 客户端默认仅允许 `https://` 公网地址，自定义 DNS `PinningResolver` 校验解析后的 IP 并拒绝回环/私网/链路本地地址（`169.254.169.254` 等）；`llm-test` 通过 `same_url_origin` 确保仅在同源时才携带 Keychain API Key。 |
| **密钥落盘与内存残留** | API Key 仅存储在 macOS Keychain（`service = "local-ai-workbench"`，`account = "llm_api_key"`），Pion C11 平台垫片（`wb_platform.c`）与 `keychain.pion` 在读取后使用 `memset_s`（`wb_zeroize`）清零中间缓冲区。 |
| **压缩包与表格注入** | 发票解压限制嵌套深度、解压总字节数与条目数量；`scripts/excel_append.py` 对 `=`/`+`/`-`/`@` 等前缀执行公式注入转义。 |
| **只读数据库安全** | WhatsApp 读取采用 `SQLITE_OPEN_READONLY` 原地只读（禁用 `immutable=1` 与整库复制），并强制仅监控白名单 `@g.us` 群组。 |

## 使用者责任提示

- 请勿将 `$ASSISTANT_HOME` 目录、`monitor_config.json`、`entities.json`、`*.db`、`*.xlsx`、`*.pdf`、声纹向量或模型权重提交到任何代码仓库。
- 若启用本机无鉴权微信 MCP 端点，请仅绑定 `127.0.0.1` 并确认其拒绝伪造 `Host` 与跨站 `Origin`。
- 定期运行 `bash scripts/check_hygiene.sh` 确保工作区不含个人隐私或凭证。
