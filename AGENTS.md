# AGENTS.md

Open Skydive —— 开源实时电脑操作界面（Windows-only，Rust workspace）。
本文件给 AI 编码代理与贡献者看；人类读者先看 [README.md](README.md)。

## 命令

- 构建：`cargo build`
- 测试：`cargo test`（触碰真实输入队列或采集路径的探针是 `#[ignore]`，需显式 `--ignored` 且必须在空闲机器上跑）
- 格式：`cargo fmt --check`
- 静态检查：`cargo clippy -- -D warnings`
- 运行：`cargo run -- daemon`（本地守护进程）；`cargo run`（MCP stdio server）

## 目录

- `crates/open-skydive/src/` — 核心、平台适配（`windows/`）、MCP 工具与传输
- `crates/open-skydive/tests/` — 契约、核心、MCP 冒烟与回归测试
- `docs/superpowers/plans/` — 实施计划与调研记录

## 硬规则

- 仓库内不得出现密钥、令牌、调试端点、模型清单或本机配置。
- 授权在 agent 与用户的自然语言对话里完成：会话由 agent 打开即具备驱动能力，界面上不出现授权卡或倒计时；产品只记录会话模式与已获得的确认（`session_open` / `session_configure` / `session_status`）。
- 驱动本机时必须显示运行态可视化（边框动画、AI 指针、状态岛及暂停/终止按钮）；抓屏默认排除自身可视化，仅在每次显式 `includeOverlay` 时包含。
- 真人键鼠输入默认不暂停会话，仅在显式 `pauseOnHumanInput` 时暂停；重复动作防护默认不拦截，仅在显式传入阈值时启用。
- 屏幕帧只驻留内存，不落盘；审计只记元数据，不记输入文本。
- 不要改写 README 的非官方声明与许可证段落。
