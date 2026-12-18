# Open Skydive

> **非官方项目声明**：Open Skydive 是一个独立的开源项目，**与 OpenAI 没有任何关联**。
> OpenAI Skydive 是 OpenAI 自己的产品；本项目与其不存在隶属、合作或背书关系，
> 也不使用 OpenAI 的商标、标识与任何视觉元素。

Open Skydive 是一个开源的实时电脑操作界面：让 AI agent 持续观察本机屏幕，并在本机上执行操作。

## 项目状态：已搁置（2026-12-19）

本项目**暂停推进**。原因是精力有限，并且最核心的一条体验——**接管特效常驻**——最终没有真正做出来：

- 接管特效只在有实际活动（工具调用、会话存活）时可见。**无人操作的空闲期里，特效不会持续留在屏幕上**；此时 `takeover_status` 仍可能报 `active`，屏幕上的表现与该状态并不一致。
- 因此「AI 接管从开始到结束一直可见」这条设计目标不成立，不应按原设计使用。下方「现状」中原先描述常驻的措辞已按实际情况改写。

代码、契约测试与 MCP 工具面仍可运行，仓库保留在此供后续接手者参考，但**不承诺**上述常驻体验。

## 现状

开发分支上的 M0 骨架，尚未发布版本，部分真机验收项未完成。

- **仅 Windows**：第一版只支持 Windows，macOS 与 Linux 不支持。
- **纯文字输入**：第一版只有文字，语音是后续方向。
- **不绑定 agent**：任何 AI agent 都可以接入；仓库内提供 MCP stdio server 与配套 [Open Skydive skill](skills/open-skydive/SKILL.md)。
- **对话即授权**：会话由 agent 打开即具备驱动能力，界面上没有授权卡或倒计时；授权在 agent 与用户的自然语言对话里完成，产品只记录会话模式与已获得的确认。真人键鼠输入默认不暂停会话（可显式开启 `pauseOnHumanInput`）。
- **运行态可视化**：接管活动期间显示动画边框、AI 指针图标与状态岛（可更新文案、带可点击的暂停/终止按钮）；抓屏默认排除自身可视化，仅在每次显式 `includeOverlay` 时包含。暂停后可恢复：agent 调 `session_control(action=resume)`，或由人点击状态岛上的 Resume 按钮；终止不可恢复。
- **接管由 agent 显式开启与结束**：agent 用 `takeover_control` 开启接管特效；工具层面的接管状态跨多轮工具调用与 `session_close` / `session_open` 边界保留，session close 只暂停并废止旧租约，native/HUD 与共享 Gate 保留，下一 session 复用；`takeover_control` / `takeover_status` 无需 sid，因此无 session 时也可结束或查询。没有自动超时，也不会自动恢复。**注意：屏幕层面的常驻显示未实现**，空闲期特效不可见，详见上方项目状态。
- **多屏跟随**：特效只画在 agent 指定的那块屏上，可用 `takeover_target` 随时切换，旧屏立即撤掉、新屏立即出现；`display_list` 列出每块屏的标识、分辨率、缩放与虚拟桌面坐标。

## 快速开始

需要 Windows 与 Rust 工具链。

```powershell
cargo build --release
cargo run --release -- daemon   # 本地守护进程；会话由 agent 打开即具备驱动能力
cargo run --release             # MCP stdio server，供 agent 接入
cargo test                      # 单元与契约测试
```

把 `open-skydive` 可执行文件作为 stdio MCP server 配进你的 agent 即可；工具清单与参数以运行时的 `tools/list` 为准。

## 许可证

本项目采用 [Apache License 2.0](LICENSE) 开源，许可证全文见仓库根目录的 [LICENSE](LICENSE) 文件。

> 许可范围以 LICENSE 文件全文为准；本 README 的摘要不构成对许可证条款的修改。
