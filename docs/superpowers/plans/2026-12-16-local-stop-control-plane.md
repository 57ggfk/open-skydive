# 停止/暂停做成扎实的本机控制面（完善计划第 1 项）

> 状态：spec 草案，本轮只写文档，未改 open-skydive 代码仓库（工作树保持零改动）。
> 授权口径（2026-12-17 用户新决定，取代旧口径）：会话由 agent 打开即具备驱动能力，界面上不再出现授权卡、倒计时或任何要求真人点击的确认环节；授权在 agent 与用户的自然语言对话里完成，由 agent 决定本次是全程无人确认还是关键步骤需人工确认，产品只记录会话模式与已获得的确认（`session_open` / `session_configure` / `session_status`）。
> 仍然有效的约束（任何实现都不得削弱）：签名租约（HMAC-SHA256，绑定动作哈希 + epoch + 过期时间）；提权目标 fail-closed；密码框永不驱动；屏幕内容是不可信数据；真人键鼠输入默认不暂停会话（仅显式 `pauseOnHumanInput` 时暂停）。
> 可视化要求（必须随驱动一起出现）：接管时显示持续动画的屏幕边框、指示 AI 指针位置与点击动作的自定义鼠标图标、以及可随时更新文案的灵动岛状态框；状态框上有人可点击的暂停与终止按钮，agent 也能通过工具暂停或终止；抓屏默认不包含自身可视化，仅在每次显式开启 `includeOverlay` 时包含。
> 关联 issue：57ggfk/open-skydive（编号在本轮 issue 创建后回填）
> 关联 spec：同目录 2026-12-16-*.md 其余七份

## 1. 目标

- 停止路径在本机进程内立即生效：真人触发停止后，本机在同一次输入事件回调内完成「停止注入 + 释放按住的键鼠 + 清空动作队列 + 叠加层清场 + 状态迁移」，不依赖任何 MCP / IPC / 模型往返。
- 暂停（PAUSED）与终止（TERMINATED）在 `session_status` 里清晰可查：状态、触发原因、单调时间戳、epoch、是否可恢复。
- 暂停与终止是人与 agent 都能用的双向控制：人点状态框上的暂停/终止按钮，agent 用 `session_control`（pause / terminate）。终止不可恢复；暂停后可由 agent 显式重新打开会话继续，状态与原因在 `session_status` 里可查。

## 2. 背景与参考来源

- 借鉴的思想：同名仓库把「停止/暂停」做成本机一等控制面——停止不必等远端回合结束。只借这一条思想，不借它「短语音意图即可继续」的授权含义。
- DeskDive 的双击 Esc 急停 + 覆盖层 Stop 按钮 + 接管后释放按住的输入，是「停止路径独立于动作队列」的同一思路；只借形态，不借它的确认闸门。
- 本项目现状（2026-12-17 新口径）：`crates/open-skydive/src/windows/watcher.rs` 的低层钩子仍区分注入与真人事件，`Gate::on_input` 默认不暂停（显式 `pauseOnHumanInput` 时才暂停）；`daemon.rs` 的 `session_status` 返回 state / stopReason / stopAtMonoMs / epoch / resumable，暂停与终止可区分。

## 3. 架构落位（v0.3）

- L3 安全与接管层：KillSwitch 语义落在 `security.rs` 的 `Gate`（epoch / taken_over / drive_enabled）；新增可区分的会话级「暂停」与「终止」状态位，不改签名租约校验逻辑。
- L0 `GlobalInputWatcher`：`windows/watcher.rs` 增加本机停止热键判定（窗口内第二次 Esc）与覆盖层 Stop 按钮命中；判定必须在钩子回调线程同步完成。
- L4 `OverlaySurface`：停止后 `clear_all()` 清场，并显示「已暂停 / 已终止」状态提示；状态提示与确认卡片同样排除在采集帧外。
- L6 会话与状态：会话状态机为 ACTIVE / PAUSED / TERMINATED，并记录 stopReason、stopAtMonoMs、resumable、sessionMode 与确认记录。
- L7 MCP：`session_status` 返回扩展字段；`session_control` 提供 agent 侧的 pause / terminate，只能停、不能授权。

## 4. 范围与不做

范围：本机停止路径（热键、覆盖层按钮、真人输入接管）、状态机与 `session_status` 可见性、审计条目、并发竞态测试。

不做：

- 不新增任何界面授权卡、倒计时或要求真人点击的确认环节；停止方向永远安全，只允许新增只能停、不能授权的入口。
- 不恢复授权卡、倒计时或任何要求真人界面点击的确认环节；授权只来自 agent 与用户的对话，由产品记录。
- 不让可视化遮挡用户正在操作的窗口：边框与 AI 指针必须点击穿透，状态框只保留暂停与终止两个可点击区域。
- 不默认每秒上送屏幕与音频。
- 不照搬参考项目的提示注入与敏感目标边界。
- 不改签名租约、提权 fail-closed、密码框拒绝、屏幕内容不可信标记。
- 不引入语音停止命令（语音属第 8 项的可选 adapter，本项不加音频模块）。

## 5. 验收标准

1. 真人双击 Esc 或点击覆盖层 Stop 后，本机在同一次输入回调内完成：`InputInjector::release_all()` 被调用、动作队列不再派发新动作、`OverlaySurface::clear_all()` 被调用、会话状态变为 TERMINATED；全程不经过 IPC / MCP 请求-应答。
2. 停止生效后，任何后续写工具调用返回 E_TAKEN_OVER（或终止态对应错误码），且注入器调用次数为 0。
3. `session_status` 在暂停态返回 state=PAUSED、resumable=true、stopReason、stopAtMonoMs、epoch；在终止态返回 state=TERMINATED、resumable=false。
4. 注入事件（带系统注入标志或本项目注入标签）既不触发停止，也不触发恢复。
5. 会话关闭后重新 `session_open` 得到的会话立即可驱动（drive_enabled 为 true），且状态框上的暂停与终止按钮同时可用。
6. 停止与正在执行的动作并发时，该动作最终状态为 ABORTED（不是 DONE），审计流有对应条目。

## 6. 测试要求（契约测试是硬门槛）

- `tests/contracts.rs`：新增 `local_stop_terminates_without_external_roundtrip`（断言注入器调用计数为 0、release_all 被调用、状态为 TERMINATED）、`session_status_distinguishes_paused_and_terminated`（断言两态字段差异，缺字段即失败）。
- `tests/core.rs`：`gate_state_transitions_are_monotonic_in_epoch`（每次停止/接管 epoch 递增，旧租约 validate 失败）。
- `tests/regressions.rs`：`stop_during_executing_action_yields_aborted`（并发停止后不得出现 DONE）。
- `tests/machine_acceptance.rs`（真机，默认 ignored）：`double_escape_stops_within_one_input_callback`、`injected_stop_is_ignored`；未实机验证的项如实标记，不得伪造证据。
- 断言要能判别缺陷：每个测试至少有一条「若实现把停止做成异步或等外部往返就会失败」的断言（在停止后立即断言状态，而不是等待）。

## 7. 安全边界与风险

- 停止方向永远安全：允许新增只能停、不能恢复的入口。
- 风险：把「授权」重新做成界面闸门会与 2026-12-17 的新口径冲突——授权只在对话里完成，产品只记录；停止与暂停的可达性由测试覆盖。
- 风险：状态提示若进入采集帧，模型会看到自己的状态并可能据此误导；状态提示必须与确认卡片同样排除在采集帧外。
- 风险：暂停与终止状态位混淆会导致「以为已停止其实只是暂停」；状态必须互斥且在 `session_status` 可查。

## 8. 工作量档位与前置条件

- 档位：小改（停止路径接线 + 状态可见性 + 测试）；若同时补审计字段与并发竞态测试，按一个模块计。
- 前置：现有 watcher 钩子与 `Gate` 可用（已具备）；状态框与边框、AI 指针共用同一套分层窗口与捕获排除约定（已具备）。

## 9. 依赖关系

- 被依赖：第 7 项（窄域设备端反射）、第 8 项（实时语音加画面 adapter）都必须先有本机硬停止与可查状态。
- 与第 2 项共用 L4 叠加层（卡片与状态提示的图层优先级）；与第 3 项无耦合。
