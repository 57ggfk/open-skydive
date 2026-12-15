# Freefall 五点借鉴在 M0 的落点

本文件只记录「借鉴了什么、落在哪个文件、怎么验证」，不复制第三方源码。Freefall 仅做过只读源码审查，未在本机运行。

## 1. 只发变化帧（变化门控）

- 落点：`crates/open-skydive/src/frame.rs`
- 做法：`FrameService::ingest` 用 `changed_ratio` 比较上一帧与新帧，低于 `0.005` 的帧直接返回 `Ok(None)`，不编码、不入环；距上一个关键帧超过 `KEYFRAME_FALLBACK_MS`（2000ms）时强制补一个关键帧，保证链路可恢复。环形缓冲上限 `DEFAULT_CAPACITY = 8`，超出时丢最旧帧并累计 `dropped`。
- 验证：
  - `cargo test --test core unchanged_frames_are_gated_with_keyframe_fallback`：相同画面的第二次 ingest 返回 `None`，2000ms 后回退补帧。
  - `cargo test --test core ring_is_bounded_and_sequence_monotonic`：12 帧后缓冲只剩 8 帧、`dropped = 4`、序号单调。
  - `cargo test --test machine_acceptance -- --ignored --nocapture` 中 `real_frame_coordinates_resolve_onto_the_source_display` 证明真机首帧仍被编码。

## 2. 默认干跑，实际操作需显式授权

- 落点：`crates/open-skydive/src/security.rs`（`Gate`）、`crates/open-skydive/src/daemon.rs`（`session_open`）、`crates/open-skydive/src/windows/overlay.rs`（`request_consent`）
- 做法：`Gate` 的 `drive_enabled` 默认 `false`；`session_open` 不带 `enableDrive=true` 时会话停在 `DRY_RUN`。带 `enableDrive=true` 时弹出本地覆盖层，只有真人在这张卡片的矩形内完成一次物理按下+抬起（`arm_consent` / `take_consent`，按卡片代次判定）才会授权；超时或点在外面一律拒绝（`E_CONFIRM_REQUIRED` / `E_CONFIRM_DENIED`）。`ConsentReceipt` 没有公开构造函数，调用方无法伪造。
- 验证：
  - `cargo test --test contracts actions_are_dry_run_until_authorized`：未授权时动作 `Denied` + `E_DRY_RUN`。
  - `cargo test --test core gate_defaults_to_dry_run_and_human_takeover_revokes_token`：默认 `drive_enabled() == false`。
  - 真机：`cargo test --test mcp_smoke -- --ignored --nocapture` 输出 `session_open: state="DRY_RUN" driveEnabled=false`、`dry-run screen_type refused="E_DRY_RUN"`。

## 3. 动作执行前重新核对目标，变了就拒绝

- 落点：`crates/open-skydive/src/action.rs`（`ActionQueue::execute` 的 `FRESHNESS_CHECK`）、`crates/open-skydive/src/daemon.rs`（`resample_after_consent`）、`crates/open-skydive/src/frame.rs`（`resolve`）、`crates/open-skydive/src/windows/uia.rs`（`resolve`）
- 做法：两层复核。
  - 像素层：点击带 `frameId/baseSeq`，执行前重新采样；`FrameService::resolve` 在帧过期（`FRAME_TTL_MS`）、序号差超过 `MAX_SEQ_GAP`、或与最新帧差异超过 `MAX_CHANGED_RATIO` 时返回 `E_FRAME_EXPIRED`；确认等待结束后由 `resample_after_consent` 再采样一次，画面变了就拒绝。
  - 语义层：`uia::resolve` 重新解析元素，元素引用过期（`MAX_ELEMENT_AGE_MS`）、角色或名称变化、矩形移动、属主进程提权时分别返回 `E_ELEMENT_STALE` / `E_ELEVATED_TARGET`。
- 验证：
  - `cargo test --test regressions consent_wait_resamples_before_dispatch`：画面变化时返回 `E_FRAME_EXPIRED`（该测试已通过注入缺陷验证会变红）。
  - `cargo test --test core stale_changed_frame_is_rejected`、`cargo test --test contracts stale_base_seq_is_rejected_before_executor`。
  - `cargo test action::tests::stale_action_never_reaches_injector`：过期动作的注入器调用次数为 0。

## 4. 真人键鼠输入即接管

- 落点：`crates/open-skydive/src/windows/watcher.rs`（`mouse_hook` / `keyboard_hook` / `record`）、`crates/open-skydive/src/security.rs`（`Gate::on_input`）
- 做法：低层钩子用 `MSLLHF_INJECTED` / `LLKHF_INJECTED` 与 `INJECT_TAG`（`dwExtraInfo`）区分注入事件。只有非注入事件才会调用 `Gate::on_input(InputOrigin::Human)`：epoch 递增、`taken_over = true`、`drive_enabled = false`，并在钩子回调里同步释放注入器仍按住的键。`Unknown` 来源按 fail-safe 处理为接管。注入路径每个事件前都 `revalidate`，接管发生后剩余序列立即中止。
- 验证：
  - 真机：`cargo test --test machine_acceptance -- --ignored --nocapture --test-threads=1` 中 `injected_input_is_never_classified_as_human` 输出 `injected event classified as: Some(Injected)`，且 `taken_over == false`、epoch 未推进（已实测通过）。
  - 真机：`human_input_takes_over_immediately` 需要真人移动鼠标后运行，验证 `taken_over == true`、epoch 推进、后续动作为 `Aborted` + `E_TAKEN_OVER`（**本轮未运行**）。
  - `cargo test --test core unknown_input_is_fail_safe_takeover`。

## 5. 审计不落盘画面，默认不记录键入的文本

- 落点：`crates/open-skydive/src/action.rs`（`AuditEntry` / `AuditLog` / `transition`）、`crates/open-skydive/src/daemon.rs`（动作 details 文案）、`crates/open-skydive/src/frame.rs`（`raw_rgba` 标 `#[serde(skip)]`）
- 做法：`AuditEntry` 只有 `seq / at_mono_ms / action_id / state / outcome / frame_seq / epoch` 八个元数据字段，没有任何像素或文本字段。动作 details 对 `screen_type` 只写「UTF-16 单元数（文本隐藏）」，对 a11y_set_value 只写长度。帧的原始像素标了 `#[serde(skip)]`，画面只存在于内存环形缓冲。
- 验证：
  - `cargo test --test contracts audit_contains_metadata_not_typed_text`。
  - `cargo test action::tests::audit_from_real_action_omits_text`：真实动作的审计流不含测试文本，但含 `EXECUTING` / `DONE`。
  - `cargo test --test regressions screen_grab_result_carries_image_bytes_exactly_once`：图像字节在工具结果里只出现一次，且不进 `structuredContent`。
  - 落盘检查：仓库内图像文件数为 0（排除 `target/`），`%TEMP%` 无新增图像文件。

## 与安全边界相关的保留决定

「真人鼠标移动即触发接管」被内部审查意见列为缺陷，但本项目保留它。理由：真人输入必须立即接管是硬约束，接管判定只在低层钩子里做，注入事件靠系统标志位与本项目标签识别，不存在被 agent 自身触发或清除的路径。删掉这条等于拆掉安全边界，而不是收紧它。
