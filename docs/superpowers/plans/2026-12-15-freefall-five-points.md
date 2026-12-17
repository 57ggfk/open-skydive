# Freefall 五点借鉴在 M0 的落点

本文件只记录「借鉴了什么、落在哪个文件、怎么验证」，不复制第三方源码。Freefall 仅做过只读源码审查，未在本机运行。

## 1. 只发变化帧（变化门控）

- 落点：`crates/open-skydive/src/frame.rs`
- 做法：`FrameService::ingest` 用 `changed_ratio` 比较上一帧与新帧，低于 `0.005` 的帧直接返回 `Ok(None)`，不编码、不入环；距上一个关键帧超过 `KEYFRAME_FALLBACK_MS`（2000ms）时强制补一个关键帧，保证链路可恢复。环形缓冲上限 `DEFAULT_CAPACITY = 8`，超出时丢最旧帧并累计 `dropped`。
- 验证：
  - `cargo test --test core unchanged_frames_are_gated_with_keyframe_fallback`：相同画面的第二次 ingest 返回 `None`，2000ms 后回退补帧。
  - `cargo test --test core ring_is_bounded_and_sequence_monotonic`：12 帧后缓冲只剩 8 帧、`dropped = 4`、序号单调。
  - `cargo test --test machine_acceptance -- --ignored --nocapture` 中 `real_frame_coordinates_resolve_onto_the_source_display` 证明真机首帧仍被编码。

## 2. 会话打开即具备驱动能力，授权在对话里完成

- 落点：`crates/open-skydive/src/security.rs`（`Gate::enable_agent_drive`）、`crates/open-skydive/src/daemon.rs`（`session_open` / `session_configure` / `session_status`）、`crates/open-skydive/src/session.rs`（`SessionPolicy`）
- 做法（2026-12-17 新口径）：`session_open` 直接把会话置为 `ACTIVE` 并开放驱动能力，不弹授权卡、没有倒计时、不等待任何真人点击。授权在 agent 与用户的自然语言对话里完成：agent 用 `sessionMode`（`unattended` / `key_steps`）声明本次会话模式，用 `userConfirmation` 记录已获得的确认，`session_status` 可查到模式与确认记录。这些是元数据记录，不是授权闸门。
- 签名租约仍然有效：注入器只接受 `Gate` 签发的动作令牌。
- 验证：
  - `cargo test --test agent_drive agent_opened_session_drives_without_a_human_interface_approval`：agent 打开的会话直接可驱动，动作既不返回 `E_DRY_RUN` 也不返回 `E_CONFIRM_REQUIRED`。
  - `cargo test --test session_policy`：模式与确认记录有界、非法输入被拒绝。
  - 真机：自启守护进程后 `session_open` 返回 `state=ACTIVE`、`driveEnabled=true`，无授权卡或倒计时；`session_status` 返回 `sessionMode` 与 `confirmations`。

## 3. 动作执行前重新核对目标，变了就拒绝

- 落点：`crates/open-skydive/src/action.rs`（`ActionQueue::execute` 的 `FRESHNESS_CHECK`）、`crates/open-skydive/src/daemon.rs`（`resample_after_consent`）、`crates/open-skydive/src/frame.rs`（`resolve`）、`crates/open-skydive/src/windows/uia.rs`（`resolve`）
- 做法：两层复核。
  - 像素层：点击带 `frameId/baseSeq`，执行前重新采样；`FrameService::resolve` 在帧过期（`FRAME_TTL_MS`）、序号差超过 `MAX_SEQ_GAP`、或与最新帧差异超过 `MAX_CHANGED_RATIO` 时返回 `E_FRAME_EXPIRED`；动作提交前由 `daemon.rs` 重新采样一次当前画面，画面变了就拒绝。
  - 语义层：`uia::resolve` 重新解析元素，元素引用过期（`MAX_ELEMENT_AGE_MS`）、角色或名称变化、矩形移动、属主进程提权时分别返回 `E_ELEMENT_STALE` / `E_ELEVATED_TARGET`。
- 验证：
  - `cargo test --test core stale_changed_frame_is_rejected`：画面变化时返回 `E_FRAME_EXPIRED`。
  - `cargo test --test core stale_changed_frame_is_rejected`、`cargo test --test contracts stale_base_seq_is_rejected_before_executor`。
  - `cargo test action::tests::stale_action_never_reaches_injector`：过期动作的注入器调用次数为 0。

## 4. 真人键鼠输入默认不暂停（可显式开启）

- 落点：`crates/open-skydive/src/windows/watcher.rs`（`mouse_hook` / `keyboard_hook` / `record`）、`crates/open-skydive/src/security.rs`（`Gate::on_input`）
- 做法（2026-12-17 新口径）：低层钩子仍用 `MSLLHF_INJECTED` / `LLKHF_INJECTED` 与 `INJECT_TAG`（`dwExtraInfo`）区分注入事件。真人输入默认不再暂停会话——`Gate::on_input` 在未显式开启 `pauseOnHumanInput` 时直接返回 `false`，会话保持 `ACTIVE`。显式开启后，非注入事件才触发暂停：epoch 递增、`drive_enabled = false`，并在钩子回调里同步释放注入器仍按住的键。人随时可以点状态框上的暂停或终止按钮，agent 也可以用 `session_control` 暂停或终止。注入路径每个事件前都 `revalidate`。
- 验证：
  - 真机：`cargo test --test machine_acceptance -- --ignored --nocapture --test-threads=1` 中 `injected_input_is_never_classified_as_human` 输出 `injected event classified as: Some(Injected)`，且 `taken_over == false`、epoch 未推进（已实测通过）。
  - `cargo test --test agent_drive physical_input_does_not_pause_by_default`：默认不暂停；显式开启后暂停。
  - 真机：真实鼠标事件点状态框暂停按钮后 `session_status` 返回 `state=PAUSED`、`stopReason=hud_pause`；agent 调 `session_control(terminate)` 后返回 `state=TERMINATED`、`stopReason=agent_terminate`。

## 5. 审计不落盘画面，默认不记录键入的文本

- 落点：`crates/open-skydive/src/action.rs`（`AuditEntry` / `AuditLog` / `transition`）、`crates/open-skydive/src/daemon.rs`（动作 details 文案）、`crates/open-skydive/src/frame.rs`（`raw_rgba` 标 `#[serde(skip)]`）
- 做法：`AuditEntry` 只有 `seq / at_mono_ms / action_id / state / outcome / frame_seq / epoch` 八个元数据字段，没有任何像素或文本字段。动作 details 对 `screen_type` 只写「UTF-16 单元数（文本隐藏）」，对 a11y_set_value 只写长度。帧的原始像素标了 `#[serde(skip)]`，画面只存在于内存环形缓冲。
- 验证：
  - `cargo test --test contracts audit_contains_metadata_not_typed_text`。
  - `cargo test action::tests::audit_from_real_action_omits_text`：真实动作的审计流不含测试文本，但含 `EXECUTING` / `DONE`。
  - `cargo test --test regressions screen_grab_result_carries_image_bytes_exactly_once`：图像字节在工具结果里只出现一次，且不进 `structuredContent`。
  - 落盘检查：仓库内图像文件数为 0（排除 `target/`），`%TEMP%` 无新增图像文件。

## 运行态可视化（2026-12-17 新增要求）

- 落点：`crates/open-skydive/src/windows/hud.rs`（`RuntimeHud`）、`crates/open-skydive/src/visual.rs`（`HudState` / `control_at` / `border_color`）。
- 做法：驱动期间显示持续动画的屏幕边框（每显示器四条点击穿透的分层窗口）、独立的 AI 指针图标（指示位置与点击动作，不移动用户硬件指针）、顶部灵动岛状态框（文案可由 agent 随时更新，带暂停与终止按钮）。所有 HUD 窗口默认排除在采集帧之外；`screen_grab(includeOverlay=true)` 仅在当次调用内包含，抓完立即恢复排除。
- 验证：`cargo test --test visual_state`（文案有界且更新原子、按钮命中区域不重叠、边框配色随时间变化）；真机两张抓屏对比（默认不含 HUD / 显式包含 HUD）。
