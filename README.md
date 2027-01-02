# eucli-agent-scheduler-plugins

`eucli-agent-scheduler` 官方独立 Agent 适配插件仓库（MIT 开源，全插件零共享底座，叠加 `eucli-repo-base@0.1.0` 与 `eucli-test-base@0.8.0` 工程治理底座）。

**核心边界**
- **每款插件彻底独立**：`plugins/` 下每个子目录均为独立的 Rust Cargo 包与可执行程序，不依赖调度器核心源码，也不与其他兄弟插件共享代码；各自独立实现中央插件协议（`protocolVersion = 1`）与 `--data-migration`。
- **原厂一手协议优先**：凡原厂原生内置 ACP 者直接走原厂 ACP（如反重力 `antigravity`）；原厂自带更完整一手结构化协议者直连原厂协议（如 `codex`、`claude-code`、`eucli-box`），避免无意义的第三方转译层；同时提供 `generic-acp` 承接其余通用 ACP Agent。

## 导航

### 一、官方独立插件（[插件总目录](plugins/README.md)）

| 插件 | 对接协议 | 说明 |
| --- | --- | --- |
| [Antigravity 原生插件 (`antigravity`)](plugins/antigravity/README.md) | `agy acp --stdio` + `agy models` | 反重力原厂 ACP 与 `_meta.antigravity` 扩展 |
| [Codex 原生插件 (`codex`)](plugins/codex/README.md) | `codex app-server` JSON-RPC v2 | Codex 线程、中途干预、审批、追问与动态模型发现 |
| [Claude Code 原生插件 (`claude-code`)](plugins/claude-code/README.md) | `claude -p` 双向 `stream-json` 与控制协议 | Claude Code 流式输出、工具审批、追问、恢复与中途注入 |
| [通用 ACP 桥接插件 (`generic-acp`)](plugins/generic-acp/README.md) | 标准 ACP v1 stdio | 通用承接任意标准 ACP v1 Agent |
| [Eucli Box 原生直连插件 (`eucli-box`)](plugins/eucli-box/README.md) | 原生 HTTP / WebSocket 网关 | 直连运行中的 Eucli Box 守护进程与多角色目录 |
| [OpenCode 原生插件 (`opencode`)](plugins/opencode/README.md) | `opencode acp` + `opencode models` | OpenCode 原厂 ACP v1 与实时模型探测、代理热切 |
| [Pi 原生插件 (`pi`)](plugins/pi/README.md) | `pi --mode rpc` JSONL | Pi 托管会话文件、热切模型/思考强度与扩展 UI 交互 |

### 二、产品与开发文档（[文档总索引](docs/README.md)）

| 文档 | 干嘛的 | 什么时候翻阅 |
| --- | --- | --- |
| [开发与打包指南](docs/development.md) | 独立插件目录规范、中央协议要点、本地编译打包与离线导入流程 | 新增、修改或打包任一官方插件时 |
| [测试与验证说明](docs/testing.md) | 仓库分层验证体系、Rust Clippy/测试入口与云端 CI 路由 | 本地自检、排障或扩展验证原子时 |

### 三、开发工具与治理底座（[开发工具总索引](.dev-tools/README.md)）

| 模块 / 工具 | 干嘛的 | 什么时候翻阅 |
| --- | --- | --- |
| [共享支撑底座 (`common/`)](.dev-tools/common/README.md) | 零依赖公共支撑：自隔离会话、进程树回收、哨兵目录、造数引擎与 CI 路由 | 维护或扩展仓库级验证原子时 |
| [跨平台动作执行器 (`run-actions`)](.dev-tools/cmd/run-actions/README.md) | 读取 `eucli-run.json` 顺序编排薄封装动作，防循环依赖并透传退出码 | 维护组合验证入口或排查动作调度时 |
| [插件检查与打包器 (`plugin-ops`)](.dev-tools/cmd/plugin-ops/README.md) | 批量执行全部独立 Rust 插件的格式检查、严格 Clippy、单测与确定性 ZIP 打包 | 验证全量插件或构建离线安装包时 |
| [云端 CI 路由器 (`ci-route`)](.dev-tools/cmd/ci-route/README.md) | 将 `verify-all` / `verify-instances` 默认路由云端 CI（跑完自动归档日志）并保留 `*-local` 兜底 | 排查云端验证路由或离线兜底时 |
| [云端日志滚动档案 (`ci-logs`)](.dev-tools/cmd/ci-logs/README.md) | 增量拉取最近 100 次云端测试与发版完整日志、作业耗时与汇总索引，自适应单仓/多分支空间落点并自带局部忽略 | 定期复盘云端耗时瓶颈、偶发抖动与历史失败根因时 |
| [测试数据生成器 (`eucli-testdata`)](.dev-tools/cmd/eucli-testdata/README.md) | **推荐日常开发与排障首选**：确定性外部目录测试数据生成器（`list` / `generate` / `clean`） | 日常开发、联调、压测与复现缺陷准备隔离数据时 |

### 四、独立验证原子

| 验证原子 | 干嘛的 | 覆盖边界 |
| --- | --- | --- |
| [静态文档体检 (`verify-doc-check`)](.dev-tools/cmd/verify-doc-check/README.md) | `edm` 严格一跳文档门禁与双项负向反证 | 死链、野文档、一跳深度与依赖锚点 |
| [静态密钥扫描 (`verify-secret-scan`)](.dev-tools/cmd/verify-secret-scan/README.md) | `gitleaks` 三模式脱敏扫描与陷阱负向反证 | 工作区、暂存区、全历史与官方规则继承 |
| [静态代码检查 (`verify-static-lint`)](.dev-tools/cmd/verify-static-lint/README.md) | 统一执行 `gofmt`、`go vet` 与 `golangci-lint` | `.dev-tools` Go 模块的编译与广义 Lint 基线 |
| [单一事实源基线 (`verify-ssot`)](.dev-tools/cmd/verify-ssot/README.md) | 核对根清单版本一致性与模板印记 | 多清单漂移拦截与定制引导 |
| [多栈 Lint 配置基线 (`verify-lint-baseline`)](.dev-tools/cmd/verify-lint-baseline/README.md) | 递归扫描并核对全部 Rust `Cargo.toml` 严格 Lint 基线（`LINT-09`） | 各独立插件 Clippy 复杂度与反敷衍配置防漂移 |
| [硬编码超时反模式基线 (`verify-timeout-baseline`)](.dev-tools/cmd/verify-timeout-baseline/README.md) | 全仓扫描非测试 Go 与 JS/TS 硬编码超时字面量（`AP-01`） | 硬编码超时拦截与活性管理引导 |
| [测试体系元自检 (`verify-test-system`)](.dev-tools/cmd/verify-test-system/README.md) | 校验仓库测试与治理体系全部硬性规范 | `ISO-02` 同级隔离、`SIZE-01`、`CI-01`/`CI-02` 与模板印记 |
| [隔离与进程树自检 (`verify-isolation`)](.dev-tools/cmd/verify-isolation/README.md) | 真实独立探针验证多实例隔离与进程树清零 | 并发、锁/端口冲突、优先级与零污染 |
| [测试数据基线与端到端验收 (`verify-testdata`)](.dev-tools/cmd/verify-testdata/README.md) | 通用基线 + 模板提示：校验 `eucli-testdata` 目录与全生命周期确定性契约，并提醒日常推荐用法及按仓接入业务主题 | `--static` 快速目录核验与模板提示接入 `verify-static`，全套确定性/防重追加/路径守卫/安全回收与零污染黑盒验收接入 `verify-instances-local` |
| [可复现构建验收 (`verify-repro-build`)](.dev-tools/cmd/verify-repro-build/README.md) | 双目录独立缓存核验产物逐字节一致 | 可复现构建校验与工作区零污染 |
| [性能基准验收 (`verify-benchmark`)](.dev-tools/cmd/verify-benchmark/README.md) | 预热加多轮采样的中位数/P95 性能门禁 | 绝对阈值与基线回归双重门禁 |

### 五、按仓定制占位入口

| 占位入口 | 对应场景 | 处理方式 |
| --- | --- | --- |
| [功能正确性 (`verify-functional`)](.dev-tools/cmd/verify-functional/README.md) | 插件中央协议与原厂协议映射契约验证 | 运行查看指引；按需替换为实测 |
| [数据迁移与恢复 (`verify-data-migration`)](.dev-tools/cmd/verify-data-migration/README.md) | 插件 `--data-migration` 跨版本升级与恢复 | 运行查看指引；按需替换为实测 |
| [子进程安全与进程树 (`verify-subprocess-safety`)](.dev-tools/cmd/verify-subprocess-safety/README.md) | 下游 Agent 子进程限流与进程树安全回收 | 运行查看指引；按需替换为实测 |
| [安全策略判定 (`verify-security-policy`)](.dev-tools/cmd/verify-security-policy/README.md) | 权限审批与沙盒安全边界判定 | 运行查看指引；按需替换为实测 |
| [云端构建缓存互通 (`verify-build-cache`)](.dev-tools/cmd/verify-build-cache/README.md) | Rust/Go 云端构建缓存互通策略核对 | 运行查看指引；按需落实 |
| [路径与文件名函数化归口 (`verify-path-centralization`)](.dev-tools/cmd/verify-path-centralization/README.md) | 插件运行态路径函数化归口（去硬拼接） | 运行查看指引；按需替换为实测 |
