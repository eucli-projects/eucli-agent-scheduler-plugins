> 归属：[仓库总入口](../../README.md)

# Antigravity Native ACP Plugin (`antigravity`)

`eucli-agent-scheduler` 官方原厂 **Antigravity (`agy`)** 独立适配插件。本插件彻底独立（零共享源码、零调度器内核源码依赖），直接通过原厂内置 ACP v1 协议（`agy acp --stdio`）与实时模型清单命令（`agy models`）接入 Antigravity 能力，并原生透传 `_meta.antigravity` 扩展元数据。

## 能力与协议边界

- **中央插件协议**：`protocolVersion = 1`，常驻按需拉起（`resident: true`、`start: "lazy"`、`restart: "on-failure"`、`stopTimeoutMs: 5000`）。
- **实时模型与选项探测（`session_options`）**：调用 `<command> models` 解析 tab 分隔的 `<model_id>\t<display_label>` 实时清单，并暴露 `model`、`effort`、`mode`、`sandbox`、`auto_review` 选项。
- **原厂 ACP v1 生命周期**：
  - `initialize` 协商客户端能力与 `_meta.antigravity`（`turnUsage`、`autoReview`、`systemPrompt.append`）；
  - 支持新建会话（`session/new`）与恢复会话（优先 `session/resume`，仅在服务端返回 `-32601` 时回退 `session/load`）；
  - 支持多模态输入（`text`、`image` base64、`resource`）与 `_meta.antigravity` 提示扩展；
  - 实时流式桥接文本、思考、工具调用、计划、命令清单、配置变更与用量（`usage_update` / `_meta.antigravity.turnUsage`）；
  - 双向承接权限审批（`session/request_permission`）、轮次取消（`session/cancel`）与会话关闭（`session/close`）。
- **Windows 可执行解析**：自动按 `PATH` + `PATHEXT`（优先 `.exe`，其次 `.cmd`/`.bat`/`.com`）解析命令，并对 `.cmd`/`.bat` 经 `cmd.exe /d /c` 启动。
- **上游版本兼容性声明与软警告（永不阻断）**：
  - 已验证上游目标：`antigravity-cli`（协议 `agy-acp-v1`），已实测版本 `1.6.4`，已验证范围 `>=1.6.0, <1.7.0`，策略 `warn-on-untested`；
  - 运行时在 ACP `initialize` 返回 `agentInfo.version` 后自动核对版本范围：处于范围内静默放行；超出范围时**永不拒绝或中断会话**，而是向 `stderr` 记录告警并在 `session_opened` 之后立刻发出一条 `Notice (level = "warn")` 事件提示宿主与用户；版本号缺失或无法解析时仅向 `stderr` 记录诊断信息并正常继续。
- **数据迁移契约**：支持 `--data-migration <DATA_DIR>`，幂等校验/创建目录并向 `stdout` 输出标准单行 JSON 迁移报告。

## 配置字段（`config.json`）

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `command` | `string` | Antigravity CLI 可执行名或路径，默认 `"agy"` |
| `extraArgs` | `string[]` | 追加传给 `agy acp --stdio` 的额外参数 |
| `sandbox` | `boolean` | 是否默认传递 `--sandbox` |
| `dangerouslySkipPermissions` | `boolean` | 是否传递 `--dangerously-skip-permissions` |
| `addDirs` | `string[]` | 额外工作区目录列表（重复生成 `--add-dir <DIR>`） |
| `agent` | `string` | 传递给 `--agent <AGENT>` 的指定代理名 |
| `appDataDir` | `string` | 传递给 `--app-data-dir <DIR>` 的应用数据目录 |
| `processPerSession` | `boolean` | 是否传递 `--process-per-session` |
| `disableTelemetry` | `boolean` | 是否传递 `--disable-telemetry` |
| `defaultModel` | `string` | 会话未显式指定模型时默认应用的模型 ID |
| `systemPromptAppend` | `string` | 经 `_meta.antigravity.systemPrompt.append` 追加的系统提示词 |
| `autoReview` | `boolean` | 经 `_meta.antigravity.autoReview` 传递的默认自动审查开关 |
| `env` | `Record<string, string>` | 注入到下游 Antigravity 子进程的环境变量 |

## 本地校验命令

在 `plugins/antigravity` 目录执行：

```bash
cargo fmt --all -- --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```
