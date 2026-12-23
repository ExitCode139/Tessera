//! Shell integration 注入组件（设计文档 §4.5(1)，Task 3）。
//!
//! 职责：
//! 1. 生成 bash/zsh 集成脚本：输出 OSC 133 标记（BEL 终止）+ 退出码 +
//!    prompt 中嵌入 cwd；
//! 2. 将脚本写入用户缓存目录（平台适当、用户私有；路径约定沿用
//!    `tessd::config` 的哲学——XDG/LOCALAPPDATA 优先、`~/.tessera/` 回退。
//!    本 crate 不依赖 tessd，故约定在此本地重实现，见 [`integration_dir`]）；
//! 3. 经 [`SessionBackend::send_input`] 发送 `source` 引导命令
//!    （[`inject_into`]）。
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
//! zsh 用 `precmd_functions`（发 C/D/A）+ `preexec_functions`（发 B）。
//!
//! **已知限制（Phase 0，已记录）**：bash integration 需要 bash ≥ 4.4
//! （`PS0` 自 4.4 引入）。macOS 系统 bash 3.2 会静默忽略 `PS0` 赋值，
//! 退化为 A→prompt→output→C→D（无 B 标记）。macOS 是 Phase 0 指定平台；
//! DEBUG-trap preexec 回退方案 = Phase 1 候选（本轮不实现）。

use std::fmt;
use std::path::{Path, PathBuf};

use crate::{PaneId, SessionBackend};

/// shell integration 识别的 shell 族（Phase 0：bash/zsh；fish/PowerShell
/// 属 Phase 1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    /// GNU bash。
    Bash,
    /// zsh。
    Zsh,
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

/// 按 spawn pane 所用的 shell 二进制（路径或裸名）检测 shell 族。
///
/// # 签名调整说明（相对 brief）
///
/// brief 原签名为 `detect_shell(pane)`，但 [`PaneId`] 是后端分配的不透明
/// 字符串，且 Phase 0 的 [`SessionBackend`] 契约（Task 2，已评审）没有
/// "查询 pane shell" 的方法——裸 `PaneId` 无法支撑检测。故检测改为接收
/// 调用方在注入时持有的 shell 二进制（即 `PtyBackend::spawn` 的 `shell`
/// 参数），识别成功返回 `Some(Bash)`/`Some(Zsh)`，未识别返回 `None`
/// （调用方跳过注入）。[`Shell::Unknown`] 预留给未来后端原生报告。
///
/// 匹配规则：取路径 basename、大小写不敏感、精确匹配 `bash`/`zsh`。
pub fn detect_shell(shell: &str) -> Option<Shell> {
    let name = Path::new(shell)
        .file_name()?
        .to_string_lossy()
        .to_ascii_lowercase();
    match name.as_str() {
        "bash" => Some(Shell::Bash),
        "zsh" => Some(Shell::Zsh),
        _ => None,
    }
}

/// 注入 pane 的引导命令：`test -f '<path>' && source '<path>'` + 换行。
///
/// - `test -f` 守卫：脚本文件缺失（如缓存目录被清理）时不报错；
/// - 单引号包裹绝对路径（容忍空格；含单引号的路径属 Phase 0 已知限制，
///   不转义——病态场景，YAGNI）；
/// - 末尾换行 = Enter（与 [`SessionBackend::send_input`] 的"用户键入语义"
///   一致）。
pub fn bootstrap_command(path: &Path) -> String {
    let p = path.display();
    format!("test -f '{p}' && source '{p}'\n")
}

/// 向 `pane` 注入 shell integration。
///
/// 流程：
/// 1. 将 shell 对应的集成脚本写入用户缓存目录（[`integration_script_path`]）；
/// 2. 经 [`SessionBackend::send_input`] 发送 `source` 引导命令
///    （[`bootstrap_command`]）。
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
        // 不可达：integration_script_path 仅对 Bash/Zsh 返回 Some。
        Shell::Unknown => unreachable!("Some(path) implies shell is Bash or Zsh"),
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

    // 2) 经 send_input 发送 source 引导（唯一合法输入路径，见函数文档不变量）。
    backend
        .send_input(pane, &bootstrap_command(&path))
        .await
        .map_err(|source| IntegrationError::SendInput {
            pane: pane.clone(),
            source,
        })?;

    Ok(())
}
