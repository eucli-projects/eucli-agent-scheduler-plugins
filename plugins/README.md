> 归属：[仓库总入口](../README.md)

# 官方独立插件目录

本目录下每个子目录均为完全独立的 Rust Cargo 插件包（零共享源码、独立 `Cargo.lock`），均实现 `eucli-agent-scheduler` 中央插件协议（`protocolVersion = 1`）与 `--data-migration` 契约。

## 插件列表

| 插件目录 | 对接协议 | 适用场景 |
| --- | --- | --- |
| [Antigravity 原生插件 (`antigravity`)](antigravity/README.md) | 原厂原生 `agy acp --stdio` + `agy models` + `_meta.antigravity` | 直连反重力 CLI 与专属扩展能力 |
| [Codex 原生插件 (`codex`)](codex/README.md) | 原厂原生 `codex app-server` JSON-RPC v2 stdio | 直连 Codex 线程、原生中途干预、审批与追问 |
| [Claude Code 原生插件 (`claude-code`)](claude-code/README.md) | 原厂原生 `claude -p` 双向 `stream-json` 与控制协议 | 直连 Claude Code 流式增量、工具审批、追问与会话恢复 |
| [通用 ACP 桥接插件 (`generic-acp`)](generic-acp/README.md) | 标准 ACP v1 stdio 协议 | 通用承接任意支持标准 ACP v1 的外部 Agent |
| [Eucli Box 原生直连插件 (`eucli-box`)](eucli-box/README.md) | 原厂原生 HTTP / WebSocket 网关协议 | 直连运行中的 Eucli Box 守护进程与多角色目录 |
| [OpenCode 原生插件 (`opencode`)](opencode/README.md) | 原厂原生 `opencode acp` + `opencode models` | 直连 OpenCode 原厂 ACP v1、实时模型探测与主代理热切 |
| [Pi 原生插件 (`pi`)](pi/README.md) | 原厂原生 `pi --mode rpc` 双向 JSONL 协议 | 直连 Pi 托管 JSONL 会话、流式输出、中途干预与扩展 UI |
