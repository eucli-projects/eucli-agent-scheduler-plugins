> 归属：[仓库总入口](../../README.md)

# `codex` — Codex Native App-Server Plugin

First-party standalone plugin for `eucli-agent-scheduler` (Central Plugin Protocol v1) speaking directly to the native `codex app-server` JSON-RPC v2 stdio protocol with zero third-party translation layer and zero shared code outside this crate.

## Directory Layout

```text
plugins/codex/
├── Cargo.toml
├── Cargo.lock
├── manifest.json
├── config.json
├── README.md
├── src/
│   ├── main.rs                       # CLI entry (--data-migration vs stdio NDJSON host loop)
│   ├── lib.rs                        # Crate module exports
│   ├── protocol.rs                   # Standalone Central Plugin Protocol v1 wire types & NDJSON framing
│   ├── migration.rs                  # Idempotent --data-migration <dir> handler
│   ├── compat.rs                     # Upstream Codex CLI version compatibility range & soft warning check
│   ├── config.rs                     # Config parsing, validation, defaults & option resolution
│   ├── process.rs                    # Cross-platform PATH/PATHEXT command resolver & subprocess launcher
│   ├── rpc.rs                        # Codex JSON-RPC stdio client (optional jsonrpc field, id matching, notifications)
│   ├── options.rs                    # Model/effort/policy option discovery, multimodal input & sandbox policy encoding
│   ├── mapper.rs                     # Pure Codex server notification -> Central Protocol event/plan/usage mapper
│   ├── approval.rs                   # Codex command/file/permissions approval request & response codec
│   ├── elicitation.rs                # Codex tool user-input & MCP JSON Schema elicitation codec
│   ├── interactive.rs                # Unified Codex bidirectional server-request router
│   ├── session.rs                    # Isolated per-session Codex app-server runtime (turns, steer, interrupt, approvals)
│   ├── runtime.rs                    # Resident host NDJSON dispatcher for concurrent sessions & option probing
│   └── bin/
│       └── mock_codex_app_server.rs  # Standalone offline mock Codex app-server for end-to-end tests
└── tests/
    └── integration.rs                # Full subprocess integration test suite
```

## Configuration (`config.json` / `pluginConfig`)

```json
{
  "command": "codex",
  "extraArgs": [],
  "defaultModel": "",
  "defaultEffort": "",
  "approvalPolicy": "on-request",
  "sandboxMode": "workspace-write",
  "configOverrides": {},
  "env": {}
}
```

- `command`: Codex executable name or path (resolves `PATH` + `PATHEXT` on Windows, launching `.cmd`/`.bat` shims via `cmd.exe /d /c`).
- `extraArgs`: Extra CLI flags appended after `app-server`.
- `defaultModel` / `defaultEffort`: Default model and reasoning effort when not explicitly set in `session_open.options`.
- `approvalPolicy`: Default Codex approval policy (`untrusted`, `on-failure`, `on-request`, `never`, or empty).
- `sandboxMode`: Default Codex sandbox mode (`read-only`, `workspace-write`, `danger-full-access`, or empty).
- `configOverrides`: JSON object forwarded as `config` overrides in `thread/start` and `thread/resume`.
- `env`: Extra environment variables injected into spawned `codex app-server` subprocesses (overridden by `session_open.env`).

## Supported Capabilities

- **Lifecycle**: `--data-migration <dir>`, `hello`/`ready`, `ping`/`pong`, `stop`/`stopped`, isolated per-session `codex app-server` subprocesses.
- **Dynamic Option Discovery**: `session_options` probes `initialize` + `initialized` + `model/list` (resilient to interleaved notifications and omitted `"jsonrpc"` headers) and exposes `model`, `effort`, `approval_policy`, and `sandbox`.
- **Session Open & Resume**: `thread/start` (`new`) and `thread/resume` (`resume`) with `cwd`, `model`, `approvalPolicy`, `sandbox`, and `config` overrides.
- **Multimodal Turns & Streaming**: `turn/start` with `text`, `image` (`data:<mime>;base64,...`), and `resource` blocks; streams assistant deltas, reasoning deltas, tool lifecycle & output, plans, token usage, notices, and errors.
- **Native Steering & Interruption**: `steer` invokes native `turn/steer` with active `expectedTurnId`; `cancel` invokes `turn/interrupt`.
- **Bidirectional Approvals & Elicitations**: Full support for `item/commandExecution/requestApproval`, `item/fileChange/requestApproval`, `item/permissions/requestApproval`, `item/tool/requestUserInput`, and `mcpServer/elicitation/request`.

## Upstream Compatibility & Soft-Warning Policy

- **Target**: `codex-cli` (`codex-app-server-v2`)
- **Verified Version**: `0.172.0`
- **Tested Range**: `>=0.172.0, <0.173.0`
- **Policy**: `warn-on-untested` (never blocks execution)

On session handshake (`initialize`), the plugin parses the upstream Codex version from `result.userAgent`. Versions inside `>=0.172.0, <0.173.0` run silently. Versions outside the tested range (older or newer) log a warning to `stderr` and emit a non-blocking `Notice` event (`level: "warn"`) immediately after `session_opened` while allowing the session and turns to continue normally. Unparseable `userAgent` values log a concise diagnostic on `stderr` and never fail the session.

## Build & Verification

```powershell
cargo fmt --all -- --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```
