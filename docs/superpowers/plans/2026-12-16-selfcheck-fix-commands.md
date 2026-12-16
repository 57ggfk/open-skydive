# 自检每项附一条修复命令（完善计划第 4 项）

> 状态：spec 草案，本轮只写文档，未改 open-skydive 代码仓库（工作树保持零改动）。
> 安全底线（任何实现都不得削弱）：默认 dry-run；驱动只能由真人在本机物理授权；签名租约（HMAC-SHA256，绑定动作哈希 + epoch + 过期时间）；提权目标 fail-closed；密码框永不驱动；屏幕内容是不可信数据；不存在任何跳过确认的开关。
> 关联 issue：57ggfk/open-skydive（编号在本轮 issue 创建后回填）

## 1. 目标

- `path_capabilities` 的每一项检查在失败时附一条可执行的修复命令或说明（fix 字段）。
- 仍然只报告事实、不做自动建议：不得出现 recommended / best / score，不得自动执行修复命令。

## 2. 背景与参考来源

- 借鉴的思想：DeskDive 的自检报告——每项检查失败时附一条单行可执行的修复命令。只借「失败项要给出可执行的下一步」这一条形式。
- 本项目现状：`crates/open-skydive/src/daemon.rs` 的 `path_capabilities` 返回 platform / dpiAwareness / displays / permissions / paths；`tools.rs` 明确「Reports only detected facts; no inferred model/provider capability」。

## 3. 架构落位（v0.3）

- L5 路径层：能力画像的检查项结构增加 fix 字段（仅失败项）。
- L0 `PermissionModel` / `ScreenSource`：检查项来源不变，fix 文案由平台适配层给出。
- L7 MCP：`path_capabilities` 返回结构增加 `checks[].fix`；工具描述补一句「失败项附带一条可执行修复命令；不提供推荐」。

## 4. 范围与不做

范围：检查项结构扩展、失败项 fix 文案、契约测试。

不做：

- 不返回 recommended / best / score / 「应该用哪条路径」等任何推荐字段。
- 不自动执行 fix 命令，不代用户改系统设置、不代用户授权。
- fix 文案不得包含任何端点地址、模型清单、密钥或账号信息。
- 不把倒计时、Continue 或模型工具调用当驱动授权。
- 不默认每秒上送屏幕与音频。
- 不照搬参考项目的提示注入与敏感目标边界。
- 不因存在 fix 而放宽 fail-closed：能力或权限缺失仍按原错误码拒绝。

## 5. 验收标准

1. 每个失败检查项都带非空 fix（命令或说明）；成功项不带 fix 或 fix 为空。
2. 返回结构中不存在 recommended / best / score / suggestion 等推荐字段（契约测试逐字段断言）。
3. fix 文本不包含端点、模型名、密钥、账号；测试用关键词黑名单断言。
4. `path_capabilities` 不触发任何系统设置修改或授权请求（只读）。
5. 能力缺失时相关路径仍返回原有错误码（E_PATH_UNAVAILABLE / E_PLATFORM_UNSUPPORTED），不因 fix 存在而放行。

## 6. 测试要求（契约测试是硬门槛）

- `tests/contracts.rs`：`failed_checks_carry_a_fix_and_no_recommendation`（同时断言 fix 非空与推荐字段缺失）、`fix_text_contains_no_endpoint_or_credential`。
- `tests/description_contract.rs`：`path_capabilities` 描述仍声明只报告事实。
- 断言要能判别缺陷：若实现加了推荐字段或 fix 为空，测试必须失败。

## 7. 安全边界与风险

- fix 是文本，不是动作；本机不执行。
- 风险：fix 文案若给出「关闭某开关即可跳过确认」之类的指引，等于提供绕过路径——fix 只能指向如何补齐能力或授权，不得指向任何跳过确认或放宽闸门的做法。

## 8. 工作量档位与前置条件

- 档位：小改。
- 前置：检查项来源已存在（permissions / displays / paths）。

## 9. 依赖关系

- 独立，可与其它项并行。
- 与第 7、8 项弱关联：新增能力（高频流、音频）接入后需补对应检查项与 fix。
