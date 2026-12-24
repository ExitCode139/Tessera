# Phase 0 退出报告——三项退出标准实测（Task 10）

> 日期：2026-12-24 · 分支：`phase0` · 计划：`docs/plans/2026-12-23-phase0-controller-first-mvp.md` Task 10
> 退出标准来源：设计文档 §8（`docs/design/终端设计文档.md:326-328,340`）Phase 0 退出标准 + 北极星。
> harness：`tests/eval/metrics_harness/`（workspace member bin `metrics-harness`，`publish = false`，零新外部依赖）。

## 摘要

| # | 指标 | 达标线 | 实测 | 判定 |
|---|------|--------|------|------|
| 1 | 命令块识别准确率 | ≥ 90%（plan/T5）；≥ 95%（设计文档 §8 愿景） | **ENTRY 100% / BLOCK 100%**（24 条目 / 28 块，双平台一致） | **双口径 PASS** |
| 2 | MCP 往返 P95 | < 300 ms | **0.49–0.53 ms**（Windows）/ **0.69–0.75 ms**（WSL），3 工具 × N=100 | **PASS**（余量 >400×） |
| 3 | tessd 内存（1000 命令场景） | < 100 MB | **峰值 9.8 MB**（Windows）/ **11.8 MB**（WSL，VmHWM 交叉验证一致） | **PASS** |

**三项 Phase 0 退出标准全部达标，无未达标项。** 北极星口径的差距与顺延项见 §5（如实）。

---

## 1. 指标 1：命令块识别准确率

**方法**：harness 消费 `tests/eval/command_sequences/*.json`（24 条目 / 28 期望块，
Task 5 语料），跑 `Osc133Parser` + `BlockAssembler::feed_all`，逐块比对
command/cwd/exit_code/structured 四字段（zip 对齐；块数不一致 = 条目错 + 缺失块全字段 miss）。

**实测**（Windows 与 WSL 数字一致——同一确定性解析器、同一语料）：

```text
条目: 24 | 期望块: 28 | 实际块: 28
块数命中率: 100.0% (24/24)
字段命中率（分母 = 期望块 28）: command 100.0% | cwd 100.0% | exit_code 100.0% | structured 100.0%
ENTRY accuracy: 100.0% (24/24)
BLOCK accuracy: 100.0% (28/28)
```

**交叉验证**（简报要求）：`cargo test -p context --test corpus -- --nocapture` 报
`corpus: 24 entries / 28 expected blocks | ENTRY accuracy = 100.0% | BLOCK accuracy = 100.0%`
——与 harness **完全一致**。JSON 再生成（`--ignored`）后 `git diff tests/eval` 为空
（JSON 与 Rust source of truth 同步）。

**双口径判定**：≥90%（plan/T5 基线）PASS；≥95%（设计文档 §8 愿景）PASS。

**诚实限定**：语料 = bash/zsh OSC 133 标记流 24 组（简单/多行/heredoc/管道/非零
rc/cwd 变更/TUI 退化）；fish 推迟 Phase 1。100% 反映**本语料覆盖**内的能力，
非任意真实流的保证。

## 2. 指标 2：MCP 往返 P95

**方法**：3 工具（`session.list` / `terminal.read_scrollback` / `terminal.send_input`）
各 N=100 次计时调用（预热 3 次不计入），P95 = nearest-rank。传输 = 进程内全链路：
rmcp 客户端 → duplex 流 → `run_mcp_server_on`（rmcp server）→ `IpcClient` →
**真实 socket**（unix socket / Windows 命名管道）→ `IpcServer` → mock 后端
（镜像 `crates/protocol/tests/mcp_tools.rs` harness）。

**实测**（min / 中位数 / P95 / max，ms）：

| 工具 | Windows P95 | WSL P95 | 判定（< 300 ms） |
|------|-------------|---------|------------------|
| session.list | 0.51（0.43/0.45/0.81） | 0.72（0.63/0.65/0.82） | PASS |
| terminal.read_scrollback | 0.49（0.44/0.45/0.54） | 0.69（0.60/0.64/0.76） | PASS |
| terminal.send_input | 0.53（0.46/0.47/0.55） | 0.75（0.63/0.67/0.98） | PASS |

**口径说明（全部如实）**：

- `read_scrollback` = Phase 0 **结构化错误**（R17：scrollback 源未接线）——100/100
  返回 isError；错误响应也是有效往返，照计并注明。
- `send_input` 产生 pending 审批——harness 在**每次测量后**经审批 bridge resolve
  （计时窗口外）。选择理由：保持 bridge 状态有界 + 走完整审批生命周期
  （而非容忍累积）。sanity：mock 后端收到注入数 = calls + warmup（全部到达）。
- harness 以 `allow_injection = true` 运行（`send_input` 工具注册的前提，§9.5
  门控——daemon 同语义）；注入仍仅经审批 bridge + 审计。
- **传输拓扑限定**：真实部署另含 agent↔`tessd mcp` stdio **进程边界**（未计入——
  进程边界外推为保守说明：实测值是本拓扑的下界估计方向存疑，但 300 ms 余量
  >400×，进程边界不改变判定）；send_input 后端为 mock（真实 shell 写入未计入）。
- debug profile（未优化）构建——延迟数字偏保守方向（release 预期更低或持平）。
- **冷/热启动差异（独立审查观测，2026-12-24）**：WSL 冷 VM 首跑 P95 1.76–1.94 ms，
  两次热跑精确复现 0.69–0.75 ms；最坏观测 3.29 ms（余量仍 91×）。判定对启动状态
  稳健；本报告数字为热跑口径。

## 3. 指标 3：tessd 内存（1000 命令 scrollback 场景）

**方法**：真实 `tessd daemon`（`--socket <专属子目录> --audit-log <tmp> daemon
--allow-injection`）+ IPC 驱动 1000 条命令（`RequestInjection` → `ResolveApproval`
——注入仅经审批，不变量绝不绕过）+ RSS 采样（每 50 条命令）。执行证明 =
**proof 文件侧证**：注入文本 `echo tess-mem-{i} >> <proof>` 重定向输出到盘，
行数 == 1000 即执行确认（Phase 0 无 scrollback 回读通道，R17——执行不可经
MCP 观测，文件侧证 = 诚实的执行证明）。

**实测**（双平台均 1000/1000 命令执行确认）：

| 平台 | 采样机制 | 基线 | 峰值 | 稳态 | VmHWM | 判定（< 100 MB） |
|------|----------|------|------|------|-------|------------------|
| Windows 11 | powershell `Get-Process` WorkingSet64（尽力而为） | 9.5 MB | **9.8 MB** | 9.8 MB | —（API 无峰值） | **PASS** |
| WSL Ubuntu 26.04 | `/proc/<pid>/status` VmRSS | 11.7 MB | **11.8 MB** | 11.8 MB | **11.8 MB**（内核观测，交叉验证一致） | **PASS** |

**诚实机制说明**（简报要求）：

- **Phase 0 tessd 不缓冲 scrollback**（EventBus 无订阅者，T9 已知限制）→ 平坦
  RSS 是**有效发现**而非缺陷；实测值**非架构保证**（Phase 1 ring buffer 落地后
  必须重测——届时内存才会随 scrollback 增长）。
- shell 进程（bash/cmd.exe）为独立 PID——其内存不计入 tessd RSS（指标对象 =
  tessd 进程本身）。
- daemon 托管路径 = **PtyBackend** headless 会话：Phase 0 daemon CLI 未接线
  TmuxBackend（`daemon.rs::spawn_backend` 仅 PtyBackend）——简报"tmux 后端
  推荐"在 daemon 路径不可用，按真实托管路径测量并记录（Phase 1 候选，见 §4）。
- Windows 采样 = powershell best-effort（本次可用）；不可用时按简报记录跳过
  （跳过 ≠ 达标）。

## 4. 环境

| | Windows 原生 | WSL |
|---|---|---|
| OS | Windows 11 专业版 build 26300 | Ubuntu 26.04.1 LTS（kernel 6.18.58.1-microsoft-standard-WSL2） |
| CPU / RAM | AMD Ryzen 9 5900XT（16C）/ 127.9 GB | 32 vCPU 分配 / 62 GiB 分配 |
| 工具链 | rustc/cargo 1.100.1（MSRV 1.88 / edition 2024） | 同左 |
| shell | cmd.exe（ConPTY，PtyBackend） | /bin/bash（root，PtyBackend；tmux 3.6 / zsh 5.9 已装但未用——见 §3） |
| 传输 | Windows 命名管道 | unix socket（temp_dir 专属子目录，0700 加固） |
| 构建 | debug profile | debug profile |
| 验证位置 | 仓库工作区 | 隔离克隆 `/root/repro`（origin = Windows 仓库路径） |

**门禁（双平台全绿）**：`cargo fmt --all --check` ✓ · `cargo clippy
--workspace --all-targets -- -D warnings` ✓ · `cargo test --workspace` ✓
（Windows 33 套件 cargo exit 0；WSL 33 套件 / 158 通过 / 0 失败 / 1 ignored）。
`Cargo.lock` 仅新增 `metrics-harness` 包条目——**零新外部依赖**（tokio/serde/
serde_json/rmcp =3.17.0/clap 均已在 workspace 锁定）。

## 5. 未达标项 / 顺延项（如实）

**三项 Phase 0 退出标准：无未达标项。** 以下为非退出标准口径的差距与顺延：

1. **评测集 A/B ≥ 80%（北极星）**：Phase 0 不做 live agent A/B（范围防线）——
   harness 骨架 + mock 自测就位（12/12，构造使然）；真实采集（用户一周失败
   会话）顺延（计划 line 412 豁免，2026-12-24）；Phase 1 校准（R18：Pi+strata
   本地可用）。详见 `tests/eval/corpus_v0.md`。
2. **MCP P95 < 200 ms（北极星，Phase 1 校准目标）**：本拓扑实测 0.5–0.75 ms
   远低于 200 ms，但**不宣称北极星达标**——北极星要求真实部署（含 agent↔tessd
   进程边界）口径，Phase 1 校准。
3. **事件总线端到端延迟 P95 < 100 ms（北极星）**：Task 10 范围外，未测量。
4. **识别准确率 95% 愿景**：语料内 100%，但语料覆盖（bash/zsh 标记流）是
   限定条件；fish / 无标记真实流覆盖 Phase 1 扩展。
5. **scrollback 回读**：`read_scrollback` = 结构化错误（R17，Phase 1 ring
   buffer）——指标 2 按"错误响应 = 有效往返"口径计入。

## 6. 记录的产品侧发现（范围防线：只记录不修）

1. **TmuxBackend 未接线 daemon CLI**（`daemon.rs` 仅 PtyBackend）——简报内存
   指标的 tmux 推荐路径不可用；Phase 1 候选。
2. **Windows cmd.exe 注入需 `\r` 行终止符**（`\n` 不被 cmd 当作 Enter）——
   harness 采用平台注入约定（`pty_backend.rs` 回归测试钉扎的同模式）；与
   ConPTY 语义一致，非产品 bug；Phase 3 Windows 工作参考。
3. **harness 侧 bug（已修，非产品）**：WSL 上 `/proc/<pid>/status` 值为
   tab + 右对齐空格（`VmRSS:\t   10668 kB`），解析器 `take_while(is_ascii_digit)`
   在 tab 处停止 → 采样全失败；修复 = `trim_start` 后取数字 + 回归测试钉扎
   （`parse_status_kb` 单测，WSL 17 测试含此项）。

## 7. 复现

```sh
cargo build --workspace
cargo run -p metrics-harness -- accuracy        # 指标 1（默认语料目录）
cargo run -p metrics-harness -- latency         # 指标 2（N=100/工具）
cargo run -p metrics-harness -- memory          # 指标 3（tessd 同目录或 --tessd-bin）
cargo run -p metrics-harness -- eval-selftest   # 评测集骨架 mock 自测
cargo test -p context --test corpus -- --nocapture  # 交叉验证（指标 1）
```

退出码：0 = 全部已测指标达标（或跳过并注明）；1 = 任一基线阈值未达（如实）。