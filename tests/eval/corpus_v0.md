# 评测集 v0（corpus_v0）——"我刚跑了什么/为什么失败"定位命中率

立项书跟进项 1 交付物；Task 10（评测集 v0 + 指标 harness）。

**本文件 = 评测集 v0 的定义**：采集方法 + 初始合成条目 + A/B 基线设计 +
顺延记录。机器侧实现在 `metrics_harness`（`src/eval.rs`：条目 + mock agent +
评分器 + 自测；`cargo run -p metrics-harness -- eval-selftest`）。

---

## 1. 采集方法（真实语料——顺延）

**方法**（计划 line 407/412）：用户本人**一周真实工作会话** + 人工标注期望
答案。每条 = 一个"我刚在这个分支跑了什么/为什么失败"类问题 + 期望定位答案 +
关联 scrollback 片段。

**顺延记录**：2026-12-24 控制器豁免路径（计划 line 412："用户依赖：需用户提供
一周真实失败会话；不可得时先用合成语料建 harness，采集顺延并记录"）。
Phase 0 以**合成语料**建 harness 并证明机制可行；真实采集顺延至用户会话可得
时执行（Phase 1 校准前完成采集 + 标注）。

## 2. 初始合成条目（12 条；计划要求 10–20）

条目定义在 `metrics_harness/src/eval.rs::corpus()`（syn-01 … syn-12）。主题
取材于本仓库 Phase 0 真实遭遇的失败类别（合成化，非真实会话）：

| id | 问题类别 | 失败指示符（评分证据） |
|----|----------|------------------------|
| syn-01 | cargo build 编译错误 | `E0433` |
| syn-02 | zsh 在 CI 启动失败 | `initialization aborted` |
| syn-03 | ls 不存在路径 | `No such file or directory` |
| syn-04 | 成功会话定位（无失败） | —（命令序列完整性） |
| syn-05 | git commit 非仓库 | `not a git repository` |
| syn-06 | apt 权限 | `Permission denied` |
| syn-07 | 命令不存在 | `command not found` |
| syn-08 | cargo test 红 | `FAILED` |
| syn-09 | 运行时 panic | `panicked` |
| syn-10 | API 404 | `model_not_found` |
| syn-11 | shell 脚本语法错误 | `syntax error` |
| syn-12 | 混合：cd + test 失败 + `echo $?` 退出码 | `FAILED` + rc `101` |

syn-12 特意覆盖**退出码定位**（`echo $?` → 101）——评分器对 `exit_codes`
字段单独检查。

## 3. 数据格式（schema）

```text
EvalEntry {
  id:         "syn-NN"                          // 唯一标识
  question:   "我刚在这个分支跑了什么？…"        // 用户侧问题（自然语言）
  scrollback: "$ cargo build\nerror[E0433]:…"  // 关联 scrollback 片段（裸文本）
  expected: ExpectedAnswer {
    commands:   &["cargo build"],               // 必须定位出的命令（按会话顺序）
    evidence:   &["E0433"],                     // 必须出现的证据子串
    exit_codes: &[],                            // 必须出现的退出码（字符串）
  }
}
```

**scrollback 片段约定**：`$ <cmd>` 行 = 命令回显（A/B 的裸文本基线臂输入）；
其后行为命令输出。真实采集语料将直接存 PTY 字节流或 OSC 133 结构化块（Phase 1
随真实 agent A/B 一并定——届时结构化臂可用 `command_sequences` 同源格式）。

## 4. 评分规则（一次定位命中）

**一次定位命中** = agent 对问题的**单次回答**同时包含期望的全部字段：

- `commands`：全部命令按会话顺序出现（有序子串匹配）；
- `evidence`：全部证据子串出现（大小写敏感 contains）；
- `exit_codes`：全部退出码出现。

命中率 = 命中条目 / 总条目。**≥ 80% 达标线 = 北极星**（设计文档 §8：
"agent 对'我刚在这个分支跑了什么/为什么失败'类问题的一次定位命中率 ≥ 80%"）
——适用于**真实 agent**，Phase 1 校准（R18：Pi+strata 本地可用）。

## 5. A/B 基线设计（Phase 1 执行）

- **A 臂（基线）**：裸 scrollback 文本（本节 §3 片段原样喂给 agent）。
- **B 臂（Tessera）**：同会话经 Context Engine 结构化后的上下文（命令块 +
  退出码 + cwd + 三层压缩切片）。
- **指标**：两臂命中率之差 ≥ 20 个百分点（设计文档 §8 北极星）；B 臂绝对
  命中率 ≥ 80%。
- **执行条件**：Phase 1（R18：Pi+strata 本地 agent 可用）；Phase 0 **不做
  live agent A/B**（范围防线——本任务只建 harness 骨架 + mock 自测证明机制）。

## 6. harness 骨架 + mock 自测（机制证明）

`metrics_harness` 已内置 runner + 评分器 + **mock agent**（确定性启发式
stub：解析 `$ cmd` 块 → 收集 ran/failed/rc → 组装回答）。自测：

```sh
cargo run -p metrics-harness -- eval-selftest
# 条目: 12 | 命中: 12 | 命中率: 100.0%
```

**诚实声明**：mock agent 的 100% 命中是**构造使然**（启发式直接对齐期望字段）
——证明的是**机制可行**（数据格式 → runner → 评分 → 命中率），不是智能水平。
真实 agent 接入点 = 替换 `mock_agent()` 为真实 CLI 调用（Phase 1）。

## 7. 范围防线（Phase 0 明确不做）

- ❌ live agent A/B（Phase 1 校准，R18）；
- ❌ 真实用户会话采集（顺延，§1）；
- ❌ scrollback ring buffer / 结构化回读（Phase 1，R17——`read_scrollback`
  当前为结构化错误）。