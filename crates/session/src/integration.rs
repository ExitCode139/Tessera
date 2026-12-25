//! Shell integration 注入组件（设计文档 §4.5(1)，Task 3）。
//!
//! 职责：
//! 1. 生成 bash/zsh 集成脚本：输出 OSC 133 标记（BEL 终止）+ 退出码 +
//!    prompt 中嵌入 cwd；
//! 2. 将脚本写入用户缓存目录（平台适当、用户私有；路径约定沿用
//!    `tessd::config` 的哲学——XDG/LOCALAPPDATA 优先、`~/.tessera/` 回退。
//!    本 crate 不依赖 tessd，故约定在此本地重实现，见 [`integration_dir`]）；
//! 3. 经 [`SessionBackend::send_input`] 发送逐 shell 引导命令
//!    （[`bootstrap_command`]：bash/zsh `source`、fish `and source`、
//!    PowerShell dot-source；行终结符约定见模块文档表格）。
//!
//! 标记契约（Task 5 解析器消费本格式；`tests/integration.rs` 钉死）：
//!
//! | 标记 | 含义 | 发出时机 |
//! |---|---|---|
//! | `ESC]133;A\a` | prompt 开始 | 其后紧跟 prompt 文本（含 cwd） |
//! | `ESC]133;B\a` | 命令开始 | Enter 后、命令执行前 |
//! | `ESC]133;C\a` | 命令输出结束 | 命令完成后 |
//! | `ESC]133;D;<exit_code>\a` | 命令退出码 | 紧随 C |
//!
//! 每命令块的字节流顺序：**A → B → 输出 → C → D**。
//!
//! 机制：bash 用 `PROMPT_COMMAND`（发 C/D/A）+ `PS0`（发 B）；
//! zsh 用 `precmd_functions`（发 C/D/A）+ `preexec_functions`（发 B）；
//! fish 用 `fish_prompt` override（发 A + cwd prompt）、`fish_preexec` 发 B、
//! `fish_postexec` 发 D;`$status`（**有意不发 C**——见 [`fish_script`]）；
//! PowerShell 用 `prompt` override（发 C/D/A + cwd prompt）、PSReadLine
//! `AddToHistoryHandler` 发 B——见 [`powershell_script`]。
//!
//! # 注入行终结符约定（per-shell，T6 钉扎）
//!
//! [`SessionBackend::send_input`] 写原始字节、不做转换——引导命令的 Enter
//! 终结符由 shell/平台决定：
//!
//! | shell | 终结符 | 依据 |
//! |---|---|---|
//! | bash/zsh | `\n` | Unix PTY 规范模式 LF = 行终结（既有 e2e 钉死） |
//! | fish | `\n` | fish 4.2.1 PTY 实证 LF/CR 均接受（取 LF 与 bash 一致） |
//! | PowerShell | `\r` | Windows 控制台行输入 Enter = CR（ConPTY e2e 钉死；LF 不终结 PS 行） |
//! | cmd.exe | `\r`/`\r\n` | **文档注记**：cmd 行读取器要求 CR（或 CRLF）终结——
//!   注入 cmd 序列若用裸 LF 不会被当作 Enter（Phase 0 修复口径；T8 harness
//!   沿用该修复）。cmd 无集成脚本（[`Shell`] 无 cmd 变体），此注记约束未来
//!   cmd 集成/手工注入。 |
//!
//! **已知限制（Phase 0，已记录）**：bash integration 需要 bash ≥ 4.4
//! （`PS0` 自 4.4 引入）。macOS 系统 bash 3.2 会静默忽略 `PS0` 赋值，
//! 退化为 A→prompt→output→C→D（无 B 标记）。macOS 是 Phase 0 指定平台；
//! DEBUG-trap preexec 回退方案 = Phase 1 候选（本轮不实现）。
//!
//! **已知限制（T6，PowerShell）**：dot-source 集成脚本受执行策略约束——
//! Windows PowerShell 5.1 默认 Restricted 时 dot-source `.ps1` 被阻止
//! （实证），守护进程须以 `-ExecutionPolicy Bypass` spawn（或用户调整策略）；
//! PS 7.x 默认 RemoteSigned（本地脚本允许）。被阻止时 shell 从未 source 脚本
//! → 无标记 → 下游 `structured=false`（诚实退化，不伪造）。
//!
//! **已知限制（fix round，PowerShell 静默丢失）**：连续重复命令——PSReadLine
//! `HistoryNoDuplicates`（默认 ON）在 `AddToHistoryHandler` **之前**短路纯空白与
//! 连续重复行 → 该命令无 B → 下一 prompt 只发 A → echo+输出累积在开放块 prompt
//! 段、被下一 PromptStart 替换 → **该块静默丢失**（不发出，甚至非 `structured=false`）。
//! 无干净的免 dedup 钩子（改 `HistoryNoDuplicates` = 用户可见历史副作用）；
//! alternate B source = follow-up/T8 候选（功能缓解经评审裁决延期）。
//!
//! **已知限制（fix round，fish 版本边界）**：验证范围 = fish 3.x + 4.0–4.2.x
//! （钉扎 4.2.1）。fish ≥ 4.3 原生发无参数 `133;B`（prompt **末尾**）→ 解析器
//! 认（严格体匹配）→ 键入前 `seen_b` → echo+输出落 body 段、prompt 段无换行 →
//! `real_stream=false` → 合成模型（command=echo+输出拼接、output=空——静默
//! 误归属）。解析器侧原生 vs 脚本 B 判别 = **延期**（T2/T3 `osc133.rs`/
//! `blocks.rs` 稳定关键面，评审裁决划出 T6；T8 候选）。子情形：fish 4.0.0
//! 原生 C 早于 `cmdline_url` 参数——裸 `133;C` 被当 OutputEnd → output 字段空
//! （块仍闭合；command/cwd/exit  intact）。
//!
//! **已知限制（fix round，fish 环境依赖）**：prompt 经 `prompt_pwd`（系统函数）
//! 渲染 cwd——极简 fish 安装缺之则 prompt 渲染失败 → 无 A 标记 → 静默
//! `structured=false`（诚实退化）。fish e2e 用 `--no-config`（fish 4.x 专属
//! 选项）：3.x 主机上 spawn 失败而非跳过——有意钉扎的脆弱性，记录在案。

use std::fmt;
use std::path::{Path, PathBuf};

use crate::{PaneId, SessionBackend};

/// shell integration 识别的 shell 族（Phase 0：bash/zsh；T6：fish/PowerShell）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    /// GNU bash。
    Bash,
    /// zsh。
    Zsh,
    /// fish（T6；验证范围 3.x + 4.0–4.2.x，钉扎 4.2.1——fish ≥ 4.3 原生
    /// 无参数 B（prompt 末尾）致 echo/输出误归属，解析器侧处理经评审裁决延期
    /// （T8 候选），见 [`fish_script`]）。
    Fish,
    /// PowerShell（T6；pwsh 7.x 与 Windows PowerShell 5.1 均支持——
    /// PSReadLine `AddToHistoryHandler` 自 2.0.0 起可用，见 [`powershell_script`]）。
    PowerShell,
    /// 未识别的 shell：无对应集成脚本。预留给出后端原生报告 pane shell
    /// 但无法分类的场景（Task 4+）；[`detect_shell`] 对未识别输入返回
    /// `None` 而非本变体。
    Unknown,
}

/// [`inject_into`] 失败的错误类型。
#[derive(Debug)]
pub enum IntegrationError {
    /// 集成脚本写入用户缓存目录失败。
    ScriptWrite {
        /// 目标脚本路径。
        path: PathBuf,
        /// 底层 IO 错误。
        source: std::io::Error,
    },
    /// 未识别的 shell，无对应集成脚本（显式拒绝，不静默成功）。
    UnsupportedShell {
        /// 传入的 shell。
        shell: Shell,
    },
    /// 经 `SessionBackend::send_input` 注入引导命令失败。
    SendInput {
        /// 目标 pane。
        pane: PaneId,
        /// 后端报告的错误。
        source: String,
    },
}

impl fmt::Display for IntegrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ScriptWrite { path, source } => write!(
                f,
                "failed to write integration script to {}: {source}",
                path.display()
            ),
            Self::UnsupportedShell { shell } => {
                write!(f, "no shell integration for {shell:?}")
            }
            Self::SendInput { pane, source } => {
                write!(f, "failed to inject bootstrap into pane {pane}: {source}")
            }
        }
    }
}

impl std::error::Error for IntegrationError {}

/// 用户主目录：`HOME`（Unix 惯例）/ `USERPROFILE`（Windows）。
/// 与 `tessd::config::home_dir` 同约定（本 crate 不依赖 tessd，本地实现）。
fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .expect("无法解析主目录；请设置 HOME 或 USERPROFILE")
}

/// 集成脚本的用户缓存目录（平台适当、用户私有）。
///
/// 路径约定沿用 `tessd::config` 的哲学（环境变量优先、用户私有目录回退）：
/// - Unix：`$XDG_CACHE_HOME/tessera/`，缺失时回退 `~/.tessera/`；
/// - Windows：`%LOCALAPPDATA%\tessera\`，缺失时回退 `~/.tessera/`。
#[cfg(unix)]
fn integration_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(|dir| PathBuf::from(dir).join("tessera"))
        .unwrap_or_else(|| home_dir().join(".tessera"))
}

/// Windows 版本：路径约定同上方 cfg(unix) 版本注释
/// （`%LOCALAPPDATA%\tessera\` 优先、`~/.tessera/` 回退）。
#[cfg(windows)]
fn integration_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(|dir| PathBuf::from(dir).join("tessera"))
        .unwrap_or_else(|| home_dir().join(".tessera"))
}

/// `shell` 的集成脚本落盘路径（用户缓存目录 + `integration.<ext>`）。
///
/// [`Shell::Unknown`] 无对应脚本，返回 `None`。
pub fn integration_script_path(shell: Shell) -> Option<PathBuf> {
    let file_name = match shell {
        Shell::Bash => "integration.bash",
        Shell::Zsh => "integration.zsh",
        Shell::Fish => "integration.fish",
        Shell::PowerShell => "integration.ps1",
        Shell::Unknown => return None,
    };
    Some(integration_dir().join(file_name))
}

/// 生成 bash 集成脚本（内容契约见模块文档与 `tests/integration.rs`）。
///
/// 机制：
/// - `PROMPT_COMMAND`（prompt 前钩子）：发 `C`（上一命令输出结束）、
///   `D;<exit_code>`（上一命令退出码）、`A`（本 prompt 开始）；
/// - `PS0`（Enter 后、命令执行前展开输出）：发 `B`；
/// - `PS1` 嵌入 cwd（`\w`，每次 prompt 重新展开）；
/// - `__tessera_loaded` 守卫防双重 source（如守护进程重启后重复注入）
///   导致钩子重复注册。
pub fn bash_script() -> &'static str {
    r#"# Tessera shell integration — bash (design §4.5(1)).
# Emits BEL-terminated OSC 133 markers so the Tessera parser can segment
# command blocks: A=prompt start, B=command start, C=output end, D=<exit_code>.
# Per-block stream order: A <prompt text with cwd> B <output> C D;<code>.
# Mechanism: PROMPT_COMMAND emits C/D/A; PS0 emits B. Task 5 consumes this format.
# Requires bash >= 4.4 (PS0). macOS system bash 3.2 degrades to
# A->prompt->output->C->D (no B marker). Recorded Phase-0 known limitation;
# DEBUG-trap preexec fallback = Phase-1 candidate.

# Guard against double-sourcing (re-injection after daemon restart).
[ -n "${__tessera_loaded:-}" ] && return 0
__tessera_loaded=1

__tessera_prompt_command() {
    local __tessera_rc=$?
    if [ -n "${__tessera_started:-}" ]; then
        printf '\033]133;C\a'
        printf '\033]133;D;%d\a' "$__tessera_rc"
    fi
    __tessera_started=1
    printf '\033]133;A\a'
}
PROMPT_COMMAND=__tessera_prompt_command
PS0=$'\033]133;B\a'
PS1='\w \$ '
"#
}

/// 生成 zsh 集成脚本（内容契约见模块文档与 `tests/integration.rs`）。
///
/// 机制：
/// - `precmd_functions` 钩子（prompt 前）：发 `C`、`D;<exit_code>`、`A`
///   （与 bash 的 PROMPT_COMMAND 等价）；
/// - `preexec_functions` 钩子（Enter 后、命令执行前）：发 `B`；
/// - `PS1` 嵌入 cwd（`%~`，home 下缩写为 `~`；zsh 用 `%`-转义，勿用 bash
///   的 `\w`——反斜杠序列在 zsh 中原样渲染）；
/// - `__tessera_loaded` 守卫防双重 source。
pub fn zsh_script() -> &'static str {
    r#"# Tessera shell integration — zsh (design §4.5(1)).
# Emits BEL-terminated OSC 133 markers so the Tessera parser can segment
# command blocks: A=prompt start, B=command start, C=output end, D=<exit_code>.
# Per-block stream order: A <prompt text with cwd> B <output> C D;<code>.
# Mechanism: precmd_functions emits C/D/A; preexec_functions emits B.
# Task 5 consumes this format (identical to the bash script).

# Guard against double-sourcing (re-injection after daemon restart).
[[ -n "${__tessera_loaded:-}" ]] && return 0
__tessera_loaded=1

__tessera_preexec() {
    printf '\033]133;B\a'
}

__tessera_precmd() {
    local __tessera_rc=$?
    if [ -n "${__tessera_started:-}" ]; then
        printf '\033]133;C\a'
        printf '\033]133;D;%d\a' "$__tessera_rc"
    fi
    __tessera_started=1
    printf '\033]133;A\a'
}

preexec_functions+=(__tessera_preexec)
precmd_functions+=(__tessera_precmd)
# zsh 用 %~ 嵌入 cwd（home 下缩写为 ~）。勿用 bash 的 \w：zsh 不认反斜杠
# 转义，会原样渲染。
PS1='%~ $ '
"#
}

/// 生成 fish 集成脚本（内容契约见模块文档与 `tests/integration.rs`）。
///
/// 机制（钉扎 fish 4.2.1：`return` 于 sourced 脚本顶层有效、`printf` 支持
/// `\033`/`\a` 转义、事件时序均经 WSL 实证）：
/// - `fish_prompt` override：发 `A`，随后渲染 `<cwd> $ ` prompt（`prompt_pwd`
///   home 缩写；镜像 bash PS1 / zsh PS1 override——守护进程管理的 pane 获得
///   确定性 prompt，cwd 落在 A→B 段供解析器提取）；
/// - `fish_preexec`（Enter 后、命令执行前）：发 `B`；
/// - `fish_postexec`（命令完成）：发 `D;<$status>`。**有意不发 `C`**：
///   - fish ≥ 4 原生在 `fish_postexec` 事件触发**之前**发 `OSC 133;D;<code>`
///     （WSL fish 4.2.1 实证）；解析器在首个 D 处闭合块、对无开放块的第二个
///     D 忽略——故本脚本的 D 在 fish 4.x 为 no-op、在 fish 3.x（无原生标记）
///     闭合块：覆盖 fish 3.x 与 4.0–4.2.x（验证范围，钉扎 4.2.1）；
///   - 若在 postexec 发 C，fish 4.x 下原生 D 闭合块后 C 会新开放块、其后的
///     D 再发出重复块（计数污染）；C 对真实流提取非必要（B..D = 输出）。
/// - fish 4.x 原生 `133;A;click_events=1` / `133;C;cmdline_url=...` 携带参数；
///   解析器对标记体严格匹配（`context::osc133`）→ 原生参数化标记被忽略，
///   与本脚本的无参数标记不冲突（接口测试钉死共存解析）。
/// - **版本边界（fix round Important 2）**：fish ≥ 4.3 原生发无参数 `133;B`
///   （prompt **末尾**）——解析器认（严格体匹配）→ 键入前 `seen_b` → echo+
///   输出落 body 段、prompt 段无换行 → `real_stream=false` → 合成模型
///   （command=echo+输出拼接、output=空——静默误归属）。解析器侧原生 vs
///   脚本 B 判别 = 延期（T2/T3 `osc133.rs`/`blocks.rs` 稳定关键面，评审裁决；
///   T8 候选）。子情形：fish 4.0.0 原生 C 早于 `cmdline_url` 参数——裸
///   `133;C` 被当 OutputEnd → output 路由至尾部 → output 字段空（块仍闭合；
///   command/cwd/exit 完好）。
/// - **环境依赖（fix round Minor 4）**：prompt 经 `prompt_pwd`（系统函数）
///   渲染 cwd——极简 fish 安装缺之则 prompt 渲染失败 → 无 A 标记 → 静默
///   `structured=false`（诚实退化，不伪造）。
/// - `__tessera_loaded` 守卫防双重 source（守护进程重启后重复注入）。
pub fn fish_script() -> &'static str {
    r#"# Tessera shell integration — fish (design §4.5(1)).
# Emits BEL-terminated OSC 133 markers so the Tessera parser can segment
# command blocks: A=prompt start, B=command start, C=output end, D=<exit_code>.
# Per-block stream order: A <prompt text with cwd> B <output> C D;<code>.
# Mechanism (pinned against fish 4.2.1; `return` in sourced scripts and
# printf \033/\a escapes verified there):
# - fish_prompt override emits A, then renders the "<cwd> $ " prompt
#   (mirrors the bash PS1 / zsh PS1 override: daemon-managed panes get a
#   deterministic prompt carrying cwd in the A->B segment);
# - fish_preexec (Enter pressed, before execution) emits B;
# - fish_postexec (command finished) emits D;<$status>. C is intentionally
#   NOT emitted: fish >= 4 natively emits `OSC 133;D;<code>` BEFORE this event
#   fires; the parser closes a block at the first D and ignores a second D
#   when no block is open — so the D emitted here is a no-op on fish 4.x and
#   closes the block on fish 3.x (no native markers). Emitting C in postexec
#   would instead duplicate a block on fish 4.x, and C is not needed for
#   real-stream extraction (B..D = output).
# - fish 4.x native `133;A;click_events=1` / `133;C;cmdline_url=...` markers
#   carry parameters; the Tessera parser matches marker bodies strictly and
#   ignores them — no conflict with the parameter-less markers emitted here.
# Version boundary (review fix round): verified on fish 3.x + 4.0-4.2.x
# (pinned 4.2.1). fish >= 4.3 emits a native parameter-less B at prompt END;
# the parser honors it -> echo/output misattribution (silent). Parser-side
# handling is deferred (T8 candidate). fish 4.0.0's native C lacks the
# cmdline_url parameter -> a bare 133;C is honored as OutputEnd -> empty
# output field (block still closes; command/cwd/exit intact).

# Guard against double-sourcing (re-injection after daemon restart).
if set -q __tessera_loaded
    return 0
end
set -g __tessera_loaded 1

function __tessera_preexec --on-event fish_preexec
    printf '\033]133;B\a'
end

function __tessera_postexec --on-event fish_postexec
    printf '\033]133;D;%d\a' $status
end

function fish_prompt
    printf '\033]133;A\a'
    printf '%s $ ' (prompt_pwd)
end
"#
}

/// 生成 PowerShell 集成脚本（内容契约见模块文档与 `tests/integration.rs`）。
///
/// 机制（钉扎 PSReadLine 文档 + PS 5.1（PSReadLine 2.0.0）/ PS 7.7（2.4.5）
/// 实证——`AddToHistoryHandler` 两版本可用，非 PS7 专属）：
/// - `prompt` override：上一命令后发 `C` + `D;<exit code>`（闭合上一块），
///   再发 `A`，返回 `<cwd> $ ` prompt 文本（镜像 bash PROMPT_COMMAND 的
///   C/D/A + PS1 模式；cwd = `(Get-Location).ProviderPath`）；
/// - PSReadLine `AddToHistoryHandler`（行接受 = 命令开始）：发 `B`、置开放块
///   标志、**返回 `GetDefaultAddToHistoryOption($Line)`**——保留 PSReadLine
///   默认加史决策，含敏感正则 → `MemoryOnly`（fix round 探针实证：
///   `password=`/`token=`/`secret` 行 → MemoryOnly、普通行 → MemoryAndFile，
///   PSReadLine 2.0.0 与 2.4.5 一致）。`return $true` 会强制 MemoryAndFile →
///   敏感行持久化到 history.txt（secret 磁盘泄漏）——fix round Minor 2 修复；
/// - 退出码：`$?` 于 prompt 体**首件事**捕获（函数调用边界保留 `$?`，但赋值
///   会重置它——PS 5.1/7.7 实证）；D 码 = `$?` 为真时 0、否则
///   `$LASTEXITCODE`。**已知限制**：失败的 PS cmdlet（管道无原生命令）报告
///   滞留的 `$LASTEXITCODE`——PS cmdlet 失败不携带退出码（best effort）；
///   Ctrl-C 中断同样报滞留 `$LASTEXITCODE`（fix round Minor 5）。
/// - **已知限制（fix round Important 1，静默丢失）**：连续重复命令——
///   PSReadLine `HistoryNoDuplicates`（默认 ON）在 handler **之前**短路 →
///   无 B → 下一 prompt 只发 A → echo+输出累积在开放块 prompt 段、被下一
///   PromptStart 替换 → **该块静默丢失**（不发出，甚至非 `structured=false`）。
///   alternate B source = follow-up/T8 候选（功能缓解经评审裁决延期）。
/// - **诚实退化**：PSReadLine 或其 `AddToHistoryHandler` 不可用 → 不发任何
///   标记（守卫先于钩子注册与 prompt 定义）——收集器见无标记流、产出
///   `structured=false` 块。绝不伪造部分结构（silent-exec=0 族不变量）。
/// - **注入注记**：dot-source 受执行策略约束（5.1 默认 Restricted 时阻止；
///   见模块文档"注入行终结符约定"与已知限制）；引导命令以 CR 终结。
/// - `__tessera_loaded` 守卫防双重 source。
pub fn powershell_script() -> &'static str {
    r#"# Tessera shell integration — PowerShell (design §4.5(1)).
# Emits BEL-terminated OSC 133 markers so the Tessera parser can segment
# command blocks: A=prompt start, B=command start, C=output end, D=<exit_code>.
# Per-block stream order: A <prompt text with cwd> B <output> C D;<code>.
# Mechanism (pinned against PSReadLine 2.0.0 on PS 5.1 and 2.4.5 on PS 7.7):
# - prompt override: after a command, emits C + D;<exit code> closing the
#   previous block, then A; returns the "<cwd> $ " prompt text (mirrors the
#   bash PROMPT_COMMAND C/D/A + PS1 pattern);
# - PSReadLine AddToHistoryHandler (line accepted = command start): emits B,
#   flags the open block, and returns GetDefaultAddToHistoryOption($Line) —
#   preserving PSReadLine's default add-to-history decision (probed: lines
#   matching its sensitive regex -> MemoryOnly, NOT written to history.txt;
#   plain lines -> MemoryAndFile — same on PSReadLine 2.0.0 and 2.4.5);
# - Known limitation (silent loss): consecutive duplicate commands are
#   short-circuited by PSReadLine HistoryNoDuplicates BEFORE the handler
#   runs -> no B marker -> that command's block record may be silently lost
#   (never emitted, not even structured=false). An alternate B source is a
#   follow-up/T8 candidate.
# - exit code: $? is captured as the FIRST thing in prompt (the function-call
#   boundary preserves it, but assignments reset it — pinned against PS 5.1 +
#   7.7). D code = 0 when $? else $LASTEXITCODE. Known limitation: a failing
#   PS cmdlet (no native command in the pipeline) reports a stale
#   $LASTEXITCODE — PS cmdlet failures carry no exit code (best effort);
#   Ctrl-C interruption likewise reports the stale $LASTEXITCODE.
# - Honest degradation: if PSReadLine or its AddToHistoryHandler is
#   unavailable, NO markers are emitted at all — the collector sees an
#   unmarked stream and produces structured=false blocks. Structure is never
#   fabricated (silent-exec=0 family invariant).
# - Injection note: dot-sourcing this script is subject to PowerShell
#   execution policy (Windows PowerShell 5.1 defaults to Restricted, where
#   dot-sourcing .ps1 is blocked — spawn with -ExecutionPolicy Bypass; PS 7.x
#   defaults to RemoteSigned, local scripts allowed). When blocked the shell
#   never sources the script -> honest structured=false degradation.

# Guard against double-sourcing (re-injection after daemon restart).
if ($null -ne (Get-Variable -Name __tessera_loaded -Scope Global -ErrorAction SilentlyContinue)) {
    return
}
Set-Variable -Name __tessera_loaded -Scope Global -Value 1

# B-hook availability (honest degradation: no PSReadLine -> no markers).
$setOption = Get-Command Set-PSReadLineOption -ErrorAction SilentlyContinue
if ($null -eq $setOption) {
    return
}
if (-not $setOption.Parameters.ContainsKey('AddToHistoryHandler')) {
    return
}

Set-PSReadLineOption -AddToHistoryHandler {
    param([string]$Line)
    [Console]::Out.Write("`e]133;B`a")
    $global:__tessera_started = $true
    return [Microsoft.PowerShell.PSConsoleReadLine]::GetDefaultAddToHistoryOption($Line)
}

function global:prompt {
    # Capture $? FIRST: assignments reset $?, the function-call boundary
    # preserves it (pinned against PS 5.1 + 7.7).
    $ok = $?
    if ($global:__tessera_started) {
        $global:__tessera_started = $false
        $code = 0
        if (-not $ok) {
            $code = $LASTEXITCODE
        }
        [Console]::Out.Write("`e]133;C`a")
        [Console]::Out.Write("`e]133;D;$code`a")
    }
    [Console]::Out.Write("`e]133;A`a")
    return "$((Get-Location).ProviderPath) $ "
}
"#
}

/// 按 spawn pane 所用的 shell 二进制（路径或裸名）检测 shell 族。
///
/// # 签名调整说明（相对 brief）
///
/// brief 原签名为 `detect_shell(pane)`，但 [`PaneId`] 是后端分配的不透明
/// 字符串，且 Phase 0 的 [`SessionBackend`] 契约（Task 2，已评审）没有
/// "查询 pane shell" 的方法——裸 `PaneId` 无法支撑检测。故检测改为接收
/// 调用方在注入时持有的 shell 二进制（即 `PtyBackend::spawn` 的 `shell`
/// 参数），识别成功返回 `Some(Bash)`/`Some(Zsh)`/…，未识别返回 `None`
/// （调用方跳过注入）。[`Shell::Unknown`] 预留给未来后端原生报告。
///
/// 匹配规则：取路径 basename、大小写不敏感、精确匹配 `bash`/`zsh`/`fish`/
/// `pwsh`/`pwsh.exe`/`powershell`/`powershell.exe`（T6：fish 与 PowerShell
/// 族；cmd.exe 无集成脚本、不识别——`\r` 注入约定见模块文档）。
pub fn detect_shell(shell: &str) -> Option<Shell> {
    let name = Path::new(shell)
        .file_name()?
        .to_string_lossy()
        .to_ascii_lowercase();
    match name.as_str() {
        "bash" => Some(Shell::Bash),
        "zsh" => Some(Shell::Zsh),
        "fish" => Some(Shell::Fish),
        "pwsh" | "pwsh.exe" | "powershell" | "powershell.exe" => Some(Shell::PowerShell),
        _ => None,
    }
}

/// 注入 pane 的引导命令（逐 shell 适配 + 行终结符约定，见模块文档表格）。
///
/// - bash/zsh：`test -f '<path>' && source '<path>'` + `\n`（Unix PTY LF =
///   Enter，既有 e2e 钉死）；
/// - fish：`test -f '<path>'; and source '<path>'` + `\n`（fish 4.2.1 PTY
///   实证 LF/CR 均接受；取 LF 与 bash/zsh 一致）；
/// - PowerShell：`if (Test-Path -LiteralPath '<path>') { . '<path>' }` +
///   `\r`（Windows 控制台行输入 Enter = CR；ConPTY e2e 钉死——LF 不终结 PS
///   行）。`-LiteralPath` 防路径通配符；dot-source 受执行策略约束（见模块
///   文档已知限制）。
///
/// 守卫约定（全 shell 一致）：脚本文件缺失（如缓存目录被清理）时不报错；
/// 单引号包裹绝对路径（容忍空格；含单引号的路径属已知限制，不转义——
/// 病态场景，YAGNI）。
///
/// [`Shell::Unknown`] 无引导命令（返回 `None`；[`inject_into`] 先行
/// `UnsupportedShell` 拒绝，此处保函数 total）。
pub fn bootstrap_command(shell: Shell, path: &Path) -> Option<String> {
    let p = path.display();
    let cmd = match shell {
        Shell::Bash | Shell::Zsh => format!("test -f '{p}' && source '{p}'"),
        Shell::Fish => format!("test -f '{p}'; and source '{p}'"),
        Shell::PowerShell => {
            format!("if (Test-Path -LiteralPath '{p}') {{ . '{p}' }}")
        }
        Shell::Unknown => return None,
    };
    // 行终结符：PS = CR（Windows 控制台 Enter）；其余 = LF（Unix PTY）。
    let terminator = match shell {
        Shell::PowerShell => '\r',
        _ => '\n',
    };
    Some(format!("{cmd}{terminator}"))
}

/// 向 `pane` 注入 shell integration。
///
/// 流程：
/// 1. 将 shell 对应的集成脚本写入用户缓存目录（[`integration_script_path`]）；
/// 2. 经 [`SessionBackend::send_input`] 发送逐 shell 引导命令
///    （[`bootstrap_command`]：bash/zsh `source`、fish `and source`、
///    PowerShell dot-source）。
///
/// # 不变量（设计文档 §3.3）
///
/// 注入只经 [`SessionBackend::send_input`]——那是进入终端的唯一合法输入
/// 路径。审批 bridge 与审计日志在 protocol 层的 Mediated Host Bridge 强制
/// （Task 6/7）；本函数不得绕过该路径（如直接持有 PTY 句柄写入）。
///
/// # Errors
///
/// - `shell` 为 [`Shell::Unknown`] → [`IntegrationError::UnsupportedShell`]；
/// - 脚本写盘失败 → [`IntegrationError::ScriptWrite`]；
/// - `send_input` 失败 → [`IntegrationError::SendInput`]。
pub async fn inject_into(
    backend: &dyn SessionBackend,
    pane: &PaneId,
    shell: Shell,
) -> Result<(), IntegrationError> {
    let path = match integration_script_path(shell) {
        Some(path) => path,
        None => return Err(IntegrationError::UnsupportedShell { shell }),
    };
    let script = match shell {
        Shell::Bash => bash_script(),
        Shell::Zsh => zsh_script(),
        Shell::Fish => fish_script(),
        Shell::PowerShell => powershell_script(),
        // 不可达：integration_script_path 仅对可脚本化 shell 返回 Some。
        Shell::Unknown => unreachable!("Some(path) implies a scriptable shell"),
    };

    // 1) 脚本落盘（用户缓存目录，用户私有）。
    let dir = path.parent().expect("脚本路径经 join 生成，必有父目录");
    std::fs::create_dir_all(dir).map_err(|source| IntegrationError::ScriptWrite {
        path: path.clone(),
        source,
    })?;
    std::fs::write(&path, script).map_err(|source| IntegrationError::ScriptWrite {
        path: path.clone(),
        source,
    })?;

    // 2) 经 send_input 发送引导（唯一合法输入路径，见函数文档不变量）。
    //    引导命令逐 shell 适配 + 行终结符约定（见 [`bootstrap_command`]）。
    let bootstrap =
        bootstrap_command(shell, &path).ok_or(IntegrationError::UnsupportedShell { shell })?;
    backend
        .send_input(pane, &bootstrap)
        .await
        .map_err(|source| IntegrationError::SendInput {
            pane: pane.clone(),
            source,
        })?;

    Ok(())
}
