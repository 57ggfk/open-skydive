# 实时语音加画面 adapter（完善计划第 8 项，里程碑级、可选接入）

> 状态：spec 草案，本轮只写文档，未改 open-skydive 代码仓库（工作树保持零改动）。
> 安全底线（任何实现都不得削弱）：默认 dry-run；驱动只能由真人在本机物理授权；签名租约（HMAC-SHA256，绑定动作哈希 + epoch + 过期时间）；提权目标 fail-closed；密码框永不驱动；屏幕内容是不可信数据；不存在任何跳过确认的开关。
> 关联 issue：57ggfk/open-skydive（编号在本轮 issue 创建后回填）

## 1. 目标

- 作为 L7 可选 adapter：只消费帧与音频块，不持有输入注入器。
- 任何动作都转成请求，过 L2 / L3（队列、策略、租约、确认）。
- 音画出境、时长与帧预算、录音状态、静音暂停、硬停止都要有明确机制。
- provider 与数据出境留作待定问题，本 spec 不替用户定。

## 2. 背景与参考来源

- 借鉴的思想：同名仓库把实时语音 + 画面做成独立 adapter，音频与画面共用会话但不混进注入路径。只借「实时能力是可选 adapter、只消费媒体、不碰注入」这一条思想。
- 本项目现状：架构 v0.3 已在 L7 预留实时会话 adapter 位，音频通道在 L1a 预留；代码中无音频模块、无实时 adapter。

## 3. 架构落位（v0.3）

- L7：实时会话 adapter，只读 L1c FrameService 的帧与 L1a AudioSource 的音频块；**不持有 InputInjector**，也不直接调用注入 API。
- L1a：`AudioSource`（采集）与 `AudioSink`（播放），带单调时间戳与序号。
- L2 / L3：adapter 产生的任何动作都转成 `ActionRequest` 提交队列；确认仍只来自本机物理输入。
- L6：会话预算（时长、帧数、音频块数）、录音状态、静音暂停、硬停止。

## 4. 范围与不做

范围：adapter 接口与媒体契约、预算与状态机（录音中 / 静音 / 暂停 / 硬停止）、出境闸门与告知、动作转请求、契约测试。

不做：

- provider 选型与数据出境策略**不在本 spec 决定**（列为待定问题）。
- adapter 不持有注入器、不实现任何注入路径。
- 不把语音确认当授权：语音里的「好 / 继续 / yes」不构成任何同意。
- 不默认每秒上送屏幕与音频；实时流必须显式开启且默认关闭。
- 不把倒计时、Continue 或模型工具调用当驱动授权。
- 不照搬参考项目的提示注入与敏感目标边界。
- 不改默认 dry-run、签名租约、提权 fail-closed、密码框拒绝。

## 5. 验收标准

1. adapter 代码与接口中不存在注入器引用（静态检查断言）。
2. adapter 产生的每个动作都能在动作队列中看到对应 `ActionRequest` 与审计条目；未授权时一律 E_DRY_RUN / E_CONFIRM_REQUIRED。
3. 会话状态可查：录音中 / 已静音 / 已暂停 / 已停止，且状态变化写审计。
4. 时长、帧数、音频块预算任一耗尽时 adapter 自动停止并清空缓冲。
5. 硬停止（本机停止路径）立即终止采集与上行，缓冲清空，不依赖任何外部往返。
6. 音画出境前有显式闸门与告知：未开启出境时相关路径返回 E_PRIVACY_BLOCKED。
7. 帧与音频块都带单调时间戳与序号，adapter 不得伪造或重排。

## 6. 测试要求（契约测试是硬门槛）

- `tests/contracts.rs`：`realtime_adapter_never_holds_injector`、`realtime_actions_are_queued_and_gated`、`budget_exhaustion_stops_and_clears_buffers`。
- `tests/core.rs`：`hard_stop_terminates_capture_without_roundtrip`、`mute_and_pause_states_are_reported`。
- `tests/regressions.rs`：`voice_assent_is_not_authorization`（模拟语音确认后动作仍为 E_CONFIRM_REQUIRED）。
- 真机验收另立；延迟、带宽与成本数字以本机实测为准，不引用未复测的第三方数据。

## 7. 安全边界与风险

- 风险最高的一项：音画持续出境。默认关闭、显式开启、有预算上限、有静音暂停、有硬停止、有出境闸门与告知。
- 风险：语音被误识别为确认；语音永远不构成授权，测试必须覆盖。
- 风险：屏幕内容经实时通道进入模型，提示注入暴露面扩大；屏幕内容仍标记为不可信数据。
- 待定问题（不在本 spec 决定）：provider 选型、数据出境范围与保留期限、成本与带宽口径。

## 8. 工作量档位与前置条件

- 档位：里程碑级，可选接入（默认不构建进发行版的核心路径，或以显式开关隔离）。
- 前置：L1c FrameService 稳定；L6 会话预算与审计；第 1 项本机硬停止与状态可查；用户就 provider 与数据出境作出决定后方可进入实现。

## 9. 依赖关系

- 依赖第 1 项（硬停止）与第 2 项（确认卡片原因），弱依赖第 7 项。
- 与第 4 项弱关联：新增音频检查项需补 fix 文案。
