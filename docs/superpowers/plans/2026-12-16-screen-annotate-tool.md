# 屏幕标注工具：让 agent 画出「我打算点这里」（完善计划第 5 项）

> 状态：spec 草案，本轮只写文档，未改 open-skydive 代码仓库（工作树保持零改动）。
> 安全底线（任何实现都不得削弱）：默认 dry-run；驱动只能由真人在本机物理授权；签名租约（HMAC-SHA256，绑定动作哈希 + epoch + 过期时间）；提权目标 fail-closed；密码框永不驱动；屏幕内容是不可信数据；不存在任何跳过确认的开关。
> 关联 issue：57ggfk/open-skydive（编号在本轮 issue 创建后回填）

## 1. 目标

- 新增独立 MCP 工具，让 agent 在本机屏幕上画出「我打算点这里」的图元（框、箭头、标签），供真人核对。
- 标注只是给人看的可视化：标注本身不注入任何输入，不改变任何系统状态，也不构成授权。

## 2. 背景与参考来源

- 借鉴的思想：DeskDive 把「在屏幕上画框 / 箭头 / 标签」作为一等 MCP 工具暴露给 agent，让 agent 能向用户可视化意图。只借「意图可视化是独立能力」这一条思想。
- 借鉴的思想：DeskDive 的场景版本栅栏（画布变了就拒绝旧动作）——标注层带版本号，标注内容过期即失效。
- 本项目现状：`crates/open-skydive/src/platform.rs` 的 `OverlaySurface` 只有 `show_confirmation` / `clear_all`，没有标注图层；`tools.rs` 无标注工具。

## 3. 架构落位（v0.3）

- L4 叠加层：`OverlaySurface` 扩展标注能力（创建图层 / 更新 / 销毁 / 清场）；标注窗口穿透点击（不拦截真人输入），置顶，且排除在采集帧外。
- L2：标注不进入动作队列，不产生 SignedAction。
- L7 MCP：新增工具 `overlay_annotate`（形如 `{ sid, shapes[], ttlMs, label? }`，返回 `{ annotationId, revision, expiresAtMonoMs }`）；标注内容不得阻塞确认卡片。

## 4. 范围与不做

范围：标注图元（框、箭头、标签）、生命周期（TTL 到期自动消失、会话关闭即清场、急停即清场）、版本栅栏、MCP 工具与描述、契约测试。

不做：

- 标注不注入输入、不携带任何动作语义、不产生签名租约。
- 标注不得遮挡确认卡片与停止按钮；标注层优先级低于确认卡片。
- 标注内容不进入审计流的画面部分；不落盘。
- 标注不进入采集帧（否则模型会看到自己的标注并误判）。
- 不把倒计时、Continue 或模型工具调用当驱动授权。
- 不默认每秒上送屏幕与音频。
- 不照搬参考项目的提示注入与敏感目标边界。

## 5. 验收标准

1. `overlay_annotate` 成功返回 annotationId 与 revision；屏幕出现对应图元；标注不产生任何注入事件。
2. 标注窗口不拦截真人输入：真人在标注区域内的点击可正常落到下层窗口，且被判定为 origin=human。
3. 标注不进入采集帧：`screen_grab` 返回的帧中不含标注图元。
4. 标注 TTL 到期自动消失；`session_close` 或本机停止触发时全部清场。
5. 确认卡片显示时，标注不遮挡卡片与停止按钮。
6. 标注 revision 过期（会话 epoch 变化或标注被更新）后，引用旧 revision 的调用返回明确错误码。

## 6. 测试要求（契约测试是硬门槛）

- `tests/contracts.rs`：`annotate_never_injects_and_never_signs`（注入器调用计数为 0、签名调用计数为 0）、`annotation_is_cleared_on_stop_and_close`。
- `tests/core.rs`：`stale_annotation_revision_is_rejected`。
- `tests/description_contract.rs`：新工具描述必须含七段式标题，声明的错误码存在于枚举。
- 真机（`machine_acceptance`，默认 ignored）：`annotation_is_excluded_from_capture`、`annotation_window_is_click_through`。

## 7. 安全边界与风险

- 标注是纯展示，不构成授权：任何「看到标注即视为同意」的逻辑都禁止。
- 风险：标注遮挡确认卡片或停止按钮会削弱安全 UI；图层优先级必须在测试中覆盖。
- 风险：标注内容若渲染屏幕原文（如控件名）可能携带提示注入文本；标注只渲染 agent 传入的简短标签，且不作为任何判定依据。

## 8. 工作量档位与前置条件

- 档位：一个模块（叠加层图层 + 工具 + 测试）。
- 前置：`OverlaySurface` 图层能力（当前只有卡片窗口）；与第 1、2 项约定图层优先级。

## 9. 依赖关系

- 与第 2 项共用叠加层图层优先级约定。
- 与第 6 项（按控件名点击）配合：标注可显示 `resolved` 命中框。
