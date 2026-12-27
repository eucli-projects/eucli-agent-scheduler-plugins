> 归属：[仓库总入口](../../../README.md)

# 插件统一检查与打包工具 (`plugin-ops`)

跨平台零依赖 Go 工具，自动发现 `plugins/*` 下的全部独立 Rust 插件包，并统一调度格式检查、严格 Clippy、单元测试以及确定性离线 ZIP 打包。

## 子命令

- `fmt-check`：对全部插件执行 `cargo fmt --all -- --check`
- `clippy`：对全部插件执行 `cargo clippy --locked --all-targets -- -D warnings`
- `test`：对全部插件执行 `cargo test --locked`
- `package`：以 `--release` 编译每个插件主二进制，校验 `manifest.json`、`upstreamCompatibility` 与 `config.json`，产出固定时间戳与固定顺序的离线安装包 ZIP 及 `SHA256SUMS.txt`
- `build-index`：聚合多平台离线 ZIP 产物，计算大小与 `SHA-256`，按 `eucli-agent-scheduler` 静态商店目录格式（`schemaVersion = 1`）保留全量历史并原子刷新 `registry/index.json`
