> 归属：[仓库总入口](../../README.md)

# Claude Code 原生插件 (`claude-code`)

`eucli-agent-scheduler` 官方独立插件，直连 Claude Code CLI 双向 `stream-json` 与 `control_request`/`control_response` 原生协议，零共享源码、独立编译与独立打包。

## 协议与能力范围

- **中央插件协议 v1**：通过 stdio NDJSON 实现 `hello`/`ready`、`ping`/`pong`、`stop`/`stopped`、`session_options`、`session_open`（新建与 `--resume` 恢复）、`session_close`、`prompt`、`steer`、`cancel`、`permission_request`/`permission_response`、`elicitation_request`/`elicitation_response`；人类可读日志一律输出到 `stderr`。
- **数据迁移契约**：支持 `--data-migration <dir>`，向 `stdout` 输出单行 `MigrationReport` JSON 并退出 `0`。
- **零 Token 选项探测**：`session_options` 启动 Claude Code 后仅执行 `control_request` `initialize`（兼容握手前穿插的 `system:hook_*` 事件），从真实返回提取 `model`、`effort`、`permission_mode`、`output_style`，不发送用户消息、不消耗模型额度。
- **双向控制协议**：完整承接 `can_use_tool` 权限审批与 `elicitation` 结构化追问、中途 `steer`（`priority: "now"`）、`interrupt` 取消、多模态图片 Base64 输入、流式思考/文本/工具事件、`TodoWrite` 计划同步与用量统计。
- **Windows 命令解析**：支持显式路径与 `PATH` + `PATHEXT`（优先 `.exe`，其次 `.cmd`/`.bat`/`.com`）解析，对 npm 全局安装的 `.cmd`/`.bat` 包装脚本经 `cmd.exe /d /c` 拉起。

## 上游 CLI 兼容性与软告警策略

- **目标与协议**：`claude-code-cli` / `claude-stream-json-control-v1`
- **已验证版本**：`2.1.332`（已测范围：`>=2.1.0, <2.2.0`）
- **兼容策略（`warn-on-untested`，永不阻塞）**：每个会话首次从 `initialize` 响应或 `system:init` 事件读取到 `claude_code_version` 时自动校验范围。范围内保持静默；超出范围时仅向 `stderr` 记录告警并发送一条 `Notice { level: "warn" }`，绝不拒绝或中断会话；版本缺失或无法解析时仅向 `stderr` 输出简要诊断并照常继续执行。

## 模块结构

| 路径 | 职责 |
| --- | --- |
| `manifest.json` / `config.json` | 插件清单、上游兼容性声明、能力声明、配置 Schema 与默认配置 |
| `src/main.rs` / `src/migration.rs` | CLI 入口分流（运行态 stdio 与 `--data-migration`） |
| `src/protocol.rs` | 中央插件协议 v1 类型与 NDJSON 帧编解码 |
| `src/compat.rs` | 上游 Claude Code CLI 版本范围单一事实源与软告警判定 |
| `src/config.rs` | 插件配置强类型解析、环境变量合并与 CLI 参数构造 |
| `src/process.rs` | 跨平台命令解析（含 Windows `.cmd`/`.bat`）与子进程生命周期管理 |
| `src/claude_wire.rs` | Claude Code SDK `stream-json` 与双向控制消息类型 |
| `src/mapper.rs` | 内容块、流式事件、工具/计划/用量纯函数映射 |
| `src/control_mapper.rs` | 选项清单、权限审批与结构化追问 Schema 纯函数映射 |
| `src/runtime.rs` / `src/session_actor.rs` | 常驻宿主调度循环与每会话独立异步 Actor |

## 本地验证

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```
