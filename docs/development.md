> 归属：[文档总索引](./README.md)

# 开发与打包指南

本仓库是 `eucli-agent-scheduler` 的官方独立插件仓，所有插件严格物理隔离在 `plugins/<plugin-id>/` 下，彼此零共享源码、零调度器内核源码依赖，通过中央插件协议（`protocolVersion = 1`）与调度器服务端解耦协作。

## 仓库分区

| 路径 | 职责边界 |
| --- | --- |
| `README.md` | 仓库唯一总入口：说明定位、核心边界，并提供一跳直达全仓文档与插件的总目录 |
| `plugins/` | 官方独立插件区：每个子目录均为独立 Rust Cargo 包，自带完整协议实现、清单、配置模板、测试与说明文档 |
| `registry/` | 同仓自托管静态商店索引区：维护 `registry/index.json`（`schemaVersion = 1`），仅由 Layer-1 发布核心通过乐观锁 API 原子更新 |
| `docs/` | 对外专题文档区：存放随源码公开的开发、打包与验证说明，入口为大写 `README.md` |
| `.dev-tools/` | 仓库级开发与治理工具物理隔离区：包含独立 Go 模块与仓内轻量 Layer-2 发布驱动，禁止任何插件源码导入 |
| `.github/workflows/` | 云端自动化工作流区：`doc-check.yml` 负责纯文档秒级门禁，`ci.yml` 负责全量双平台验证，`release-plugin.yml` 负责三平台手动构建并经 Layer-1 核心发布 |
| `eucli-run.json` | 仓库统一动作编排入口：收口底座治理原子与全插件静态检查、单测与打包动作 |
| `eucli-templates.json` | 模板版本印记清单：记录本仓对齐的 `eucli-repo-base` 与 `eucli-test-base` 版本号 |

## 独立插件硬约束

1. **零共享隔离（`ISO-02`）**：`plugins/<id>/` 下每个插件必须拥有自己的 `Cargo.toml` 与 `Cargo.lock`，严禁使用根级 workspace 或跨插件相对路径依赖。
2. **严格 Lint 基线（`LINT-09`）**：每个插件的 `Cargo.toml` 必须声明 `[lints.clippy]`，将 `dbg_macro`、`todo`、`unimplemented`、`complexity`、`cognitive_complexity` 均设为 `deny`。
3. **单文件体量红线（`SIZE-01`）**：单个生产源码文件不得超过 1000 行，单个测试文件不得超过 1500 行。
4. **中央插件协议与迁移契约**：
   - 支持 `--data-migration <plugin-data-dir>`，向 stdout 输出单行 JSON 结果并退出 `0`；
   - 运行态通过 stdio NDJSON 执行 `protocolVersion = 1` 握手（`hello` / `ready`）、心跳、会话开关、轮次执行、权限/追问回调与优雅停机；人类可读日志一律写入 `stderr`。
5. **离线包与单仓物理两层（逻辑三层）云端发布**：
   - 每个插件发布 ZIP 根目录包含 `manifest.json`、`config.json` 与对应平台可执行文件（`bin/<binary>`），可直接通过 `eucli-as plugin import <zip>` 离线导入调度器；
   - 本仓全部官方插件天然集中在单一仓库，采用**单仓物理两层（逻辑三层）自包含云端发布架构**：
     - 逻辑 Layer-3（本仓业务产物）：`plugins/*` 独立插件与手动触发的 `.github/workflows/release-plugin.yml`（默认 `dry_run: true` 安全预演）；
     - 逻辑 Layer-2（折叠于 `.dev-tools/` 的仓内轻量领域适配层）：`plugin-ops` 在三平台（`windows-x86_64`、`linux-x86_64`、`linux-aarch64`）完成测试、构建、确定性打包及 `emit-specs` 生成每插件 `<tag>-SHA256SUMS.txt` 与声明式规格；`plugin-release` 负责离线校验和前置检查与单插件/批量策略编排；
     - 逻辑 Layer-1（直接检出并调用纯核心引擎 `eucli-projects/release-workflows`）：统一执行 SemVer 递增校验、GitHub Release 资产上传、乐观锁 API 更新同仓静态索引 `registry/index.json`（含 `409` 冲突重试）、失败自动回滚以及发布后远端索引与资产字节大小复核，全程零手搓 `gh release` 与裸推主干脚本。
