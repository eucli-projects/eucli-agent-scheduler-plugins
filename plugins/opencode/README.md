> 归属：[仓库总入口](../../README.md)

# OpenCode Native ACP Plugin (`opencode`)

`eucli-agent-scheduler` 官方第一方原生 **OpenCode (`opencode`)** 独立适配插件。本插件彻底独立（零共享源码、零调度器内核源码依赖），直接通过 OpenCode 原厂内置 ACP v1 协议（`opencode acp`）与实时模型发现命令（`opencode models`）接入 OpenCode 能力。

## 能力与协议边界

- **中央插件协议**：`protocolVersion = 1`，常驻按需拉起（`resident: true`、`start: "lazy"`、`restart: "on-failure"`、`stopTimeoutMs: 5000`）。
- **实时模型探测与选项去重（`session_options` / `session_update`）**：
  - 调用 `<command> models`（按配置附带 `--standalone` 或 `--server <url>`）解析 OpenCode 原厂 `provider/model` 模型清单，并暴露 `model`、`effort`、`mode` 基线选项；
  - 合并 ACP 会话动态返回的 `configOptions` / `modes` / `models` 与基线选项时，同时按 `id` 与语义 `category`（`model` / `effort` / `mode`）去重，确保不出现重复下拉项；
  - 支持会话运行中经 `session_update` 热切 `model`、`mode` / `agent`、`effort` 及 `permission_policy`。
- **原厂 ACP v1 生命周期**：
  - `initialize` 协商客户端与服务端能力，支持新建会话（`session/new`）与恢复会话（优先 `session/resume`，仅在服务端返回 `-32601` 时回退 `session/load`）；
  - 支持多模态输入（`text`、`image` base64、`resource`）；
  - 实时流式桥接文本、思考、工具调用（含终端增量输出与 `content`/`rawOutput` 完整提取）、计划、配置变更、模式变更与用量；静默忽略 `available_commands_update` 避免聊天气泡刷屏；
  - 完整实现四种权限策略（`manual` / `auto_approve` / `auto_approve_reads` / `auto_deny`）与 `session/request_permission` 双向交互，支持 `session/cancel` 与 `session/close` 及子进程树安全回收。
- **Windows 可执行解析**：自动按 `PATH` + `PATHEXT`（优先 `.exe`，其次 `.cmd`/`.bat`/`.com`）解析命令，并对 `.cmd`/`.bat` 经 `cmd.exe /d /c` 启动。
- **上游版本兼容性声明与软警告（永不阻断）**：
  - 已验证上游目标：`opencode-cli`（协议 `opencode-acp-v1`），已实测版本 `2.6.7`，已验证范围 `>=2.6.0, <3.0.0`，策略 `warn-on-untested`；
  - 运行时在 ACP `initialize` 返回 `agentInfo.version` 后核对版本范围：范围内静默放行；范围外绝不阻断会话，而是向 `stderr` 记录告警并在 `session_opened` 后立刻发送一条 `Notice (level = "warn")` 事件。
- **数据迁移契约**：支持 `--data-migration <DATA_DIR>`，幂等校验/创建目录并向 `stdout` 输出标准单行 JSON 迁移报告。

## 配置字段（`config.json`）

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `command` | `string` | OpenCode CLI 可执行名或路径，默认 `"opencode"` |
| `args` | `string[]` | 追加传给 `opencode acp` 的额外参数 |
| `standalone` | `boolean` | 探测 `opencode models` 时是否传递 `--standalone`（不可与 `serverUrl` 同时设置；`opencode acp` v2.6.7 已自带独立 stdio 服务且不接受该标志） |
| `serverUrl` | `string` | 可选，探测 `opencode models` 时通过 `--server <url>` 连接指定 OpenCode 服务（不可与 `standalone` 同时设置） |
| `defaultModel` | `string` | 会话未显式指定模型时默认应用的模型 ID（`provider/model`） |
| `defaultAgent` | `string` | 会话未显式指定 `mode` / `agent` 时默认应用的 OpenCode 主代理名（如 `build`、`plan`） |
| `env` | `Record<string, string>` | 注入到下游 OpenCode 子进程的环境变量（支持隔离数据/配置目录覆盖） |

## 本地校验命令

在 `plugins/opencode` 目录执行：

```bash
cargo fmt --all -- --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```
