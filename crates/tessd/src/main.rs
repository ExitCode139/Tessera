//! `tessd` — Tessera 常驻守护进程（设计文档 §3.1）。
//!
//! 职责（Phase 0 范围，见 docs/plans/）：
//! - SessionBackend 托管（TmuxBackend / PtyBackend）
//! - 会话事件总线：命令块 / 退出码 / 输出 / cwd 事件
//! - MCP server 最小工具集 + Mediated Host Bridge + 审批 bridge（建议模式）
//!
//! 骨架阶段：入口为占位，尚未实现。

fn main() {
    println!("tessd 0.0.0 (skeleton) — 见 docs/design/终端设计文档.md §3.1 与 docs/plans/");
}
