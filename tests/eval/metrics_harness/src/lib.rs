//! Phase 0 退出标准指标 harness（Task 10——计划 `Task 10` lines 395-414）。
//!
//! 三项退出标准度量（设计文档 §8 / 计划 §8）：
//!
//! 1. [`accuracy`]：命令块识别准确率——消费 `tests/eval/command_sequences/*.json`
//!    （Task 5 语料的 JSON 派生），跑 [`context`] 的 `Osc133Parser` +
//!    `BlockAssembler::feed_all`，报告块数命中率 + 字段命中率（command/cwd/
//!    exit_code/structured 分列），对 90%（plan/T5 基线）与 95%（设计文档 §8
//!    愿景）双口径判定。与 `crates/context/tests/corpus.rs` 的
//!    `corpus_identification_accuracy` 交叉验证（同源语料 → 数字应一致）。
//! 2. [`latency`]：MCP 往返 P95——3 工具（`session.list` /
//!    `terminal.read_scrollback` / `terminal.send_input`）各 N≥100 次调用；
//!    传输 = 进程内链路（rmcp over duplex → IpcClient → 真实 socket IpcServer
//!    → mock 后端，镜像 `crates/protocol/tests/mcp_tools.rs`）。
//! 3. [`memory`]：tessd 内存——真实 `tessd daemon`（PtyBackend headless 会话）
//!    驱动 1000 命令（IPC + 审批 bridge，绝不绕过审批不变量），采样 RSS
//!    （unix = `/proc/<pid>/status`；windows = powershell 尽力而为或记录跳过）。
//!
//! 另产出：[`eval`] = 评测集 v0（corpus_v0.md 的机器侧）——合成条目 +
//! mock-agent 自测（机制证明；**无 live agent A/B**——Phase 1 范围，R18）。
//!
//! 测试策略（R7 比例化）：逻辑层（准确率计算 / P95 统计 / mock-agent 评分）=
//! 嵌入 mini 语料的单元测试（已知期望值，可手算验证）；集成层 = 本 bin 端到端
//! 跑出三项数字（Task 10 Step 3）；UI 层不适用（无产品 UI 面）。

pub mod ab;
pub mod accuracy;
pub mod eval;
pub mod eventbus;
pub mod latency;
pub mod memory;
pub mod stats;
