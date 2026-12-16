# Open Skydive

> **非官方项目声明**：Open Skydive 是一个独立的开源项目，**与 OpenAI 没有任何关联**。
> OpenAI Skydive 是 OpenAI 自己的产品；本项目与其不存在隶属、合作或背书关系，
> 也不使用 OpenAI 的商标、标识与任何视觉元素。

Open Skydive 是一个开源的实时电脑操作界面：让 AI agent 持续观察本机屏幕，并在本机上执行操作。

## 现状

开发分支上的 M0 骨架，尚未发布版本，部分真机验收项未完成。

- **仅 Windows**：第一版只支持 Windows，macOS 与 Linux 不支持。
- **纯文字输入**：第一版只有文字，语音是后续方向。
- **不绑定 agent**：任何 AI agent 都可以接入；仓库内提供 MCP stdio server 与配套 [Open Skydive skill](skills/open-skydive/SKILL.md)。
- **默认只读**：会话默认 dry-run；驱动本机（点击、输入）必须由真人在本地授权，真人接管键鼠后自动化立即暂停。

## 快速开始

需要 Windows 与 Rust 工具链。

```powershell
cargo build --release
cargo run --release -- daemon   # 本地守护进程，默认 dry-run
cargo run --release             # MCP stdio server，供 agent 接入
cargo test                      # 单元与契约测试
```

把 `open-skydive` 可执行文件作为 stdio MCP server 配进你的 agent 即可；工具清单与参数以运行时的 `tools/list` 为准。

## 许可证

本项目采用 [Apache License 2.0](LICENSE) 开源，许可证全文见仓库根目录的 [LICENSE](LICENSE) 文件。

> 许可范围以 LICENSE 文件全文为准；本 README 的摘要不构成对许可证条款的修改。
