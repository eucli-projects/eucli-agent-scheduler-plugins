> 归属：[仓库总入口](../../README.md)

# `eucli-box` — Eucli Box 原生直连插件

`eucli-agent-scheduler` 官方独立插件（中央插件协议 `protocolVersion = 1`，零共享底座），直接通过 `eucli-box` 常驻服务的原生 HTTP 与 WebSocket 网关接口通信，无需经过 ACP 中转层。

## 核心能力

- **原生领域直连**：直接映射 `eucli-box` 的角色（roles）、模型组（model groups）、提供方（providers）、工作区（workspaces）、持久化会话、`/api/runs`、`/ws/events`、图片 `dataUrl` 附件与 `/api/tool-confirmations` 工具确认协议。
- **零隐式宿主扫描**：默认 `config.json` 仅预填常规本地网关地址 `boxUrl`（`http://127.0.0.1:8765`），鉴权字段 `boxApiKey` 保持显式为空；未配置 `boxApiKey` 或显式清空 `boxUrl` 时直接快速失败并输出明确诊断信息。
- **原生会话保留**：`session_open`（`new` / `resume`）将 `externalSessionId` 直接对应 `eucli-box` 原生会话 ID；`session_close` 仅断开 WebSocket 订阅，不删除服务端持久化历史。
- **动态选项探测（`session_options`）**：
  - `role`（`category: "mode"`）：动态拉取 `GET /api/roles`
  - `model`（`category: "model"`）：动态拉取 `GET /api/model-groups` 与 `GET /api/providers`
  - `thought_level`（`category: "effort"`）：`auto` / `low` / `medium` / `high` / `xhigh` / `max`
  - `permission_mode`（`category: "other"`）：`strict` / `standard` / `auto`
- **生命周期与交互**：支持幂等 `--data-migration <data_dir>`、`hello` / `ready`、`ping` / `pong`、`prompt`（文本与多模态图片、流式输出/思考/工具/用量/权限确认）、`cancel`、`session_close` 与 `stop`；`steer` 显式返回 `rejected`（`capabilities.steering = false`）。

## 上游协议兼容声明（`upstreamCompatibility`）

- **声明基线**：`manifest.json` 声明 `target = "eucli-box"`、`protocol = "eucli-box-gateway-http-ws-v1"`、`verifiedVersion = "0.1.0"`、`testedRange = ">=0.1.0, <1.0.0"`、`policy = "warn-on-untested"`。
- **运行态软告警（永不阻断）**：会话打开时检查响应头 `x-eucli-box-version` 及 `/api/capabilities`、`/health`（回退 `/api/v1/health`）返回的 `version` 字段；若检测到版本号超出 `>=0.1.0, <1.0.0`（如 `1.0.0` / `2.0.0`），插件**绝不阻断会话**，而是向 `stderr` 记录告警并在 `session_opened` 后立即发出一条 `notice`（`level = "warn"`）提示已进入尽力兼容模式。

## 配置项（`config.json` / `pluginConfig`）

| 字段 | 类型 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `boxUrl` | `string` | `"http://127.0.0.1:8765"` | 运行中的 `eucli-box` 网关基础 HTTP(S) 地址（默认 `http://127.0.0.1:8765`） |
| `boxApiKey` | `string` | `""` | `eucli-box` 网关鉴权使用的 Bearer API Key |
| `defaultRoleId` | `string` | `""` | 会话未显式指定角色时的可选回退角色 ID |
| `requestTimeoutSecs` | `integer` | `30` | `eucli-box` HTTP 控制请求的超时秒数（范围 `1..=600`） |

## 本地构建与验证

在 `plugins/eucli-box/` 目录下执行：

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked --release
```
