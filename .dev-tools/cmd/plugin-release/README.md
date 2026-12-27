> 归属：[仓库总入口](../../../README.md)

# 插件云端发布驱动 (`plugin-release`)

零第三方依赖纯 Node.js（ESM）仓内 Layer-2 轻量发布驱动，负责消费 `plugin-ops emit-specs` 生成的声明式规格文件，并动态加载 Layer-1 纯核心发布引擎（`eucli-projects/release-workflows`）执行全部发布事务。

## 核心职责

- **离线校验前置**：触网前调用 Layer-1 原语核对每个插件的 `<tag>-SHA256SUMS.txt` 与多平台 `.zip` 产物一致性，失败即止。
- **单插件模式（`--plugin <id>`）**：严格将目标插件委派给 Layer-1 `publishRelease`，未启用 `--force` 时对同版本或降级快速失败。
- **批量模式（不传 `--plugin`）**：
  - `--dry-run` 或 `--force`：对全部插件依次调用 Layer-1 `publishRelease`；
  - 正式非强制模式：先经 Layer-1 读取远端 `registry/index.json` 预检全部插件，对已发布的未变动版本打印明确跳过日志，对新增或升级版本逐一原子发布（含 `409` 乐观锁重试、中途回滚与发布后远端索引/下载复核），发现任一插件版本回退则在发布前立即快速失败。

## 常用命令

```text
node .dev-tools/cmd/plugin-release/run.mjs --core ../release-workflows --specs-dir <dir> --dry-run --json
node --test .dev-tools/cmd/plugin-release/run.test.mjs
```
