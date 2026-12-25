# Phase 1 Spike Results — ACP client × 双 agent × MCP × zellij × tree-sitter（Task 0）

**Date:** 2026-12-25 · **Environment:** Windows 11 主机（node v26.14.0、PowerShell 5.1）+ WSL2 Ubuntu 26.04.1（kernel 6.18.58.1）
**strata:** `http://127.0.0.1:47831/v1`，Bearer `sk-strata-128-key`，模型 `qwen4-35b-a3b-ud-iq4_xs`（`/v1/models` 实证在列）
**Question:** T0 七步 spike——D8（SDK vs 手写）、D7（双 agent 实跑确认）、两 agent 的 MCP server 支持（T5/T8 上下文投递机制）、ACP client 方法需求清单（T4A/T4B）、zellij 只读机制（T7）、tree-sitter 许可/版本（T3）、ACP v1 wire 细节钉扎。
**Reproduce:** 探针脚本 `acp-probe.mjs`（零依赖 Node ACP v1 client，spawn agent → initialize → session/new → session/prompt，全帧记录 NDJSON wire 文件）与 MCP echo server（零依赖 stdio MCP server）存于 spike 工作目录；本文所有命令均可按 §8 环境复跑。

## 总 CONCLUSION

| 决策点 | 结论 | 依据 |
|---|---|---|
| **D8 ACP SDK** | **包装官方 Rust SDK `agent-client-protocol` 5.10.0**（Apache-2.0，MSRV 1.88.0，edition 2024，`Client.v1()` 一等公民 + `process`/`stdio` feature）；不手写 | §1 |
| **D7 双 agent** | **确认**：pi-acp 0.0.36（npx 接线）+ opencode 2.6.7（原生 `acp`）均完整跑通 initialize→session/new→prompt，strata 零云登录 | §2/§3 |
| **上下文投递（T5/T8）** | **OpenCode：MCP 双通道可用**（配置文件 `opencode.json` **或** `session/new mcpServers` MCP-over-ACP，后者免写用户配置，已实证）；**Pi：仅配置文件通道**（`~/.pi/agent/mcp.json` 用户级实证；pi-acp 0.0.36 **不支持** session/new mcpServers，实证 MISSING）；两者 prompt 内嵌 text/resource_link 块为共同兜底 | §4 |
| **tessd mcp 实测** | `tessd mcp`（stdio 代理 → daemon IPC）被两 agent 真实发现并调用：`session.list` → `{"panes":["pane-1"]}`（pane-1 = daemon 启动时托管的 headless PtyBackend 会话，真实非 stub）；`terminal.send_input` 正确缺席（daemon 无 `--allow-injection` 时不注册） | §4.4 |
| **zellij（T7）** | **0.46.2**（GitHub release musl 二进制安装；Ubuntu 26.04 apt 无包）。只读机制齐备：`zellij events`（JSONL：initial_state 全量 pane 快照 + 增量事件）= 首选事件源；`zellij action dump-screen [--pane-id] [-f]` = 内容捕获；`zellij subscribe --pane-id --format json` = pane 渲染流；`zellij list-sessions` = 会话枚举；`zellij run -- <cmd>` = pane 内起 agent（返回 `terminal_<id>`）。headless 建会话需 pty（`script -qec` 实证；tessd 自有 PtyBackend 可满足） | §5 |
| **tree-sitter（T3）** | 语法包全 MIT、无 MSRV 约束；**核心 crate 钉 `tree-sitter =0.26.13`**（MSRV 1.77）——**0.27.x 要求 MSRV 1.90 > 工作区 1.88，禁用** | §6 |
| **ACP v1 wire（T4）** | framing = **换行分隔 JSON-RPC 2.0**（双 agent 实证 `framingOk:true`）；`protocolVersion` = **整数**（v1 = 1）；client 方法需求清单见 §7.3 | §7 |
| **permission 观测** | 默认配置下两 agent 均**不**发 `session/request_permission`/`fs/*`（内部工具自动放行）；wire 形态按 schema 钉扎（§7.2），T4A/T4B 仍必须实现（agent 可配置为 ask 模式即会发出） | §2/§3/§7 |

---

## 1. Step 1 — ACP Rust SDK 调研（→ D8 定案）

**命令与证据：**

```
> Invoke-RestMethod https://crates.io/api/v1/crates/agent-client-protocol
id=max_version=5.10.0  license(Apache-2.0)  updated=2026-12-22
versions[0..4]: 5.10.0/5.9.0/5.8.0/5.7.0/5.6.1 均 rust_version=1.88.0, yanked=false
repository=https://github.com/agentclientprotocol/rust-sdk  edition=2024
features: process(async-process/rustix/windows-sys), stdio(blocking), schemars,
          unstable_*（含 unstable_protocol_v2 —— v2 为 opt-in draft，默认关闭）
linecounts: Rust 23436 行 / 65 文件

> Invoke-RestMethod https://crates.io/api/v1/crates/agent-client-protocol-schema
max_version=1.26.1（2026-12-22）—— SDK 精确钉版依赖（an = requirement）

> GitHub agentclientprotocol/agent-client-protocol schema/v1/CHANGELOG.md
schema v1 最新 = 1.39.1（2026-12-22）；注意：JSON Schema 修订号（1.39.x）与
Rust schema crate 版本号（1.26.x）是两套编号——基线 D6 所记"1.26.1"为 crate 版本，一致。

> docs.rs/agent-client-protocol/latest（README 摘录）
Client.v1().name("my-client").connect_with(transport, async |cx| {
    cx.send_request(InitializeRequest::new(ProtocolVersion::V1))...
    cx.build_session_cwd()?.block_task().run_until(|SessionSetup { mut session, .. }| {
        session.send_prompt("What is 2 + 2?")?; ...
```

**结论（D8 定案）：包装官方 SDK，不手写。** 理由：

1. **许可合格**：Apache-2.0（工作区 MIT，Apache-2.0 依赖合规；与 rmcp 同族先例）。
2. **MSRV 合格**：1.88.0 = 工作区 `rust-version = "1.88"` 精确吻合；edition 2024 一致。
3. **client 角色一等公民**：`Client.v1()` + session API + `process` feature（`AcpAgent`/`AcpAgentConfig` 子进程托管——tessd 宿主 agent 会话生命周期正需此能力）+ `stdio` transport。手写需重造 JSON-RPC 路由、会话状态机、permission/fs 请求分发、进程树管理——SDK 已覆盖且活跃维护（5.10.0 距 spike 日 3 天）。
4. **v2 隔离良好**：`unstable_protocol_v2` 为 opt-in feature，默认仅 v1——符合 D6"v2 只跟踪不实现"。
5. **钉版**：`agent-client-protocol = "=5.10.0"`（rmcp `=3.17.0` 先例，R13）；其精确钉版 `agent-client-protocol-schema` 随之锁定。
6. 风险记录：SDK  major 版本滚动快（5.x 月内多版）；升级需重跑本 spike §2/§3 回归（wire 帧样本即回归基线）。

**回退路径（不触发）**：若 SDK 未来许可/MSRV 恶化，手写 JSON-RPC over NDJSON 的成本已被本 spike 探明——wire 面极小（§7：initialize/session-new/session-prompt/session-update/request_permission/fs×2），Phase 0 rmcp 经验可复用。

## 2. Step 2 — pi-acp × 本地 Pi × strata 实跑

**接线确认（brief 开放问题）：** 本地 Pi 安装**即** `@earendil-works/pi-coding-agent`——`~/.pi/agent/bin/pi-launcher.js` 第 5 行 `packageName = "@earendil-works/pi-coding-agent"`，install root `~/.pi/agent/install/releases/1.10.0/`。pi-acp 适配器为独立 npm 包（svkozak/pi-acp 0.0.36，MIT，2026-12-09 发布）。实跑采用 OpenHands 文档接线（npx 拉取 pi-acp 0.0.36 + pi-coding-agent **1.11.0**——比本地 1.10.0 新一个 minor，同样工作）：

```
> node acp-probe.mjs --label pi-acp --cmd "npx -y --package=pi-acp --package=@earendil-works/pi-coding-agent pi-acp" --prompt "echo hello"
```

**wire 帧样本**（NDJSON，`>>>` = client→agent，`<<<` = agent→client；全帧存 `wire-piacp.jsonl`）：

```jsonc
>>> {"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,
     "clientCapabilities":{"fs":{"readTextFile":true,"writeTextFile":true},"terminal":false},
     "clientInfo":{"name":"tessera-task0-probe","version":"0.0.1"}}}
<<< {"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,
     "agentInfo":{"name":"pi-acp","title":"pi ACP adapter","version":"0.0.36"},
     "authMethods":[{"id":"pi_terminal_login","name":"Launch pi in the terminal","type":"terminal","args":["--terminal-login"],"env":{}}],
     "agentCapabilities":{"loadSession":true,
       "mcpCapabilities":{"http":false,"sse":false},          // ← 仅 stdio MCP
       "promptCapabilities":{"image":true,"audio":false,"embeddedContext":false},
       "sessionCapabilities":{"list":{},"close":{},"delete":{}}},
     "_meta":{"steering":{"supported":true}}}}
>>> {"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"<tmp>","mcpServers":[]}}
<<< {"jsonrpc":"2.0","id":2,"result":{"sessionId":"01a2ac6e-7133-719f-b019-528f93c01c83",
     "configOptions":[{"type":"select","id":"model","category":"model","currentValue":"strata/qwen4-35b-a3b-ud-iq4_xs",
       "options":[{"value":"strata/qwen4-35b-a3b-ud-iq4_xs",...}]},
      {"type":"select","id":"thought_level","currentValue":"off",...}],
     "models":{"availableModels":[{"modelId":"strata/qwen4-35b-a3b-ud-iq4_xs",...}],"currentModelId":"strata/qwen4-35b-a3b-ud-iq4_xs"},
     "modes":{"currentModeId":"off","availableModes":[{"id":"off",...}]},
     "_meta":{"piAcp":{"startupInfo":"pi v1.11.0\n---\n\n## Skills\n- ...\n## Extensions\n- git:github.com/obra/superpowers\n"}}}}
>>> {"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"01a2ac6e-...","prompt":[{"type":"text","text":"echo hello"}]}}
<<< （session/update 流：agent_thought_chunk ×19、agent_message_chunk ×2、tool_call/tool_call_update、
      session_info_update、usage_update、available_commands_update）
<<< {"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}
```

**结论：**
- 往返完整成功：initialize（0.4–21s，首跑含 npx 解析）→ session/new（<1s）→ prompt（"echo hello" ~4s）→ `stopReason:"end_turn"`。framing = 换行分隔 JSON，全帧可解析（`framingOk:true`）。
- **strata 接线零配置**：pi-acp 读 `~/.pi/agent/settings.json`（`defaultProvider:"strata"`, `defaultModel:"qwen4-35b-a3b-ud-iq4_xs"`）+ `models.json`（strata provider，baseUrl/apiKey 已配），session/new 默认模型即 strata。R18 零云登录达成。
- 模型可经 session config option 切换（`configOptions[].id="model"`，`session/set_config_option`）。
- **注意**：pi-acp 把 startupInfo（pi 版本/skills/extensions 清单）作为**首个 agent_message_chunk 发出**——T4 UI/事件消费需识别并过滤该块（非 agent 真实输出）。
- 观测到的 session/update 扩展类型（超出基础 schema）：`usage_update`、`session_info_update`——T4A 反序列化需容忍未知 update 类型（schema 的 `x-deserialize-default-on-error` 精神）。
- 全程**未**收到 `session/request_permission`、`fs/*`、`terminal/*` 请求（见 §7.3 需求清单）。

## 3. Step 3 — `opencode acp` × strata 实跑

**接线确认：** `opencode` 不在 PATH；CLI 为桌面应用捆绑的 `opencode-cli.exe`（`%LOCALAPPDATA%\Programs\ai.opencode.desktop\opencode-cli.exe`，v2.6.7，`acp` 子命令原生存在：`opencode acp [flags]`，`--login` 仅认证）。strata provider 已在 `~/.config/opencode/opencode.json` 定义（`provider.strata`，`@ai-sdk/openai-compatible`，baseURL + apiKey `sk-strata-128-key`，5 模型含目标模型）——本会话即运行于该配置（strata 实证）。

```
> node acp-probe.mjs --label opencode --cmd "<...>\opencode-cli.exe acp" --prompt "echo hello"
```

**wire 帧样本**（全帧存 `wire-opencode.jsonl`）：

```jsonc
>>> initialize（同 §2）
<<< {"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,
     "agentInfo":{"name":"OpenCode","version":"2.6.7"},
     "agentCapabilities":{"loadSession":true,
       "mcpCapabilities":{"http":true,"sse":false},               // ← 支持 http MCP（session/new 可接）
       "promptCapabilities":{"embeddedContext":true,"image":true},
       "sessionCapabilities":{"additionalDirectories":{},"close":{},"delete":{},"fork":{},"list":{},"resume":{}}},
     "authMethods":[{"id":"opencode-login","name":"Login with opencode","description":"Run `opencode auth login` in the terminal"}],
     "_meta":{"steering":{"supported":true},"opencode/child-session-updates":true}}}
>>> session/new（cwd + mcpServers:[]）
<<< {"jsonrpc":"2.0","id":2,"result":{"sessionId":"ses_d53922da1ffekjP57eRz6FCgVZ",
     "configOptions":[{"id":"model","category":"model","type":"select",
       "currentValue":"strata/qwen4-35b-a3b-ud-iq4_xs",            // ← 默认即 strata 目标模型
       "options":[...lmstudio/opencode/strata 全系...]},
      {"id":"effort","category":"thought_level",...},{"id":"mode","category":"mode",
       "currentValue":"build","options":[{"value":"build",...},{"value":"plan","description":"Read-only agent..."}]}]}}
>>> session/prompt "echo hello"
<<< session/update 流（agent_thought_chunk、agent_message_chunk "Hello! 👋 How can I help you today?"、
      available_commands_update ×N、session_info_update、usage_update、tool_call/tool_call_update（工具任务时））
<<< {"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn",
     "usage":{"inputTokens":8413,"outputTokens":12,"totalTokens":12263,"thoughtTokens":136,"cachedReadTokens":3702},"_meta":{}}}
```

**结论：**
- 往返完整成功（initialize 0.4s → session/new 2.0s → prompt ~6s → `end_turn`）。framing NDJSON 实证。
- **strata 默认模型即目标**：`configOptions.model.currentValue = "strata/qwen4-35b-a3b-ud-iq4_xs"`——无需任何 flag/配置即零云登录跑 strata（全局 opencode.json 生效）。
- prompt 响应携带 `usage{}`（token 计数）——超出基础 schema 的扩展；T4A 需容忍。
- 工具行为实证（`wire-opencode-tools.jsonl`/`wire-opencode-bash.jsonl`）：写/读文件与 `echo TESSERA_PROBE_42` 均经 opencode **内部工具**完成（tool_call kind=edit/read/execute，status pending→in_progress→completed，rawOutput 含 exit code 与输出文本），**不**经 ACP client 的 `fs/*`，也**不**发 permission 请求（默认 build agent 自动放行 bash）。
- session/new 支持 `systemPrompt`（agent 未advertise systemPrompt capability 时按 schema MUST NOT 发——opencode sessionCapabilities 未列 systemPrompt，T4A 发送前需检查）。

## 4. Step 4 — 两 agent 的 MCP server 支持（T5/T8 关键输入）

测试载体：零依赖 stdio MCP echo server（`tessera-mcp-echo.mjs`，工具 `tessera_echo`/`tessera_probe_info`，MCP revision 2024-11-05，独立 sanity 通过）+ 真实 `tessd mcp`（daemon 运行中，命名管道 `\\.\pipe\tessera-tessd`）。

### 4.1 OpenCode —— 配置文件通道（实证）

**机制**：`opencode.json` 的 `mcp.servers`（全局 `~/.config/opencode/opencode.json` 或**项目级 `<session-cwd>/opencode.json`**）：

```json
{"mcp": {"servers": {"tessera-echo": {"type": "local",
  "command": ["node", "C:\\...\\tessera-mcp-echo.mjs"], "enabled": true}}}}
```

（现有全局配置即此形态：gitnexus/rea 两 local server 在跑——本会话实证。）

**实证**（`wire-opencode-mcp.jsonl`，项目级配置 + 全新 cwd）：agent 经 codemode `search("tessera_echo")` 发现工具（path `tools["tessera-echo"].tessera_echo`），调用 `tools["tessera-echo"].tessera_echo({text:"HELLO_FROM_MCP"})` → `"ECHO:HELLO_FROM_MCP"`；`rawOutput.metadata.toolCalls = [{"tool":"tessera-echo.tessera_echo","status":"completed"}]`。模型最终报告精确结果。**发现 + 调用全链路通过。**

### 4.2 OpenCode —— MCP-over-ACP 通道（实证，T5/T8 首选候选）

**机制**：`session/new` 的 `mcpServers` 数组（schema：stdio 形态 `{name, command, args, env[]}` 全字段必填；"All Agents MUST support this transport"）。**免写任何用户/项目配置文件**，server 生命周期随会话。

**实证**（`wire-oc-moa.jsonl`，cwd 为无配置的全新 temp 目录）：

```jsonc
>>> session/new mcpServers=[{"name":"tessera-echo","command":"node",
     "args":["C:\\...\\tessera-mcp-echo.mjs"],"env":[]}]
（agent 发现并调用）tool_call: tessera-echo.tessera_echo({text:"MCP_OVER_ACP_TEST"}) → "ECHO:MCP_OVER_ACP_TEST"
```

**通过。** 另 `mcpCapabilities.http=true` 意味未来可接 http/sse MCP server（session/new 同通道）。

### 4.3 Pi —— 配置文件通道（实证）

**机制**：用户级 `~/.pi/agent/mcp.json`（`{"mcpServers": {"<name>": {"command", "args", "env", "cwd", "exposure", "description", ...}}}`；stdio = `command`+`args`，非 shell 字符串）或项目级 `.pi/mcp.json`（**需 project trust**——headless ACP 会话下不可靠，T5/T8 用用户级）。CLI 管理：`pi mcp add/list/remove`；会话内 `/mcp`。工具命名 `mcp__<server>__<tool>`（非字母数字下划线替换为 `_`）。exposure：`codemode`（默认，脚本可调）/`deferred`/`direct`（直接声明给模型）/`hidden`——T5/T8 建议 `direct`（模型直接可见可调用）。

**实证**（`pi mcp list` + `wire-pi-mcp.jsonl`）：

```
> pi mcp list
tessera-echo: connected, 2 tools (direct, global)
  tools: tessera_echo, tessera_probe_info
```

pi-acp 会话中模型直接调用 `mcp__tessera_echo__tessera_echo({text:"HELLO_FROM_PI_MCP"})` → completed，content `ECHO:HELLO_FROM_PI_MCP`，`rawOutput.details={server:"tessera-echo",tool:"tessera_echo"}`。**发现 + 调用全链路通过。**

### 4.4 Pi/OpenCode × 真实 `tessd mcp`（端到端产品链路）

`tessd daemon`（PID 24792，无 `--allow-injection`）运行中；`tessd mcp` 独立 sanity：

```
<<< initialize → serverInfo {"name":"tessd-mcp","version":"0.0.0","description":"Tessera MCP proxy — terminal sessions via the tessd daemon IPC"}
<<< tools/list → [session.list (readOnlyHint), terminal.read_scrollback (readOnlyHint, {pane, range?})]
     （terminal.send_input 未注册——allow_injection 门控生效，§9.5 ✓）
```

- **OpenCode**（项目配置接 `tessd.exe mcp`）：codemode `tools.search({query:"session.list",namespace:"tessd"})` → `tools.tessd.session_list()` → `{"panes":["pane-1"]}`。两次独立运行一致（`wire-oc-tessd.jsonl`/`wire-oc-tessd-c.jsonl`）。
- **Pi**（用户 mcp.json 接 `tessd.exe mcp`，exposure direct）：`pi mcp list` → `tessd: connected, 2 tools`；pi-acp 会话调用 `mcp__tessd__session_list` → `{"panes":["pane-1"]}`（`wire-pi-tessd2.jsonl`/`wire-pi-tessd-c.jsonl`）。
- **`pane-1` 为真实后端响应**：`tessd daemon` 启动即 `PtyBackend::spawn(default_shell())` 托管一个 headless PTY 会话（daemon.rs:132-138），`session.list` 经 IPC 反映其 pane——Phase 0 链路（agent → MCP → IPC → 后端）端到端真实可用。
- **间歇性失败记录（T5 输入）**：pi×tessd 首次尝试（与 opencode 探针并发启动时）模型报告 tessd 工具 MISSING（仅见 tessera-echo 工具）；随后两次独立/并发尝试均成功（3 中 2）。疑似 MCP server 连接与首 prompt 的启动竞态（pi 文档：首 prompt 仅对 direct server 等待 ≤10s）。**T5/T8 必须在 prompt 派发前做 MCP 就绪检查/重试**（如先 `pi mcp list` 或会话内工具清单确认），不得假设配置即就绪。并发本身未复现冲突（两 agent 同时接同一 daemon 成功）。

### 4.5 Pi —— MCP-over-ACP（实证：不支持）

pi-acp 0.0.36 收到 `session/new mcpServers=[stdio tessera-echo]` 后，模型明确回答 **MISSING**（`wire-pi-moa.jsonl`）——适配器未把 ACP mcpServers 接入其 MCP 运行时（尽管 schema 要求 stdio MUST support；pi-acp mcpCapabilities 仅声明 stdio 传输能力指其**自有**配置通道）。**T5/T8 对 Pi 只能走配置文件通道。**

### 4.6 T5/T8 上下文投递结论（load-bearing）

| Agent | 通道 1：配置文件 | 通道 2：MCP-over-ACP（session/new） | 通道 3：prompt 内嵌 |
|---|---|---|---|
| OpenCode 2.6.7 | ✅ `opencode.json` `mcp.servers`（local/command 数组） | ✅ **实证可用，免配置写入，首选** | ✅ text/resource_link 块（schema baseline MUST） |
| pi-acp 0.0.36 | ✅ `~/.pi/agent/mcp.json`（用户级；exposure direct） | ❌ 实证 MISSING | ✅ 同上 |

**设计含义**：统一投递层 = "per-agent MCP 注册器"——OpenCode 走 session/new mcpServers（tessd 持有 `tessd mcp` 进程生命周期即会话生命周期，最干净）；Pi 走用户级 mcp.json 写入/移除（tessd 管理条目，含就绪等待）；两者共同兜底 = prompt 内嵌 context 块（Context Engine 三层拉取的"推"侧退化路径）。ACP client capabilities（fs/terminal）在实测中**非**上下文投递通道（两 agent 都用内部工具自取文件/命令），但见 §7.3 仍需实现。

## 5. Step 5 — zellij 只读机制（T7）

**安装（WSL Ubuntu 26.04.1，apt 无 zellij 包）：**

```bash
# GitHub release musl 静态二进制（latest 查询 + 下载 + install）
curl -sL https://api.github.com/repos/zellij-org/zellij/releases/latest -o zj-release.json
# tag v0.46.2 → zellij-no-web-x86_64-unknown-linux-musl.tar.gz
tar -xzf zellij.tar.gz && install -m 755 zellij /usr/local/bin/zellij
$ zellij --version
zellij 0.46.2
```

**只读机制逐项实证**（`zj-probe3.sh`/`zj-probe4.sh`，会话 `probe1`/`probe2`）：

1. **headless 建会话需 pty**：`zellij -s probe1 bash -c ...` 直接跑报 `unrecognized subcommand 'bash'` 且无 TTY 不建会话；**`setsid script -qec "zellij -s probe2" /dev/null &` 成功**（script 提供 pty）→ `zellij list-sessions` 显示 `probe2 [Created 1s ago]`。tessd 自有 PtyBackend（portable-pty）天然满足此条件——T7 会话创建可走 daemon 内 pty，无需 script。
2. **`zellij list-sessions`** ✅：会话枚举（含创建时间），无会话时 `No active zellij sessions found.`（rc=0）。
3. **`zellij events`** ✅（**T7 首选事件源**）：JSONL 流。首帧 `initial_state` 全量快照：`{"event":"initial_state","session_name":"probe2","tabs":[...],"panes":[{"pane_id":"terminal_1","title":"bash -c echo ZJ_RUN_TEST_42; sleep 120","terminal_command":"bash -c echo ZJ_RUN_TEST_42; sleep 120","exited":false,...},{"pane_id":"plugin_0",...}],"clients":[...]}`；增量事件类型：`pane_opened/pane_closed/pane_focused/pane_renamed/pane_moved/pane_floating_changed/pane_fullscreen_changed/pane_exited/pane_cwd_changed/pane_command_changed/tab_created/tab_closed/tab_renamed/tab_moved/tab_focused/mode_changed/client_attached/client_detached/session_renamed/session_ending`（`--type` 过滤，`--pane-id`/`--tab-id` 限定）。pane 的 `terminal_command` 字段直接可用于"该 pane 在跑什么"判定。
4. **`zellij action dump-screen`** ✅（内容捕获）：`--pane-id terminal_1` → `ZJ_RUN_TEST_42`；`-f/--full` 全 scrollback；`--path` 落文件；`--ansi` 保留样式。注意 action 的会话定位经全局 `-s`（`zellij -s probe2 action dump-screen`）或当前会话。
5. **`zellij subscribe --pane-id terminal_1 --format json --scrollback`** ✅（pane 渲染流）：`{"event":"pane_update","is_initial":true,"pane_id":"terminal_1","scrollback":[],"viewport":["ZJ_RUN_TEST_42",""]}`——viewport/scrollback 增量推送，raw/json 双格式。
6. **`zellij run -- <cmd>`** ✅（pane 内起进程）：`zellij run --cwd /tmp -- bash -c "echo ZJ_RUN_TEST_42; sleep 120"` → 返回 `terminal_1`（pane id，格式 `terminal_<id>`）——T7 用其在 zellij 会话内启动 agent CLI 并拿到 pane 句柄。
7. **`zellij pipe`**：存在但为 **plugin 管道**（`zellij pipe --plugin file:...wasm --name ... -- payload`，向 WASM 插件发数据）——非只读观测原语，T7 不用。
8. **清理**：`zellij kill-session probe2` ✅（会话消失，list-sessions 归零）。

**T7 结论**：只读观测面 = `events`（事件）+ `dump-screen`/`subscribe`（内容）+ `list-sessions`（枚举）+ `run`（拉起）；全部只读命令不附加客户端、不改 pane 状态（dump/subscribe/events 均为旁观）。版本钉 `zellij =0.46.2`（GitHub release；cargo binstall 未测——release 二进制已满足）。**与 Phase 0 tmux 路径的关系**：tmux control mode 仍是 Windows 先行主路径（Phase 0 已交付）；zellij 为 T7 新增只读观测后端候选，事件模型（JSONL events）比 tmux control mode 事件更结构化。

## 6. Step 6 — tree-sitter 语法包（T3 钉版依据）

**命令：** crates.io API 逐 crate 查询（license + rust_version + 非 yanked 最新）。

| crate | 版本 | license | MSRV | 备注 |
|---|---|---|---|---|
| `tree-sitter` | **钉 `=0.26.13`** | MIT | **1.77** | 0.27.0+（0.27.3 最新）MSRV **1.90 > 工作区 1.88 → 禁用**；0.26.x 系列 MSRV 1.77 全系兼容 |
| `tree-sitter-rust` | 0.24.2 | MIT | （无） | 2026-03 更新 |
| `tree-sitter-typescript` | 0.23.2 | MIT | （无） | 2024-11 更新（含 tsx） |
| `tree-sitter-javascript` | 0.25.0 | MIT | （无） | 2025-09 更新 |
| `tree-sitter-python` | 0.25.0 | MIT | （无） | 2025-09 更新 |
| `tree-sitter-bash` | 0.25.1 | MIT | （无） | 2025-12 更新 |

**结论（T3 钉版清单）：** 五语法包全 MIT、无 MSRV 字段（宽松）——许可逐个审通过（D9"语法包许可逐个审"完成）。核心 runtime 钉 `tree-sitter =0.26.13`；语法包钉上表版本。语法包 crate 经 `tree-sitter-language` crate 暴露 `Language` fn（`tree_sitter_rust::LANGUAGE`），与 runtime 0.26 ABI 兼容（语法包无 MSRV 声明 = 未设下限，构建期验证归 T3）。**风险**：tree-sitter 0.27 的 MSRV 1.90 意味着若工作区未来升 MSRV ≥1.90 可解锁 0.27.x；当前 1.88 锁定 0.26.x。

## 7. Step 7 — ACP v1 wire 细节钉扎 + client 方法需求清单

### 7.1 wire 基础（双 agent 实证 + schema 钉扎）

- **framing**：stdio 上**换行分隔 JSON-RPC 2.0**（每消息一行，无内嵌裸换行；SDK `Lines` transport 同语义）。两 agent 全帧 `JSON.parse` 成功（`framingOk:true` ×7 次运行）。
- **protocolVersion**：**整数**（schema `ProtocolVersion` = uint16；v1 = 1）。initialize 请求带客户端最高版本，响应带协商版本（两 agent 均回 1）。T4A `initialize` 预留版本路由（D6）。
- **schema 快照**：GitHub `schema/v1/schema.json` @ main = **1.39.1**（2026-12-22，本 spike 下载留存）；Rust SDK 5.10.0 钉 `agent-client-protocol-schema =1.26.1`（crate 版本线）。v2 = Preview（SDK `unstable_protocol_v2` feature），**不实现**。
- **方法面**（schema/v1/meta.json）：agent 侧 `initialize/authenticate/session/new/session/load/session/set_mode/session/set_config_option/session/prompt/session/cancel/session/list/session/delete/session/options/session/set_title/session/resume/session/close/logout/auth/status`；client 侧 `session/request_permission/session/update/fs/write_text_file/fs/read_text_file/terminal/create/terminal/output/terminal/release/terminal/wait_for_exit/terminal/kill/elicitation/create/elicitation/complete/auth/status_update`；协议 `$/cancel_request`。
- **session/new**：`{cwd(必填,绝对), mcpServers(必填数组), additionalDirectories?, systemPrompt?, configOptions?}` → `{sessionId, modes?, configOptions?}`。stdio McpServer 形态：`{name, command(绝对路径), args[], env[{name,value}+]}` **四字段全必填**。
- **session/prompt**：`{sessionId, prompt:[ContentBlock]}` → `{stopReason}`；StopReason 枚举 = `end_turn|max_tokens|max_turn_requests|refusal|cancelled`。ContentBlock baseline：`text`、`resource_link`（agent MUST support）；`image`/`embeddedContext` 按 promptCapabilities（opencode 双 true，pi-acp image true/embeddedContext false）。
- **session/request_permission**（agent→client）：`{sessionId, toolCall:ToolCallUpdate, options:[{optionId,name,kind}]}`，kind ∈ `allow_once|allow_always|reject_once|reject_always`；响应 `{outcome:{outcome:"selected",optionId} | {outcome:"cancelled"}}`（取消时 client MUST 对 pending permission 请求回 cancelled）。
- **fs/read_text_file**：`{sessionId, path, line?, limit?}` → `{content}`；**fs/write_text_file**：`{sessionId, path, content}` → `{}`。仅当 client initialize 声明 `fs.readTextFile/writeTextFile` 时 agent 可用。
- **session/update** 通知：`{sessionId, update:{sessionUpdate:<type>, ...}}`；基础类型 `user_message_chunk|agent_message_chunk|agent_thought_chunk|tool_call|tool_call_update|plan|available_commands_update|...`；实测扩展 `usage_update|session_info_update`（两 agent）。ToolCallUpdate 增量字段：`toolCallId` 必填，`kind/status/title/name/content/locations/rawInput/rawOutput` 选填；ToolKind = `read|edit|delete|move|search|execute|think|fetch|switch_mode|other`。
- **initialize 响应 capabilities**（实测）：opencode `{loadSession:true, mcpCapabilities:{http:true,sse:false}, promptCapabilities:{embeddedContext:true,image:true}, sessionCapabilities:{additionalDirectories,close,delete,fork,list,resume}}` + `_meta.steering`；pi-acp `{loadSession:true, mcpCapabilities:{http:false,sse:false}, promptCapabilities:{image:true,embeddedContext:false}, sessionCapabilities:{list,close,delete}}` + authMethods（opencode-login / pi_terminal_login terminal 型）。

### 7.2 permission/fs 实测空白与处理

默认配置下两 agent 的所有实测任务（echo/写读文件/shell 执行）均**未**发出 `session/request_permission` 或 `fs/*`（内部工具自动放行；opencode bash 实证 exit 0 直接执行）。形态按 §7.1 schema 钉扎。**T4A/T4B 仍必须实现**：① agent 权限可配置为 ask（opencode permission 配置存在，默认非 ask）；② ApprovalBridge 统一收敛（§4.6:262）要求 ACP permission 与 MCP 注入审批同一路径；③ 取消语义（session/cancel → pending permission 回 cancelled → prompt 回 `stopReason:cancelled`）为 schema MUST。

### 7.3 ACP client 端方法需求清单（T4A/T4B 按此实现）

**必须（baseline）：**
1. `initialize` 响应处理 + capabilities 解析（含 `_meta` 容忍未知字段）。
2. `session/new`（cwd 绝对路径；mcpServers 按 §4.6 策略填充）+ `sessionId` 管理。
3. `session/prompt`（text 块起步；resource_link 块为 Context Engine 推送通道候选）。
4. `session/update` 通知消费（chunk 流式、tool_call/tool_call_update 状态机、未知类型跳过）。
5. `session/request_permission` 处理 → ApprovalBridge（§7.2）。
6. `session/cancel` 发出（取消）+ pending permission 回 cancelled + 接受 `stopReason:cancelled`。
7. `$/cancel_request` 发出能力（SDK 自带）。

**应当（advertise + 实现，成本低、agent 可能调用）：**
8. `fs/read_text_file` + `fs/write_text_file`（initialize 声明 fs caps；实测两 agent 未用，但 schema client 方法面成员，且 Phase 0 审批模型下 write 应过 bridge）。
9. `session/load`（loadSession=true 双方都有；会话恢复/审计重放候选）。

**可选（暂不 advertise）：**
10. `terminal/*`（initialize `terminal:false`；T7 zellij/tessd 路径已覆盖终端观测，ACP terminal 能力重复——除非未来 agent 需要 client 托管终端）。
11. `elicitation/*`（未测；agent 未发）。
12. `session/set_mode`/`session/set_config_option`（opencode mode=build/plan、pi thought_level——T8 treatment 臂若需固定只读模式可用 plan mode，留待 T8 设计）。

## 8. D7 确认 + 回退候选 + 复现环境

**D7 确认：pi-acp（主）+ opencode acp（副）双双实跑通过，无需回退。** 回退候选可用性速查（未深入）：`vtcode` 0.194.0（crates.io，MIT OR Apache-2.0，Rust 原生 ACP）；`@qwen-code/qwen-code` 0.31.1（npm，OpenAI-compatible → strata）。

**复现环境清单：**
- Windows：node v26.14.0（`C:\Program Files\nodejs`）；opencode CLI = `%LOCALAPPDATA%\Programs\ai.opencode.desktop\opencode-cli.exe` v2.6.7（不在 PATH，桌面应用捆绑）；pi = `~\.pi\agent\bin\pi.cmd`（@earendil-works/pi-coding-agent 1.10.0）；pi-acp 经 `npx -y --package=pi-acp --package=@earendil-works/pi-coding-agent pi-acp`（拉 pi-acp 0.0.36 + pi-coding-agent 1.11.0）。
- strata：`http://127.0.0.1:47831/v1` + `sk-strata-128-key`（`/v1/models` 实证）；Pi 默认经 `~/.pi/agent/settings.json`；OpenCode 经 `~/.config/opencode/opencode.json` provider.strata。
- WSL：Ubuntu 26.04.1；zellij 0.46.2（`/usr/local/bin/zellij`，GitHub release musl）；`/root/repro` 仓库克隆未动（本 spike 未需同步——无产品代码改动）。
- tessd：`target\debug\tessd.exe`（已构建）；daemon 命名管道 `\\.\pipe\tessera-tessd`；审计 `%LOCALAPPDATA%\tessera\audit.jsonl`。
- 探针工件（spike 工作目录 `%TEMP%\acp-spike\`）：`acp-probe.mjs`（ACP client 探针）、`tessera-mcp-echo.mjs`（MCP echo server）、`analyze-wire.mjs`（wire 分析）、`wire-*.jsonl`（全帧记录 ×10 运行）、`zj-*.sh`（zellij 探针）、`schema.json`+`meta.json`（ACP v1 schema 1.39.1 留存）。

## 9. 问题与关注项（移交 T1+）

1. **pi×MCP 启动竞态**（§4.4）：3 次中 1 次工具 MISSING——T5/T8 必须做 prompt 前 MCP 就绪检查/重试，不得假设配置即就绪。
2. **pi-acp startupInfo 块**（§2）：首 agent_message_chunk 为适配器自报信息——T4 事件消费需过滤，否则污染会话转录/审计。
3. **schema 版本双线**（§7.1）：JSON Schema 1.39.x vs Rust crate 1.26.x——文档/注释统一注明"crate 版本"避免混淆（基线 D6 已用 crate 版本号，一致）。
4. **tree-sitter 0.27 MSRV 1.90**（§6）：T3 钉 0.26.13；若工作区 MSRV 升级需同步评估。
5. **opencode CLI 分发**：桌面捆绑 exe 路径非标准（不在 PATH）——T4B 宿主 spawn 逻辑需可配置 opencode 可执行文件路径（注册表/配置项），不得硬编码。
6. **pi-acp 版本漂移**：npx 拉 1.11.0（本地 1.10.0）——T4B 若要求版本确定性，需钉 npx package 版本或接本地安装（`--package=@earendil-works/pi-coding-agent@1.10.0` 形态待验证）。
7. **usage_update/session_info_update** 为 agent 扩展 update 类型（非基础 schema）——T4A 反序列化必须容忍未知 sessionUpdate 类型（不得 fail-closed 于未知枚举）。
8. **MCP-over-ACP 仅 OpenCode**（§4.5）：pi-acp 忽略 session/new mcpServers——T5/T8 双通道注册器必须 per-agent 分流（§4.6 表）。