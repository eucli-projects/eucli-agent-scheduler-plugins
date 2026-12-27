> 归属：[文档总索引](./README.md)

# 测试与验证说明

本仓库叠加 `eucli-test-base@0.8.0` 统一工程治理底座，采用「零依赖 Go 验证底座 + 独立 Rust 插件验证插槽」双层结构，保障所有插件与仓库治理规则在本地与云端双平台一致通过。

## 验证分层

1. **仓库治理静态门禁（`verify-static`）**：统一执行 `edm --strict` 文档体检、`gitleaks` 脱敏密钥扫描、`.dev-tools` Go 静态 Lint、单一事实源校验、多栈 Rust `Cargo.toml` Lint 基线核对（`LINT-09`）、硬编码超时扫描（`AP-01`），以及测试体系元自检（`ISO-02`、`SIZE-01`、`CI-01`/`CI-02` 与模板印记）。
2. **全插件代码内测与协议回归（`verify-unit`）**：并行覆盖 `.dev-tools` Go 工具单测（含 `plugin-ops emit-specs` 规格与 Schema 校验）、`plugin-release` Node.js 发布驱动单测及真实 Layer-1 `release-workflows` 集成测试，并对 `plugins/` 下每款独立插件分别运行 `cargo fmt --check`、`cargo clippy --locked --all-targets -- -D warnings` 与 `cargo test --locked`，通过内置 Mock 下游探针端到端覆盖中央协议握手、会话恢复、多模态图片输入、权限审批、追问交互、取消/打断与 `--data-migration`。
3. **实例级验证与云端 CI（`verify-instances` / `verify-all`）**：默认经 `ci-route` 路由至双平台云端 CI（`ubuntu-latest` + `windows-latest`），同时保留 `verify-all-local` 本机离线兜底。

## 人工复核清单（非机械项）

以下软性工程判断须在评审与发版前人工复核：

- 各插件映射的原厂协议字段与真实下游最新 CLI 行为保持一致；
- 打包后的离线 ZIP 可在真实运行中的 `eucli-agent-scheduler` 上完成离线导入、探活与只读选项探测（不消耗真实大模型额度）；
- 文档措辞简洁准确，合并同步锚点的分支时采用普通合并（禁止 squash/rebase）。
