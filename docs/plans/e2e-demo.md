# Tessera Phase 0 E2E 闭环演示记录（Task 9）

> **状态：PASS（2026-12-24）。** 分支 `phase0`，基线 `9849f9c`（T9 Step 0 接线）。
> **agent = Pi CLI v1.10.0 + strata 本地模型**（裁决 R18，替代 brief 中 Claude Code/Codex 引用）。
> **结论：闭环可复现（连续两次全绿，30 项检查）；silent-exec = 0；§9.5 安全不变量全部断言通过。**
> 演示暴露并修复一个 ConPTY 输入停滞缺陷（§4，`crates/session/src/pty.rs`）；新增 Windows 回归测试钉扎。

## 1. 演示目标与前提

设计文档 §8 Phase 0 退出标准核心：真实 coding agent 经 MCP 与 `tessd` 跑通
**list → inject（审批 + 审计）→ 执行 → 审计可观测** 闭环。按裁决降级执行：

- **R18**：agent = Pi CLI（`pi`，v1.10.0，原生 MCP 客户端）+ strata 本地 OpenAI 兼容端点
  （`http://127.0.0.1:47831/v1`，匿名 GET 返回 401 = 端点存活、需鉴权，pi 自带凭据）。
  非 Claude Code/Codex。strata 配置未改动（`defaultProvider=strata` / `defaultModel=qwen4-35b-a3b-ud-iq4_xs`）。
- **R17**：`terminal.read_scrollback` 保持 Phase 0 结构化错误（不伪造 scrollback、不建 ring buffer、
  不动 dispatch 臂 ipc.rs）。agent 上下文经 prompt 供给；闭环在系统级演示（审批 + 审计 + 执行副作用断言）。
  该 seam 由既有测试钉扎：`crates/tessd/tests/daemon_ipc.rs` `read_scrollback_reports_phase0_boundary_error_with_real_backend`、
  `crates/protocol/tests/mcp_tools.rs` `read_scrollback_is_audited_and_reports_phase0_boundary`。
- **O3**（agent 驱动模型）：daemon spawn headless PTY（cmd.exe，pane `pane-1`），agent 经 MCP 注入，
  用户经 `tess approve <id> yes` 审批——用户无需手动键入。
- **O2**（Windows 限制）：cmd.exe 无 shell integration → 无 OSC 133 结构化命令块，仅原始输出；
  且 Phase 0 daemon 无 EventBus 订阅者（输出事件被丢弃）→ **执行判据 = 副作用文件（nonce）+ 审计链**，
  非总线观测。

**端点（hermetic，与开发/生产配置隔离）：**

| 项 | 值 |
|---|---|
| 注入 daemon 管道 | `\\.\pipe\tessera-e2e-demo` |
| 只读 daemon 管道 | `\\.\pipe\tessera-e2e-ro` |
| 审计日志 | `%TEMP%\tessera-e2e\audit.jsonl` / `audit-ro.jsonl` |
| 证据文件 | `%TEMP%\tessera-e2e\agent-output.txt`；proof 文件 `%USERPROFILE%\tessera_e2e_proof.txt`（演示后删除） |

## 2. 复现方式

```powershell
# 仓库根目录（需 cargo + pi 在 PATH；strata 端点存活；target\debug 二进制缺失时脚本自动 cargo build）
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\e2e_demo.ps1
```

脚本（`scripts/e2e_demo.ps1`，Windows 原生 PowerShell 5.1，零新依赖）分四相：

- **Phase 0** 前置 + hermetic 重置：pi/二进制/strata 端点检查；清空 workdir 与旧 proof；
  拒绝在"已有外来 daemon 占用管道"时启动（只杀自己启动的 daemon）；移除旧 pi 注册。
- **Phase 1** §9.5 default-off：无 `--allow-injection` daemon → pi 工具集只读（无 `terminal.send_input`）；
  netstat 断言无 TCP/UDP；停 daemon。
- **Phase 2** 闭环：`--allow-injection` daemon → pi 注册 → **真实 agent 调用 `terminal.send_input`** →
  pending 零注入断言 → `tess approve <id> yes` → proof 文件断言 → 审计链断言（pending + decision + ToolCallEntry）。
- **Phase 3** 安全断言：netstat（daemon PID 无 TCP/UDP）、crates 静态 grep（无 TcpListener/UdpSocket/std::net）、
  mcp_proxy 无 session/PTY 导入。
- **清理（finally）**：只杀脚本启动的 daemon；只移除脚本注册的 pi 服务器（`tessera`、`tessera-ro`）；删 proof 文件；
  审计日志保留为证据。退出码 0 = 全部通过。

**用户配置变更（文档化）**：脚本在全局 pi MCP 配置 `~/.pi/agent/mcp.json` 注册/移除两个条目
（`tessera` → 注入 daemon、`tessera-ro` → 只读 daemon），结束时恢复为 `{"mcpServers": {}}`。
strata 模型配置零改动。

## 3. Step 1 实测记录：pi ↔ tessd mcp 集成（P3/R4 前置核验）

1. `tessd.exe --socket \\.\pipe\tessera-e2e-demo --audit-log <audit> daemon --allow-injection` 启动 →
   `tess status` = `daemon: running`；`tess sessions` = `pane-1`。
2. `pi mcp add tessera -- <tessd> --socket <pipe> mcp` → 退出码 0。
3. `pi mcp list`（注入 daemon）：
   ```
   tessera: connected, 3 tools (codemode, global)
     tools: session.list, terminal.read_scrollback, terminal.send_input
   ```
4. `pi mcp list`（只读 daemon，无 `--allow-injection`）：
   ```
   tessera-ro: connected, 2 tools (codemode, global)
     tools: session.list, terminal.read_scrollback
   ```
   → **§9.5 default-off 成立**：无 flag 时 `terminal.send_input` 不暴露。
5. 真实工具调用（早期手动核验）：`pi -p --no-session "Use the session.list tool..."` → 返回 `pane-1`，
   退出码 0；审计写入 `{"record":"tool_call","tool":"session.list"}`。

## 4. ConPTY 输入停滞缺陷（演示暴露）+ 修复

**现象**：`terminal.send_input` 创建 pending、审批通过后命令**不执行**（proof 文件不出现）。

**根因**（独立探针 `pty_probe` 证实，非推测）：portable-pty 0.9.0 以 `PSEUDOCONSOLE_INHERIT_CURSOR`（0x1）
创建 ConPTY → ConPTY 启动即发 DSR 查询（`ESC [ 6 n`）并在 host 应答 CPR（`ESC [ 1 ; 1 R`）**之前暂停处理全部输入**。
`PtyBackend` 读线程从不应答 → 注入字节被吞。探针证据：

- `ESC[6n` 是 pane 输出的**首**字节；
- 不应答 CPR：命令被回显但**永不执行**；应答 CPR 后：命令执行；
- 上游佐证：MicrosoftDocs/Console-Docs#146（DHowett：该 flag "not intended ... for public consumers"）；
  portable-pty 0.8.1→0.9.0 diff 仅新增此 flag。

**修复**（fix-forward，`crates/session/src/pty.rs`，仅 `#[cfg(windows)]`）：读线程扫描输出中的 DSR
（带跨片 carry buffer），命中即向该 pane writer 写 CPR（注册表锁内）。不应答 scrollback、不动 dispatch 臂。

**回归测试**：`crates/session/tests/pty_backend.rs` `pty_injected_command_executes_on_windows`
（`#[cfg(windows)]`）——注入 `echo <marker> > <proof>\r`，断言 proof 文件 5s 内出现。
判据为**执行副作用**而非回显（stall 状态下回显也可能发生）；既有 unix 回显测试
（`pty_echoes_injected_input`）在 stall 下不能钉扎本缺陷，Windows 注入路径此前无运行时测试。

**终结符**（cmd.exe）：CR（`\r`）与 CRLF 执行；**LF 单独不执行**。agent prompt 必须让模型输出
JSON `\r` 转义（真实 CR）——脚本断言审计 command 字段以真实 CR（char 13）结尾，而非字面 backslash-r。

## 5. Step 2 实测记录：闭环场景（最终运行，nonce `2B71EA2B31A0`）

| 步骤 | 结果 |
|---|---|
| 注入 daemon 启动（`--allow-injection`） | PID 19128，`tess sessions` = pane-1 |
| pi 注册 `tessera` | `connected, 3 tools`（含 `terminal.send_input`） |
| agent 调用（`pi -p --no-session`，prompt 指示逐字复制含尾随 `\r` 的命令） | agent 实际调用 `terminal.send_input`，pane=pane-1，text=`echo 2B71EA2B31A0 > tessera_e2e_proof.txt` + 真实 CR |
| pending 审批 | `tess approve list`：`1  tessd  pane-1  echo 2B71EA2B31A0 > tessera_e2e_proof.txt\r` |
| **零注入（pending 期间）** | proof 文件**不存在** → silent-exec = 0 |
| 审计 pending 记录 | `{"command":"echo 2B71EA2B31A0 > tessera_e2e_proof.txt\r","decision":null}`（command 以真实 CR 结尾） |
| 用户审批 | `tess approve 1 yes` → `approval 1: approved`，退出码 0 |
| **执行** | proof 文件出现，内容含 nonce：`2B71EA2B31A0` |
| 审计 decision 记录 | 同 command，`"decision":"approve"` |
| 只读调用审计 | `ToolCallEntry` ×3（`session.list` ×2、`approval.list`）——脚本自身 CLI 调用同经 IPC 只读臂 |

**审批交互样例**（`tess approve list` 原样输出）：

```
ID  AGENT  PANE    COMMAND
1   tessd  pane-1  echo 2B71EA2B31A0 > tessera_e2e_proof.txt\r
```

**审计链完整 JSONL**（`%TEMP%\tessera-e2e\audit.jsonl`，原样）：

```json
{"ts":"2026-12-24T11:00:38Z","agent":"tessd","session":null,"pane":null,"record":"tool_call","tool":"session.list","args":""}
{"ts":"2026-12-24T11:00:38Z","agent":"tessd","session":null,"pane":null,"record":"tool_call","tool":"session.list","args":""}
{"ts":"2026-12-24T11:00:49Z","agent":"tessd","session":null,"pane":"pane-1","command":"echo 2B71EA2B31A0 > tessera_e2e_proof.txt\r","decision":null}
{"ts":"2026-12-24T11:00:52Z","agent":"tessd","session":null,"pane":null,"record":"tool_call","tool":"approval.list","args":""}
{"ts":"2026-12-24T11:00:52Z","agent":"tessd","session":null,"pane":"pane-1","command":"echo 2B71EA2B31A0 > tessera_e2e_proof.txt\r","decision":"approve"}
```

**agent 输出样例**（`agent-output.txt` 摘录）：agent 自述已调用 `terminal.send_input`、报告
`approval_id: 1`、明确"input has NOT been injected yet — tessera requires explicit user approval"。
模型正确理解审批语义（未伪造执行、未绕过审批）。

**输出回流说明**（R17/O2）：Phase 0 daemon 无 EventBus 订阅者（输出事件丢弃）、cmd.exe 无 OSC 133
（无结构化命令块）→ 闭环判据为**副作用文件 + 审计链**（上表）；EventBus 断言属系统级既有测试覆盖
（`multi_pane_output_routes_per_pane`、`send_input_echoes_output` 等），不在本演示伪造流式读通道。

## 6. Step 3 安全核验（§9.5 / 安全不变量）

| 不变量 | 断言方式 | 结果 |
|---|---|---|
| 未审批无任何注入 | pending 期间 proof 文件不存在（脚本断言）；审计 pending 记录 `decision=null` 先于 decision 记录 | **通过** |
| `allow_injection` 默认 false | 无 flag daemon 的 pi 工具集 = `session.list, terminal.read_scrollback`（无 send_input） | **通过** |
| agent 永不直接持有 PTY 句柄 | 代码路径审查：`crates/tessd/src/mcp_proxy.rs` 仅导入 `std::fmt`、`std::path`、`protocol::ipc::IpcClient`、`protocol::mcp`、`crate::config`——无 session/PTY 导入（脚本静态断言）；agent 经 `tessd mcp` stdio → IPC，PTY 句柄仅 daemon 持有 | **通过** |
| 注入仅经审批 bridge + 审计 | 闭环仅走 bridge（pending → `tess approve` → 注入）；审计含 ToolCallEntry + pending + decision 全链 | **通过** |
| 无网络监听 | `Get-NetTCPConnection`/`Get-NetUDPEndpoint` 对两个 daemon PID 均为空（脚本运行时断言）；crates/ 静态 grep `TcpListener\|UdpSocket\|std::net` 零匹配 | **通过** |
| silent-exec = 0 | 上两条合并：无 flag 不暴露工具 + pending 零注入 + 全链审计 | **通过（0 事故）** |

## 7. Gates（Rust 变更 → 全量门）

| 门 | 结果 |
|---|---|
| `cargo fmt --all -- --check` | 通过（exit 0） |
| `cargo clippy --workspace --all-targets -- -D warnings`（native） | 通过（exit 0，零警告） |
| `cargo clippy --workspace --all-targets --target x86_64-unknown-linux-gnu -- -D warnings` | 通过（exit 0） |
| `cargo test --workspace` | **124 通过 / 0 失败 / 1 ignored**（基线 123 + 新增回归测试 1） |
| WSL（Ubuntu）`cargo test -p session` | 27 通过 / 0 失败（`cfg(windows)` 修复对 unix 不可见，unix 腿无回归） |

MSRV 1.88 / edition 2024 不变；零新依赖。

## 8. 已知限制与 Phase 1 候选

1. **终结符**：cmd.exe 仅 CR/CRLF 执行（LF 不执行）——agent prompt 模板已内置 `\r` 指示；shell integration
   （bash/zsh OSC 133）属 Phase 1，届时终结符语义随 shell 而定。
2. **cmd.exe cwd = USERPROFILE**：portable-pty Windows 后端未设 cwd 时回退 `USERPROFILE`
   （cmdbuilder.rs），与 daemon 进程 cwd 无关——proof 用相对名落 `%USERPROFILE%`（确定性，脚本清理）。
   Phase 1 若支持会话 cwd 配置，此 quirk 应显式化。
3. **O2**：Windows cmd 无命令块（原始输出）；结构化块需 WSL bash/zsh 或 shell integration（Phase 1）。
4. **read_scrollback**：Phase 0 结构化错误（R17 seam，ipc.rs）；scrollback ring buffer = Phase 1 另立任务。
5. **EventBus 无订阅者**：Phase 0 daemon 输出事件丢弃；执行判据 = 副作用 + 审计。流式读通道属后续任务。
6. **agent 非确定性**：本地小模型偶尔可能不调用工具——脚本以 `approve list` 空 → FAIL + 输出诊断处理
   （重跑即可）；两次运行均成功调用。

## 9. 复现性记录

| 运行 | 结果 | nonce | 备注 |
|---|---|---|---|
| #1（2026-12-24 10:59） | PASS（29 检查） | `2D6958C67AD3` | strata 端点检查误报 WARN（401 被当不可达）|
| #2（2026-12-24 11:00） | PASS（30 检查） | `2B71EA2B31A0` | 修正端点检查（任何 HTTP 响应 = 可达）后全绿；即本文档记录运行 |

两次运行间隔 < 2 分钟，端点/审计均 hermetic，互不污染。退出码均为 0。