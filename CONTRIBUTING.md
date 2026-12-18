# Contributing · 贡献指南

> 只讲三件事：怎么开始、交之前要过什么、哪些红线不能碰。

## 开工前 · Before you start

1. 先搜 issue，避免重复劳动。
2. 改动放自己的分支：`feat/<主题>` 或 `fix/<主题>`。
3. 本仓库是 Windows-only 的 Rust workspace；非 Windows 平台的行为必须 `cfg` 守卫并 fail closed，不要写成静默降级。

## 交之前 · Before you push

- [ ] `cargo fmt --check` 通过
- [ ] `cargo test` 通过（触碰真实输入队列或采集路径的探针是 `#[ignore]`，只能在空闲机器上显式运行）
- [ ] `cargo clippy -- -D warnings` 通过
- [ ] 有用户可见变化 → 在 PR 里写清变化与验证方式；没有 → 写明「无用户可见变化」及原因

## 硬规则 · Hard rules

- **不提交密钥、令牌、调试端点、模型清单或任何本机配置**；需要本地配置时放在仓库之外。
- **不提交绕过真人授权闸门的开关**：驱动本机（点击、输入）必须由真人在本地授权，程序注入的输入事件不算授权。
- **屏幕帧不落盘**：帧只驻留内存；审计只记元数据，不记录输入的文本内容。
- README 保持简洁，长期设计放 `docs/`，不要把设计文档写进 README。

## 提交信息 · Commit messages

```
feat(mcp): 做了什么 (#N)
fix: 修了什么 (#N)
```

不带内部编号；引用 issue 用 GitHub 原生 `(#N)`。
