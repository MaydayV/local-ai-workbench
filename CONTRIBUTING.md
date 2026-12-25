# Contributing Guide

欢迎向 `local-ai-workbench` 提交 Issue 与 Pull Request！在开始前，请先阅读以下规范。

## 严格中立与脱敏规则（硬红线）

本仓库为公开开源项目，**严禁在代码、测试、示例、文档或 Commit 消息中包含任何真实个人信息或业务数据**：

- 禁止出现真实姓名、公司名、客户/供应商名、项目代号
- 禁止出现真实本机用户主目录绝对路径或个人目录名
- 禁止出现真实飞书 `oc_*` / `ou_*` ID、微信 `@chatroom` JID、WhatsApp 真实 JID、真实手机号、税号、邮箱或 API Key
- 统一使用中性占位符：`oc_demo_*`、`ou_demo_*`、`500000000xx@chatroom`、`120363000000000001@g.us`、`cli_demo_app`、`Acme Corp`、`https://api.example.com/v1`、`$ASSISTANT_HOME`

提交 PR 前必须通过 `bash scripts/check_hygiene.sh`。

## 开发环境准备

- macOS 14+（Apple Silicon 推荐）
- Rust stable toolchain（`rustfmt`、`clippy`）
- Xcode 16+ / Swift 5.10（用于 `macos-console` 测试与构建）

## 提交流程与必跑检查

在提交 PR 前，请在仓库根目录运行并确保以下检查全部通过：

```bash
# 1. 隐私与脱敏静态检查
bash scripts/check_hygiene.sh

# 2. Rust 格式、Lint 与全量测试
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# 3. Swift 桥接与单元测试
swift test --package-path macos-console
```

### 代码风格与安全约定

- `core` / `tasks` / `cli` 保持 fail-closed 安全默认值（例如 `TaskConfig.dry_run = true`、`TaskConfig.enabled = false`、`global.redact_outbound = true`）。
- 修改配置字段或默认值时，请同步更新 `examples/monitor_config.example.json`、`docs/CHANNELS_SETUP.md` 及对应单测。
- 避免引入与任务无关的大依赖；优先复用 `core/` 与 `WorkbenchBridge` 现有能力。
- 非平凡逻辑改动应附带针对边界/安全反例的单元测试（如越权、注入、路径穿越、空名单 fail-closed）。
- `cli/src/main.rs` 启用了 `#![deny(clippy::unwrap_used, clippy::expect_used)]`，请沿用显式错误处理。

## 提交与 Pull Request

- 建议采用 Conventional Commits 风格（如 `feat(daemon): ...`、`fix(i18n): ...`、`docs: ...`）。
- 一个 PR 尽量聚焦一个独立改动，并在描述中说明改动原因、验证命令与影响范围。
- 涉及安全漏洞的报告请勿开公开 Issue，请参阅 [SECURITY.md](./SECURITY.md)。
