# Tessera

面向 AI Coding 场景的 **agent 编排与上下文基础设施层**。不是又一个封闭的 AI 终端——而是一个常驻服务（`tessd`）+ CLI/TUI 控制面板（`tess`），附着在你现有的终端环境（任意终端模拟器 + tmux/Zellij）之上或旁边，把终端会话变成 agent 可**审计、可编排、可恢复**的结构化环境。

> 🚧 **状态：已立项（2026-12-23），Phase 0 未开工。** 本仓库当前为骨架（结构占位，无功能实现）。

## 文档

| 文档 | 路径 | 说明 |
|---|---|---|
| 设计文档 | `docs/design/终端设计文档.md` | v0.4，唯一事实源 |
| 立项书 | `docs/立项书.md` | 决策记录、阶段计划、风险与跟进项 |
| Phase 0 实施计划 | `docs/plans/` | 数据通路 spike、MCP 闭环、评测集 v0 |

## 构建（骨架）

```sh
cargo build --workspace
cargo test --workspace
```

## 仓库结构

```
crates/
  tessd/      # 常驻守护进程：SessionBackend 托管、事件总线、MCP/ACP、审批 bridge
  tess/       # CLI / TUI 控制面板（审批、审计、会话总览）
  session/    # 会话层：SessionBackend 契约 + Tmux/Zellij/Pty 后端（设计文档 §4.3）
  context/    # Context Engine：scrollback 结构化、代码库索引、压缩/恢复（§4.5）
  protocol/   # 协议层：MCP server、ACP client、Mediated Host Bridge、审计日志（§4.4）
```

## 许可

MIT — 见 [LICENSE](LICENSE)。依赖边界：仅 MIT/ISC/Apache/BSD 代码入库，AGPL/GPL 零复制（设计文档 §6，Warp 代码仅作架构参考）。