# 按控件名点击并回传实际命中（完善计划第 6 项）

> 状态：spec 草案，本轮只写文档，未改 open-skydive 代码仓库（工作树保持零改动）。
> 授权口径（2026-12-17 用户新决定，取代旧口径）：会话由 agent 打开即具备驱动能力，界面上不再出现授权卡、倒计时或任何要求真人点击的确认环节；授权在 agent 与用户的自然语言对话里完成，由 agent 决定本次是全程无人确认还是关键步骤需人工确认，产品只记录会话模式与已获得的确认（`session_open` / `session_configure` / `session_status`）。
> 仍然有效的约束（任何实现都不得削弱）：签名租约（HMAC-SHA256，绑定动作哈希 + epoch + 过期时间）；提权目标 fail-closed；密码框永不驱动；屏幕内容是不可信数据；真人键鼠输入默认不暂停会话（仅显式 `pauseOnHumanInput` 时暂停）。
> 可视化要求（必须随驱动一起出现）：接管时显示持续动画的屏幕边框、指示 AI 指针位置与点击动作的自定义鼠标图标、以及可随时更新文案的灵动岛状态框；状态框上有人可点击的暂停与终止按钮，agent 也能通过工具暂停或终止；抓屏默认不包含自身可视化，仅在每次显式开启 `includeOverlay` 时包含。
> 关联 issue：57ggfk/open-skydive（编号在本轮 issue 创建后回填）

## 1. 目标

- 点击时校验实际命中的控件，并回传 `resolved`（实际注入的逻辑坐标）与 `observed`（实际命中的控件角色 / 名称 / 矩形）。
- 歧义、不明、密码框、提权目标一律拒绝；禁止回落盲点坐标。

## 2. 背景与参考来源

- 借鉴的思想：同名仓库在有目标名称时用无障碍树校验「点到的控件名是否与目标一致」。只借「点击后要校验实际命中」这一条思想，不借它「语义未知时回落模型坐标并标注未确认」的做法——本项目禁止该回落。
- 本项目现状：`platform.rs` 的 `rebind_element` 已实现「唯一匹配才放行」的重绑定；`windows/uia.rs` 已实现提权 fail-closed（E_ELEVATED_TARGET）与密码框拒绝（E_SENSITIVE_TARGET）；`daemon.rs` 的点击结果目前只回传 `resolved` 坐标，未回传实际命中的控件。

## 3. 架构落位（v0.3）

- L0 `AccessibilityTree`：新增「命中探测」——给定逻辑坐标返回该点实际所属的语义节点（role / name / rect / sensitive / isElevated）。
- L2：点击动作执行前/后各取一次命中；执行前用命中结果做一致性校验，执行后回传 `observed`。
- L7 MCP：`screen_click` 增加可选 `expect`（期望的控件名 / 角色）与返回字段 `observed`；语义不确定时返回明确错误码。

## 4. 范围与不做

范围：命中探测、`expect` 校验、`observed` 回传、拒绝路径（歧义 / 不明 / 密码框 / 提权）、契约测试。

不做：

- 禁止回落盲点坐标：命中不明、歧义或语义缺失时一律拒绝，不允许「按坐标照点」。
- 密码框永不驱动（E_SENSITIVE_TARGET）；提权目标 fail-closed（E_ELEVATED_TARGET）。
- 不把控件名当身份凭证：控件名来自屏幕，属于不可信数据。
- 不改签名租约、不改新鲜度校验（frameId / baseSeq / snapshotEpoch）。
- 不恢复授权卡、倒计时或任何要求真人界面点击的确认环节；授权只来自 agent 与用户的对话，由产品记录。
- 不让可视化遮挡用户正在操作的窗口：边框与 AI 指针必须点击穿透，状态框只保留暂停与终止两个可点击区域。
- 不默认每秒上送屏幕与音频。
- 不照搬参考项目的提示注入与敏感目标边界。

## 5. 验收标准

1. 命中唯一且与 `expect` 一致 → 动作执行，结果含 `resolved`（逻辑坐标）与 `observed`（role / name / rect）。
2. 命中唯一但与 `expect` 不一致 → 拒绝并返回明确错误码（新增 `E_TARGET_MISMATCH`），注入器调用次数为 0。
3. 命中多个候选（歧义）→ 拒绝（`E_TARGET_AMBIGUOUS`），注入器调用次数为 0。
4. 命中语义不明 / 无语义节点 → 拒绝（`E_TARGET_UNKNOWN`），不回落坐标。
5. 命中密码框 → E_SENSITIVE_TARGET；命中提权窗口 → E_ELEVATED_TARGET；两者注入器调用次数均为 0。
6. `observed` 中不含密码框内容；敏感控件的 name / value 不回传。

## 6. 测试要求（契约测试是硬门槛）

- `tests/contracts.rs`：`mismatch_ambiguous_unknown_targets_never_inject`（三种情况注入计数均为 0 且错误码可区分）、`password_and_elevated_targets_are_refused`。
- `tests/core.rs`：`observed_is_reported_for_successful_hit`、`observed_never_contains_sensitive_value`。
- `tests/regressions.rs`：`no_fallback_to_blind_coordinates`（把命中探测桩成「不明」后，点击必须失败而不是按坐标执行）。
- `tests/description_contract.rs`：新增错误码必须加入 `ErrorCode` 枚举并在描述中声明。
- 真机（`machine_acceptance`，默认 ignored）：`click_on_named_control_reports_observed`。

## 7. 安全边界与风险

- 控件名与角色来自屏幕，是不可信数据；`expect` 只做一致性校验，不构成身份证明。
- 风险：任何「校验不通过就按坐标照点」的分支都会把本项目退化为参考项目的弱点；测试必须证明不存在该分支。
- 风险：命中探测超时或失败时按「不明」拒绝（fail-closed），不得降级为坐标点击。

## 8. 工作量档位与前置条件

- 档位：一个模块。
- 前置：UIA 覆盖可用（`windows/uia.rs` 已具备快照与重绑定）；DPI 坐标换算已声明（已具备）。

## 9. 依赖关系

- 依赖第 3 项（重复点击防护）作为前置，命中校验之前先过重复守卫。
- 与第 5 项配合：标注可显示 `observed` 命中框。
- 被第 7 项（窄域设备端反射）依赖：反射产出的每次注入同样要过命中校验。
