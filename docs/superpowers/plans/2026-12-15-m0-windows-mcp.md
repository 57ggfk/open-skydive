# M0 Windows + MCP Implementation Plan

> **For agentic workers:** Implement task-by-task in this worktree; keep each layer independently testable.
>
> 授权口径（2026-12-17 用户新决定，取代旧口径）：会话由 agent 打开即具备驱动能力，界面上不再出现授权卡、倒计时或任何要求真人点击的确认环节；授权在 agent 与用户的自然语言对话里完成，由 agent 决定本次是全程无人确认还是关键步骤需人工确认，产品只记录会话模式与已获得的确认（`session_open` / `session_configure` / `session_status`）。
> 仍然有效的约束：签名租约（HMAC-SHA256，绑定动作哈希 + epoch + 过期时间）；提权目标 fail-closed；密码框永不驱动；屏幕内容是不可信数据；真人键鼠输入默认不暂停会话（仅显式 `pauseOnHumanInput` 时暂停）。
> 可视化要求（必须随驱动一起出现）：接管时显示持续动画的屏幕边框、指示 AI 指针位置与点击动作的自定义鼠标图标、以及可随时更新文案的灵动岛状态框；状态框上有人可点击的暂停与终止按钮，agent 也能通过工具暂停或终止；抓屏默认不包含自身可视化，仅在每次显式开启 `includeOverlay` 时包含。

**Goal:** Deliver the approved M0 Windows-only Rust daemon, local IPC, thin MCP stdio shim, screen/frame and secure action foundations, and the explicitly scoped MCP tool set.

**Architecture:** One Cargo workspace with a core library for platform-neutral coordinates, frame service, audit, lease/action state, schemas, and MCP protocol; one executable supplies daemon and stdio-shim modes. Windows-specific APIs are isolated under the platform adapter and exposed through six L0 traits. A session opened by the agent is drive-capable immediately: no interface card, countdown or physical approval is involved. Authorization is agreed in the conversation between agent and user and recorded as session mode plus obtained confirmations; the runtime shows an animated border, an AI pointer and a status island with pause and stop buttons.

**Tech Stack:** Current stable Rust; Tokio; serde/serde_json; HMAC-SHA256 signed leases; Windows API bindings for WGC, SendInput, UI Automation, layered overlay, low-level input hooks, DPI awareness.

## Global Constraints

- All M0 code remains only on branch feat/auto-20261215-f64639c5 in the provided worktree; do not push, merge, open PR/MR, or tag.
- No model/provider names, endpoints, URLs, credentials, pricing, or SDKs in repository files.
- Screen frames remain in memory only; audit records metadata only and omits typed text by default.
- Semantic absence is R2/fail-closed. Authorization comes from the agent-user conversation and is recorded as session mode plus confirmations; no interface consent is requested.
- Coordinates crossing layers must carry an explicit coordinate-space tag, dpiScale, and displayId; platform handles stay within the Windows adapter.
- Frame service gates output on visual change, checks freshness immediately before execution, and serializes actions through one executor. Drive starts with session_open; pause is resumable by the agent tool or the status-island button, and terminate is final.
- Every exposed MCP tool description contains the seven exact English headings; described error codes must be implemented.

---

## Planned Files

- Cargo.toml — workspace and shared lint policy.
- crates/open-skydive-core/Cargo.toml; src/lib.rs — platform-neutral library.
- crates/open-skydive-core/src/{types,platform,frame,security,action,audit,mcp,tools,ipc}.rs — explicit ownership boundaries.
- crates/open-skydive/Cargo.toml; src/main.rs — daemon and MCP stdio process entrypoints.
- crates/open-skydive-windows/Cargo.toml; src/lib.rs and focused adapter modules — L0 Windows bindings only.
- crates/open-skydive-core/tests/ — contract, state-machine, frame privacy, MCP metadata assertions.
- README.md — update status honestly after implementation; preserve license link and non-affiliation statement.

## Tasks

### Task 1 — Workspace and neutral contracts

Create the workspace/crates and platform-neutral types: tagged coordinates, display id/scale, opaque window/element refs, frame metadata, error enum, and six adapter traits. Add tests that reject untagged coordinates and ensure platform handles are absent from upper-layer public structs. Verify cargo test -p open-skydive-core.

### Task 2 — Frame encoder/service and metadata audit

Implement in-memory bounded ring (8 frames), monotonic sequence, frame hash, change gate (no push when unchanged), keyframe fallback, latest, since, and stable wait. Avoid image persistence and payload logging. Add tests for bounded eviction, sequence, unchanged-frame suppression, keyframe fallback, stable wait, and audit serialization without frame bytes or typed text.

### Task 3 — Gate, leases, and serialized action state machine

Implement HMAC-signed action tokens bound to action hash + epoch + expiry; an agent-opened session is drive-capable from session_open; pause and terminate increment epoch and invalidate leases, and resume is allowed only from PAUSED. Implement serial queue with QUEUED/GATED/CONFIRMING/CONFIRMED/FRESHNESS_CHECK/EXECUTING/VERIFYING/DONE plus DENIED/STALE_REFUSED/FAILED/UNCERTAIN/ABORTED. Recheck baseSeq/snapshot epoch immediately before dispatch; missing semantic role is R2. Tests must prove stale rejection, replay rejection, serialized dispatch, that an agent session drives without any interface approval, that injected input is never treated as human, that pause resumes only from PAUSED, and no sensitive payload in audit.

### Task 4 — MCP schemas, seven-part English descriptions, and stdio transport

Define exactly the requested tools: screen_grab, screen_wait_stable, a11y_snapshot, a11y_invoke, a11y_set_value, screen_click, screen_type, screen_key, session_open, session_status, session_close, action_status, path_capabilities. Each description has WHEN TO USE / WHEN NOT TO USE / LATENCY / COST / FAILURE MODES / LIMITS / REQUIRES in order. Dispatch through JSON-RPC MCP over stdio, and use the IPC client to forward calls; shim contains no business logic. Assert headings/order, unique names, and described error-code subset against the actual enum. Implement protocol initialize/list/call smoke tests.

### Task 5 — Local IPC and daemon lifecycle

Implement Windows named-pipe IPC with an OS-local authenticated endpoint and a loopback-only fallback only if named-pipe API binding is unavailable; no public listener. Daemon owns shared state and one action executor; shim connects, forwards protocol messages, and exits with agent stdin. Add framing, malformed input, disconnect, and concurrency tests.

### Task 6 — Windows L0 adapters and explicit DPI declaration

Implement six Windows adapter interfaces: WGC single-frame capture, SendInput with UIA target validation, layered/topmost native overlay with the runtime HUD (animated border, AI pointer, status island with pause and stop) excluded from capture by default, UIA tree snapshot/invoke/value set, low-level keyboard/mouse hooks distinguishing injected flags, and fixed runtime permission state. Declare PerMonitorV2 before window creation. Keep all Windows types within this crate. Fail closed for unavailable/unsupported capture, unresolvable semantics, elevated targets, or unknown input origin. Add Windows-only compile checks and platform contract tests.

### Task 7 — Integration validation and operator documentation

Build daemon + shim; create a minimal stdio MCP client test that opens a harmless app, invokes a harmless button, and types a non-sensitive marker with no interface authorization step. Check no new frame files are produced; audit has no pixels or typed text. Check that injected events are never classified as human, that physical input pauses only when pauseOnHumanInput is set, and that the status-island buttons and session_control change session state. Take two HUD samples inside one session to prove the border animation advances, and capture one frame pair (default excluded versus includeOverlay) as evidence. Verify resolved click position on an actual 125%/150% display; if no such display or safe test target is available, report as unverified, never simulate the evidence. Run cargo fmt --check, cargo build, cargo test, and cargo clippy -- -D warnings.

## Scope notes

HTTP adapter, model integration, persistent screen capture, audit persistence, broad GUI shell, and non-Windows adapters are excluded. Physical input is distinguished from injected input by the platform flags; an unknown origin is treated as human. A session never waits on an interface confirmation.
