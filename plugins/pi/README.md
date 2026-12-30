> 归属：[仓库总入口](../../README.md)

# Pi 原生插件 (`pi`)

`eucli-agent-scheduler` 官方独立插件，直连 Pi CLI 原厂 `pi --mode rpc` 双向 JSONL 协议，零共享源码、独立编译与独立打包。

## 协议与能力范围

- **中央插件协议 v1**：通过 stdio NDJSON 实现 `hello`/`ready`、`ping`/`pong`、`stop`/`stopped`、`session_options`、`session_open`（新建与无损 `resume`）、`session_update`（运行期热切 `model`、`effort`、`steering_mode`、`steer_delivery` 与 `permission_policy`）、`session_close`、`prompt`、`steer`、`cancel`、`permission_request`/`permission_response`、`elicitation_request`/`elicitation_response`；人类可读日志一律写入 `stderr`。
- **外部托管会话文件（`sessionStorageMode = "managed"`）**：默认将每个会话的独立 JSONL 文件托管在插件自治运行数据目录的 `sessions/`（或自定义 `sessionDir`）下，经 `--session <file>` 精确创建与 100% 原生无损恢复，同时兼容 `default` 与 `ephemeral`（`--no-session`）模式。
- **严格 LF 帧与实时流式事件**：严格按 LF (`\n`) 切分 Pi JSONL 帧（不误切 `U+2028`/`U+2029`），支持多模态图片附件、运行中 `steer`/`follow_up` 插话、`abort` 取消、流式文本/思考/工具增量输出、用量统计与 `agent_settled` 回合终态判定。
- **扩展 UI 协议映射**：将 `extension_ui_request` 的 `confirm` 结合 `permission_policy` 映射为权限审批，将 `select`/`input`/`editor` 映射为结构化表单追问（`elicitation`），将 `notify` 映射为通知事件。
- **CLI 与数据迁移契约**：支持 `--version` 与 `--data-migration <dir>`（向 `stdout` 输出单行 `MigrationReport` JSON 并退出 `0`），关闭时先优雅关闭 `stdin`，超时后安全清理子进程树。

## 上游 CLI 兼容性与软告警策略

- **目标与协议**：`pi-cli` / `pi-rpc-jsonl-v1`
- **已验证版本**：`1.12.0`（已测范围：`>=1.12.0, <1.13.0`）
- **兼容策略（`warn-on-untested`，永不阻塞）**：通过 `<command> --version` 探测上游版本（按可执行路径缓存）。范围内保持静默；超出范围时仅向 `stderr` 记录告警并发送 `Notice { level: "warn" }`，绝不拒绝或中断会话。

## 模块结构

| 路径 | 职责 |
| --- | --- |
| `manifest.json` / `config.json` | 插件清单、上游兼容性声明、能力声明、配置 Schema 与默认配置 |
| `src/main.rs` / `src/migration.rs` | CLI 入口分流（运行态 stdio、`--version` 与 `--data-migration`） |
| `src/protocol.rs` | 中央插件协议 v1 类型与严格 NDJSON 帧编解码 |
| `src/compat.rs` | 上游 Pi CLI 版本范围单一事实源与软告警判定 |
| `src/config.rs` | 插件配置强类型解析、托管会话路径构造、环境变量合并与 CLI 参数生成 |
| `src/process.rs` | 跨平台命令解析（含 Windows `.cmd`/`.bat`）、严格 LF 帧读取与进程树安全清理 |
| `src/pi_wire.rs` | Pi `pi --mode rpc` 命令、响应、事件与扩展 UI 线格式类型 |
| `src/options.rs` | 动态模型/思考强度选项构造、跨提供商模型解析与 `--list-models` 回退解析 |
| `src/mapper.rs` | 内容块、流式文本/思考/工具输出、用量与终止原因纯函数映射 |
| `src/extension_ui.rs` | Pi `extension_ui_request`/`extension_ui_response` 权限与追问纯函数映射 |
| `src/runtime.rs` / `src/session_actor.rs` | 常驻宿主调度循环、轻量选项探测与每会话独立异步 Actor |

## 本地验证

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```
