# A/B 校准语料（`ab_corpus`）——T8 退出标准

**口径：合成语料（synthetic）。** 本语料为 Phase 1 T8 A/B 校准构建的**合成**条目
（扩展 Phase 0 `corpus_v0` 12 条合成类别 + 联合上下文条目），**非真实用户会话**
（真实采集顺延，见 `tests/eval/corpus_v0.md` §1）。诚实标注：命中率数字衡量的是
agent 在合成定位任务上的表现，不代表真实用户工作流。

## 数据格式（`entries.json`，数组）

```jsonc
{
  "id": "ab-NN",                    // 唯一标识
  "question": "…",                  // 用户侧问题（两臂同一问题）
  "expected_evidence": ["…"],       // 评分证据子串（全部须出现 = 命中；ASCII）
  "scrollback_fixture": "$ cmd\n…", // 裸 scrollback（`$ cmd` 回显约定；以 \n 结尾）
  "joint_context_fixture": {        // 仅 needs_joint=true（否则 null）
    "block": {
      "command": "cargo build",     // 失败命令
      "exit_code": 1,
      "output": "error…",           // 命令输出（与 scrollback 输出一致）
      "cwd_rel": "."                // cwd 相对 workspace 根
    },
    "dirty_files": ["daemon.rs"],   // 未提交文件（joint-only 事实——不在 scrollback）
    "related_symbols": []           // 动态层 JIT 候选（可空）
  },
  "needs_joint": false              // true = 需联合上下文（Δ 贡献条目）
}
```

## 规模与构成（40 条）

- **23 条 `needs_joint=false`**（ab-01…ab-23）：扩展 Phase 0 合成类别——编译错误
  （E0433）、测试红、panic、git 非仓库、apt 权限、命令不存在、脚本语法、API 404、
  退出码定位、CI zsh、成功会话定位、docker/npm/python/ssh/磁盘/网络/kubectl/make/
  grep/多命令序列/TUI 退化。
- **17 条 `needs_joint=true`**（ab-24…ab-40）= **42.5% ≥ 40%**（controller 裁决：
  否则 20pp 差值无意义）。联合上下文条目——问题问"哪些文件未提交 / 仓库状态 +
  失败命令"，证据含 **dirty 文件名**（joint-only 事实，**不在 scrollback 内**）。

## 评分规则（可审计，无 LLM-judge）

**一次定位命中** = agent 单次回答同时包含 `expected_evidence` **全部**子串
（大小写敏感 `contains`）。证据子串设计为 **ASCII 文件名 / 命令 / 错误码**
（非路径前缀——Windows dirty 路径为反斜杠，文件名子串跨平台鲁棒）。命中判定
纯字符串包含：可复现、可审查、非黑盒。

## Δ 机制（A/B 公平性）

- **control 臂**：裸 scrollback 内嵌 prompt（无 tessera 上下文）；agent cwd = 空
  temp 目录（非 git 仓库——无法经自身 bash 发现 fixture 仓库状态）。
- **treatment 臂**：同一 agent 经 tessera MCP 工具面取上下文（T0 §4.6 投递机制：
  OpenCode = MCP-over-ACP；Pi = 用户级 mcp.json）。**cwd 非空（臂不对称——诚实
  注记）**：后端在同一 `work` temp 目录下创建真实 git fixture 仓库 `work/ws`
  （RepoIndex / compose repo_state 的必要条件——T3/T5 需真实工作区）。该磁盘
  fixture 为 **setup artifact**：只含源文件 + git dirty 状态（文件名），**不含
  命令输出**（失败命令 + 错误仅在 tessera ring 经 MCP 投递）；联合证据须同时
  命中「dirty 文件 + 失败命令」，后者无 tessera 不可得 → **无 tessera 不可能
  产生 treatment 命中**（mitigation 严密；实证 treatment joint=100% vs control
  joint=0%，报告 §7.1）。
- 两臂间**能产生评分命中**的唯一差异 = tessera 上下文投递（treatment 磁盘 fixture
  为惰性 setup artifact——不含命令输出，无法独立产生命中）。**joint 条目的 dirty
  文件名是 joint-only 事实**（不在 scrollback）→ control 臂结构性无法命中 → Δ 由
  joint 条目贡献。
- **同源公平性**：scrollback fixture 同时是 control 臂内嵌源与 treatment 臂 ring
  种子源（`metrics_harness::ab` fairness 测试钉扎 ring 内容 == fixture）。

## 诚实声明

- mock **不**进退出数字——A/B 数字全部来自真实 agent（pi-acp / opencode）经 ACP
  实跑（本地 strata 模型，零云登录 R18）。
- 超时 / 错误如实记 miss（不 retry-until-pass）；逐 agent 透明报告。
- 语料证据的区分度（discriminativeness）为人工设计（dirty 文件名不在 scrollback、
  错误码唯一）——非自动校验（语义属性）。