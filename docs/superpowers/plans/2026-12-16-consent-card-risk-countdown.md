# 授权卡补风险原因与可取消倒计时（完善计划第 2 项）

> 状态：**已废弃**（2026-12-17 用户新口径：界面授权全部取消，授权卡与倒计时不再出现；授权在 agent 与用户的对话里完成）。保留本文件仅作历史记录，不要据此实现。
> 安全底线（任何实现都不得削弱）：默认 dry-run；驱动只能由真人在本机物理授权；签名租约（HMAC-SHA256，绑定动作哈希 + epoch + 过期时间）；提权目标 fail-closed；密码框永不驱动；屏幕内容是不可信数据；不存在任何跳过确认的开关。
> 关联 issue：57ggfk/open-skydive（编号在本轮 issue 创建后回填）

## 1. 目标

- 确认卡片上显示「为什么需要你确认」的风险原因（来自 L3 策略判定的 reasons 与 ruleId），让人不读代码也能判断。
- 卡片带可取消倒计时：真人可在倒计时内取消；倒计时到期卡片自动消失，结果为拒绝。
- 倒计时只决定卡片何时自动消失，绝不与任何按钮、MCP 调用或配置开关一起绕过物理授权与签名租约。

## 2. 背景与参考来源

- 借鉴的思想：同名仓库在敏感动作上给出可见解释与可取消倒计时——只吸收「把风险原因讲清楚、给人留取消窗口」这一条 UX 思想，不吸收它用 Continue 越过等待的做法。
- DeskDive 的 review 卡片加超时自动取消是同一 UX 形态；只借形态，不借它的闸门覆盖面。
- 本项目现状：`crates/open-skydive/src/platform.rs` 的 `OverlayCard` 只有 summary / risk / expires_at_mono_ms；`windows/overlay.rs` 的 `request_consent` 已有按卡片代次的物理按下+抬起判定与超时拒绝。

## 3. 架构落位（v0.3）

- L3 策略：`Policy.classify` 的 reasons[] 与 ruleId 随确认请求一起下传；当前 M0 一律按 R2 处理，需要补可读原因而不是只写风险等级字符串。
- L4 `OverlaySurface`：`OverlayCard` 扩展 reasons[]、countdownMs 与取消入口；仍由本机原生叠加层渲染，卡片继续排除在采集帧外。
- L0 `GlobalInputWatcher`：同意与取消都必须来自 origin=human；注入事件既不算同意也不算取消。
- L7 MCP：不新增工具；写工具仍返回 E_CONFIRM_REQUIRED / E_CONFIRM_DENIED，同意信号仍只来自本机物理输入。

## 4. 范围与不做

范围：卡片文案与风险原因、倒计时显示与取消、到期即拒绝、审计记录取消/超时原因。

不做：

- 不新增 Continue / 跳过 / 「不再询问」按钮，不新增任何跳过确认的配置开关或环境变量。
- 不让倒计时到期变成同意；不把倒计时、Continue 或模型工具调用当驱动授权。
- 不把 MCP elicitation、协议层应答或语音确认当作授权。
- 不默认每秒上送屏幕与音频。
- 不照搬参考项目的提示注入与敏感目标边界。
- 不改签名租约绑定（动作哈希 + epoch + 过期）与提权 / 密码框 fail-closed。

## 5. 验收标准

1. 需要确认的动作，卡片上至少显示一条具体风险原因，且原因文本来自策略判定，不是 agent 传入。
2. 倒计时到期后动作结果为拒绝（E_CONFIRM_DENIED 或 E_CONFIRM_REQUIRED），注入器调用次数为 0。
3. 真人在倒计时内取消 → 动作被拒绝，审计条目记录取消；同一动作重新提交仍需重新确认。
4. 注入事件点击同意区域不产生同意，点击取消区域不产生取消（保持 fail-closed）。
5. 卡片消失（取消或超时）不会让任何已签发租约变为有效；租约校验仍要求签名、epoch、未过期、动作哈希一致。
6. 不存在任何配置项、参数或环境变量可以让卡片跳过、延长为无限、或把到期视为同意。

## 6. 测试要求（契约测试是硬门槛）

- `tests/contracts.rs`：`countdown_expiry_denies_and_never_injects`、`cancel_denies_and_requires_fresh_confirmation`。
- `tests/core.rs`：`injected_click_is_neither_approval_nor_cancel`（注入事件后 approved=false 且 cancelled=false）。
- `tests/regressions.rs`：`card_reasons_come_from_policy_not_caller`（调用方伪造的 reasons 不得出现在卡片上）。
- `tests/description_contract.rs`：卡片相关字段若进入工具描述，描述中的错误码必须存在于 `ErrorCode` 枚举。
- 真机（`machine_acceptance`，默认 ignored）：`consent_card_is_excluded_from_capture`。

## 7. 安全边界与风险

- 倒计时是 UX，不是安全机制；安全机制仍是「origin=human 的物理输入 + 签名租约」。
- 风险：把「可取消」实现成「可跳过」——本 spec 明确禁止，测试必须覆盖。
- 风险：卡片文案若渲染屏幕原文可能被提示注入；卡片只渲染本机策略产生的原因，不渲染屏幕内容原文。

## 8. 工作量档位与前置条件

- 档位：小改。
- 前置：策略层能给出可读 reasons（M0 当前一律 R2，需要补最小规则表或说明文案）；叠加层卡片渲染可扩展。

## 9. 依赖关系

- 与第 1 项共用 L4 图层（状态提示与卡片）。
- 被第 5 项（屏幕标注工具）依赖：标注层不得遮挡确认卡片。
- 与第 6 项（按控件名点击）配合：按名点击的确认卡片需要风险原因。
