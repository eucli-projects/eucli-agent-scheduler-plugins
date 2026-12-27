> 归属：[仓库总入口](../../README.md)

# `generic-acp` — 通用标准 ACP v1 桥接插件

`eucli-agent-scheduler` 官方独立插件（中央插件协议 `protocolVersion = 1`，零共享底座），用于通过 stdio NDJSON 桥接**任意**实现标准 ACP v1 子进程协议的 Agent（例如 `claude-agent-acp`、`codex-acp`、`gemini --acp`、`opencode acp`、`dsh --profile acp` 或本地 Mock ACP Agent），不在调度器内核中耦合任何厂商专有逻辑。

## 核心能力

- **生命周期与迁移**：支持幂等 `--data-migration <data_dir>`、`hello` / `ready` 握手、`ping` / `pong` 心跳、`stop` / `stopped` 优雅停机与多会话并发隔离。
- **跨平台命令启动**：按 `PATH` 与 `PATHEXT` 解析下游可执行文件，并在 Windows 下自动通过 `cmd.exe /d /c` 启动 `.cmd` / `.bat` 包装脚本（兼容 npm 全局安装的 ACP CLI）。
- **会话新建与恢复**：支持 `new`（`session/new`）与 `resume`（按 `agentCapabilities` 协商 `session/resume` 或 `session/load`，不支持时快速失败）。
- **多模态输入**：支持 `text`、`image`（Base64，受 `promptCapabilities.image` 门控）与 `resource`（内嵌资源或资源链接）。
- **流式事件与交互回调**：完整映射 `message_delta`、`thought_delta`、`tool_*`、`plan_updated`、`usage_updated`、`options_updated`、`notice`、`error`，以及权限审批（`manual` / `auto_approve` / `auto_approve_reads` / `auto_deny`）与追问表单（`elicitation/create`）。
- **取消与转向**：`cancel` 透传 ACP `session/cancel`；`steer` 显式返回 `rejected`（`capabilities.steering = false`）。

## 上游协议兼容声明（`upstreamCompatibility`）

- **声明基线**：`manifest.json` 声明 `target = "acp-agent"`、`protocol = "acp-v1"`、`verifiedVersion = "1"`、`testedRange = "1"`、`policy = "warn-on-untested"`。
- **运行态软告警（永不阻断）**：在 ACP `initialize` 握手响应中检查 `protocolVersion`（及可选 `agentInfo.version`）；若协商版本不等于 `1`（例如未来 `protocolVersion = 2`），插件**不会硬拦截**，而是向 `stderr` 记录告警并在 `session_opened` 后立即发出一条 `notice`（`level = "warn"`）提示已以尽力兼容模式继续运行。

## 配置项（`config.json` / `pluginConfig`）

默认 `config.json` 保持零厂商预设，所有字段显式声明：

| 字段 | 类型 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `command` | `string[]` | `[]` | 默认 ACP v1 子进程启动命令与参数数组（如 `["claude-agent-acp"]`）；也可在单会话 `session_open.options.command` 覆盖 |
| `env` | `Record<string, string>` | `{}` | 注入下游 ACP 子进程的额外环境变量（可被会话级 `env` 覆盖） |
| `optionAliases` | `Record<string, string>` | `{}` | 将调度器标准选项键（如 `model` / `effort` / `mode`）映射为下游 ACP `configOptions` ID |
| `valueAliases` | `Record<string, Record<string, string>>` | `{}` | 按选项映射标准值到下游 ACP 实际枚举值（如 `effort.high -> max`） |
| `preferredRejectIds` | `string[]` | `[]` | 拒绝权限请求且未指定 `optionId` 时的优先 ACP 拒绝选项 ID 列表 |

## 本地构建与验证

在 `plugins/generic-acp/` 目录下执行：

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked --release --bin eucli-plugin-generic-acp
```

打包带清单与校验和验证的离线 ZIP（示例为 Windows x86_64）：

```bash
cargo run --locked --bin package-plugin -- \
  --plugin-dir . \
  --binary target/release/eucli-plugin-generic-acp.exe \
  --output dist/generic-acp-0.1.0-windows-x86_64.zip
```
