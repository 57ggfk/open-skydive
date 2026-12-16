# AGENTS.md

Open Skydive —— 开源实时电脑操作界面（Windows-only，Rust workspace）。
本文件给 AI 编码代理与贡献者看；人类读者先看 [README.md](README.md)。

## 命令

- 构建：`cargo build`
- 测试：`cargo test`（触碰真实输入队列或采集路径的探针是 `#[ignore]`，需显式 `--ignored` 且必须在空闲机器上跑）
- 格式：`cargo fmt --check`
- 静态检查：`cargo clippy -- -D warnings`
- 运行：`cargo run -- daemon`（本地守护进程，默认 dry-run）；`cargo run`（MCP stdio server）

## 目录

- `crates/open-skydive/src/` — 核心、平台适配（`windows/`）、MCP 工具与传输
- `crates/open-skydive/tests/` — 契约、核心、MCP 冒烟与回归测试
- `docs/superpowers/plans/` — 实施计划与调研记录

## 硬规则

- 仓库内不得出现密钥、令牌、调试端点、模型清单或本机配置。
- 驱动本机必须由真人在本地授权；不得新增绕过授权闸门的开关；注入输入不算授权。
- 屏幕帧只驻留内存，不落盘；审计只记元数据，不记输入文本。
- 不要改写 README 的非官方声明与许可证段落。
