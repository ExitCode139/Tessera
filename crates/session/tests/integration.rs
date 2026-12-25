//! `session::integration` 测试（Task 3；T6 扩展 fish/PowerShell）。
//!
//! 分两层：
//! 1. **脚本内容契约**（跨平台运行，Windows 本地执行）：`bash_script()`/
//!    `zsh_script()`/`fish_script()`/`powershell_script()` 字符串必须含
//!    brief §4.5(1) 规定的 OSC 133 标记序列（BEL 终止）、退出码占位、cwd
//!    嵌入与各自 shell 的钩子机制——钉死 Task 5 解析器的跨任务契约；
//! 2. **PTY 端到端**（brief Step 1，平台门控）：spawn shell 注入 integration，
//!    发送命令，断言 bus 字节流按序含 `]133;A`、`]133;B`、`]133;C`、
//!    `]133;D;1`（fish 无 C 针——设计有意不发 C，见 `fish_script` 文档）。
//!    Windows 本地 SKIP unix 腿（与 `tests/pty_backend.rs` 同模式），首跑在
//!    GitHub Actions CI (ubuntu) / WSL；PowerShell 腿 `#[cfg(windows)]`。

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use session::SessionBackend;
use session::integration::{
    IntegrationError, Shell, bash_script, bootstrap_command, detect_shell, fish_script,
    inject_into, integration_script_path, powershell_script, zsh_script,
};

/// 写同一用户缓存脚本的测试互斥锁（进程级）。
///
/// [`integration_script_path`] 对同一 shell 返回固定共享路径
/// （`$XDG_CACHE_HOME/tessera/integration.<ext>`）：并行测试同时写/读同一
/// 文件会竞态（实测 12 次循环 1 次 `inject_into_zsh_writes_zsh_script` 失败，
/// CI ubuntu 并行下亦触发）。锁覆盖"写盘+读回断言"全程。bash/zsh e2e 测试
/// 各自独立 tmux/PTY 会话，不在此锁范围。
static INTEGRATION_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

/// 记录 `send_input` 调用的 mock 后端：验证注入只经 `send_input` 这一
/// 唯一合法输入路径，且引导命令内容正确。
struct MockBackend {
    inputs: InputLog,
    result: Result<(), String>,
}

impl SessionBackend for MockBackend {
    fn list_panes(&self) -> Pin<Box<dyn Future<Output = Vec<session::PaneId>> + Send + '_>> {
        Box::pin(async move { Vec::new() })
    }

    fn send_input(
        &self,
        pane: &session::PaneId,
        text: &str,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        let pane = pane.clone();
        let text = text.to_owned();
        Box::pin(async move {
            self.inputs.lock().unwrap().push((pane, text));
            self.result.clone()
        })
    }
}

/// mock 后端的输入记录：`(pane, 注入文本)` 序列。
type InputLog = Arc<Mutex<Vec<(session::PaneId, String)>>>;

fn mock_backend(result: Result<(), String>) -> (MockBackend, InputLog) {
    let inputs: InputLog = Arc::new(Mutex::new(Vec::new()));
    (
        MockBackend {
            inputs: inputs.clone(),
            result,
        },
        inputs,
    )
}

// ---------------------------------------------------------------------------
// 脚本内容契约（跨平台；钉死 Task 5 解析器消费的标记格式）
// ---------------------------------------------------------------------------

/// bash 脚本契约：PROMPT_COMMAND（bash 无 preexec，B 走 PS0）+ OSC 133
/// 标记（BEL 终止）+ D 携带 `%d` 退出码占位 + PS1 嵌入 cwd + 双重 source 守卫。
#[test]
fn bash_script_pins_osc133_contract() {
    let s = bash_script();

    // 机制：PROMPT_COMMAND（C/D/A）+ PS0（B，Enter 后、执行前展开）。
    assert!(
        s.contains("PROMPT_COMMAND=__tessera_prompt_command"),
        "bash must hook PROMPT_COMMAND"
    );
    assert!(s.contains("PS0="), "bash must emit B via PS0");

    // 标记序列：ESC=`\033`，BEL=`\a` 终止；D 携带退出码占位 `%d`。
    assert!(
        s.contains(r"printf '\033]133;A\a'"),
        "missing prompt-start marker ESC]133;A"
    );
    assert!(
        s.contains(r"PS0=$'\033]133;B\a'"),
        "missing command-start marker ESC]133;B"
    );
    assert!(
        s.contains(r"printf '\033]133;C\a'"),
        "missing output-end marker ESC]133;C"
    );
    assert!(
        s.contains(r"printf '\033]133;D;%d\a'"),
        "missing exit-code marker ESC]133;D;<code>"
    );

    // cwd 嵌入 prompt（`\w` 每次 prompt 重新展开）。
    assert!(s.contains(r"PS1='\w \$ '"), "prompt must embed cwd via \\w");

    // hook 函数体内顺序：C（上一命令输出结束）→ D;rc（退出码）→ A（下一
    // prompt 开始）。结合 PS0=B 即得每块运行时序 A → B → 输出 → C → D。
    // 搜索范围限定在 hook 函数体内：头部注释若含 `133;C` 等字样不会
    // 误中首次出现位置、静默翻转顺序断言。
    let body = &s[s.find("__tessera_prompt_command() {").expect("hook fn def")..];
    let c = body.find(r"133;C").expect("C marker in hook body");
    let d = body.find(r"133;D").expect("D marker in hook body");
    let a = body.find(r"133;A").expect("A marker in hook body");
    assert!(c < d && d < a, "hook body must emit C, then D, then A");

    // 双重 source 守卫（守护进程重启后重复注入不重复挂钩子）。
    assert!(
        s.contains("__tessera_loaded"),
        "missing double-source guard"
    );
}

/// zsh 脚本契约：precmd+preexec 钩子数组 + 同一 OSC 133 标记格式 +
/// cwd 嵌入 + 双重 source 守卫。
#[test]
fn zsh_script_pins_osc133_contract() {
    let s = zsh_script();

    // 机制：zsh 原生钩子数组（与用户已有钩子可组合）。
    assert!(
        s.contains("precmd_functions+=(__tessera_precmd)"),
        "zsh must hook precmd_functions"
    );
    assert!(
        s.contains("preexec_functions+=(__tessera_preexec)"),
        "zsh must hook preexec_functions"
    );

    // 标记序列：与 bash 完全一致（Task 5 解析器只认一种格式）。
    assert!(
        s.contains(r"printf '\033]133;A\a'"),
        "missing prompt-start marker ESC]133;A"
    );
    assert!(
        s.contains(r"printf '\033]133;B\a'"),
        "missing command-start marker ESC]133;B"
    );
    assert!(
        s.contains(r"printf '\033]133;C\a'"),
        "missing output-end marker ESC]133;C"
    );
    assert!(
        s.contains(r"printf '\033]133;D;%d\a'"),
        "missing exit-code marker ESC]133;D;<code>"
    );

    // cwd 嵌入 prompt：zsh 用 `%`-转义（`%~` = cwd，home 下缩写为 `~`）。
    // 注意：zsh 不认 bash 的反斜杠转义（`\w` 会原样渲染），故此处钉 `%~`
    // 而非 `\w`（Finding 1；`\w` 仅保留在 bash 脚本/测试中）。
    assert!(s.contains(r"PS1='%~ "), "zsh prompt must embed cwd via %~");

    // hook 函数体内顺序：C → D;rc → A（同 bash 测试，限定在 precmd 体内，
    // 避免头部注释误中）。
    let body = &s[s.find("__tessera_precmd() {").expect("precmd fn def")..];
    let c = body.find(r"133;C").expect("C marker in precmd body");
    let d = body.find(r"133;D").expect("D marker in precmd body");
    let a = body.find(r"133;A").expect("A marker in precmd body");
    assert!(c < d && d < a, "precmd body must emit C, then D, then A");

    // 双重 source 守卫。
    assert!(
        s.contains("__tessera_loaded"),
        "missing double-source guard"
    );
}

// ---------------------------------------------------------------------------
// detect_shell
// ---------------------------------------------------------------------------

/// 按 shell 二进制名/路径分类：basename、大小写不敏感、精确匹配。
/// T6：新增 fish / pwsh / powershell（含 `.exe` 后缀）识别。
#[test]
fn detect_shell_classifies_all_supported_shells() {
    assert_eq!(detect_shell("/bin/bash"), Some(Shell::Bash));
    assert_eq!(detect_shell("bash"), Some(Shell::Bash));
    assert_eq!(detect_shell("BASH"), Some(Shell::Bash));
    assert_eq!(detect_shell("/usr/local/bin/zsh"), Some(Shell::Zsh));
    assert_eq!(detect_shell("zsh"), Some(Shell::Zsh));

    // T6：fish（Ubuntu/Debian /usr/bin/fish、macOS homebrew 路径等）。
    assert_eq!(detect_shell("/usr/bin/fish"), Some(Shell::Fish));
    assert_eq!(detect_shell("/bin/fish"), Some(Shell::Fish));
    assert_eq!(detect_shell("fish"), Some(Shell::Fish));
    assert_eq!(detect_shell("FISH"), Some(Shell::Fish));
    assert_eq!(detect_shell("/opt/homebrew/bin/fish"), Some(Shell::Fish));

    // T6：PowerShell（pwsh 7+ / Windows PowerShell 5.1，带/不带 .exe）。
    assert_eq!(detect_shell("pwsh"), Some(Shell::PowerShell));
    assert_eq!(detect_shell("pwsh.exe"), Some(Shell::PowerShell));
    assert_eq!(detect_shell("PWSH.EXE"), Some(Shell::PowerShell));
    assert_eq!(detect_shell("powershell"), Some(Shell::PowerShell));
    assert_eq!(detect_shell("powershell.exe"), Some(Shell::PowerShell));
    // Unix 风格 pwsh 路径（pwsh 亦运行于 Linux/macOS）——跨平台一致。
    assert_eq!(detect_shell("/usr/bin/pwsh"), Some(Shell::PowerShell));
    // Windows 绝对路径：basename 切分依平台（Unix 下反斜杠非分隔符，
    // `std::path::Path` 为平台原生语义；spawn 路径必为本地平台形态）——
    // 仅 Windows 腿断言。
    #[cfg(windows)]
    assert_eq!(
        detect_shell(r"C:\Program Files\PowerShell\7\pwsh.exe"),
        Some(Shell::PowerShell)
    );

    // 仍未识别 → None（调用方跳过注入；Shell::Unknown 留给后端原生报告）。
    // cmd.exe 无集成脚本（Phase 1 范围外；\r 注入约定见 integration.rs 文档）。
    assert_eq!(detect_shell("cmd"), None);
    assert_eq!(detect_shell("cmd.exe"), None);
    assert_eq!(detect_shell("sh"), None);
    assert_eq!(detect_shell(""), None);
}

// ---------------------------------------------------------------------------
// fish / PowerShell 脚本内容契约（T6 Step 1；钉死 Task 5 解析器标记格式）
// ---------------------------------------------------------------------------

/// fish 脚本契约：fish_prompt override（A + cwd prompt）+ fish_preexec（B）+
/// fish_postexec（D;$status）+ BEL 终止 OSC 133 + 双重 source 守卫。
///
/// C 有意不发（设计决策，非遗漏）：fish ≥ 4 原生在 fish_postexec 事件前发
/// `OSC 133;D;<code>`；解析器在首个 D 处闭合块、对无开放块的第二个 D 忽略
/// ——故本脚本的 D 在 fish 4.x 为 no-op、在 fish 3.x（无原生标记）闭合块；
/// 若在 postexec 发 C 反而会在 fish 4.x 产生重复块。C 对真实流提取非必要
/// （B..D = 输出）。详见 `fish_script` 文档。
#[test]
fn fish_script_pins_osc133_contract() {
    let s = fish_script();

    // 机制：fish_prompt override + fish_preexec/fish_postexec 事件钩子。
    assert!(
        s.contains("function fish_prompt"),
        "fish must override fish_prompt"
    );
    assert!(
        s.contains("--on-event fish_preexec"),
        "fish must hook fish_preexec"
    );
    assert!(
        s.contains("--on-event fish_postexec"),
        "fish must hook fish_postexec"
    );

    // 标记序列：与 bash/zsh 完全一致（Task 5 解析器只认一种格式）；
    // fish printf 用 \033（ESC）/ \a（BEL）转义。
    assert!(
        s.contains(r"printf '\033]133;A\a'"),
        "missing prompt-start marker ESC]133;A"
    );
    assert!(
        s.contains(r"printf '\033]133;B\a'"),
        "missing command-start marker ESC]133;B"
    );
    assert!(
        s.contains(r"printf '\033]133;D;%d\a' $status"),
        "missing exit-code marker ESC]133;D;<code> from $status"
    );

    // cwd 嵌入 prompt：prompt_pwd（home 缩写 cwd）+ `$ ` 后缀（解析器
    // find_prompt_suffix 的分界符）。
    assert!(
        s.contains(r"printf '%s $ ' (prompt_pwd)"),
        "prompt must embed cwd via prompt_pwd"
    );

    // 钩子体定位（按定义顺序切段，避免头部注释误中）：
    // preexec 体含 B；postexec 体含 D 且**不含 C**（设计决策，见上）。
    let preexec_at = s
        .find("function __tessera_preexec")
        .expect("preexec fn def");
    let postexec_at = s
        .find("function __tessera_postexec")
        .expect("postexec fn def");
    let prompt_at = s.find("function fish_prompt").expect("fish_prompt fn def");
    assert!(
        preexec_at < postexec_at && postexec_at < prompt_at,
        "hook defs must be ordered preexec < postexec < fish_prompt"
    );
    let preexec_body = &s[preexec_at..postexec_at];
    assert!(
        preexec_body.contains(r"133;B"),
        "B marker must live in the fish_preexec body"
    );
    let postexec_body = &s[postexec_at..prompt_at];
    assert!(
        postexec_body.contains(r"133;D"),
        "D marker must live in the fish_postexec body"
    );
    assert!(
        !postexec_body.contains("133;C"),
        "C must NOT be emitted in fish_postexec (duplicate blocks on fish 4.x)"
    );

    // fish_prompt 体内：A 先于 cwd prompt 渲染（块序 A → prompt 文本）。
    let prompt_body = &s[prompt_at..];
    let a = prompt_body
        .find("133;A")
        .expect("A marker in fish_prompt body");
    let cwd = prompt_body
        .find("prompt_pwd")
        .expect("cwd rendering in fish_prompt body");
    assert!(
        a < cwd,
        "fish_prompt must emit A before the cwd prompt text"
    );

    // 双重 source 守卫（守护进程重启后重复注入不重复挂钩子）。
    assert!(
        s.contains("__tessera_loaded"),
        "missing double-source guard"
    );
}

/// PowerShell 脚本契约：prompt override（C/D/A + cwd prompt）+ PSReadLine
/// AddToHistoryHandler（B）+ BEL 终止 OSC 133 + 诚实退化守卫 + 双重 source。
///
/// 钩子钉扎（PSReadLine 文档 + PS 5.1/7.7 实证 + fix round 探针）：
/// AddToHistoryHandler 于行接受（Enter）时调用、入参为命令行文本、返回
/// AddToHistoryOption；PSReadLine 2.0.0（PS 5.1）与 2.4.5（PS 7.7）均有此
/// 参数 → 两版本可用（非 PS7 专属）。handler 返回
/// `GetDefaultAddToHistoryOption($Line)`——保留 PSReadLine 默认加史决策，
/// 含敏感正则 → `MemoryOnly`（探针实证：`password=`/`token=`/`secret` 行 →
/// MemoryOnly、普通行 → MemoryAndFile；两版本一致）。`return $true` 会强制
/// MemoryAndFile → 敏感行持久化到 history.txt（secret 磁盘泄漏）——fix
/// round Minor 2 修复并钉扎。
#[test]
fn powershell_script_pins_osc133_contract() {
    let s = powershell_script();

    // 机制：prompt override + PSReadLine AddToHistoryHandler。
    assert!(
        s.contains("function global:prompt"),
        "PS must override prompt"
    );
    assert!(
        s.contains("AddToHistoryHandler"),
        "PS must hook PSReadLine AddToHistoryHandler"
    );

    // 标记序列：与 bash/zsh 完全一致；PS 转义风格（`e = ESC、`a = BEL）。
    assert!(
        s.contains("`e]133;A`a"),
        "missing prompt-start marker ESC]133;A"
    );
    assert!(
        s.contains("`e]133;B`a"),
        "missing command-start marker ESC]133;B"
    );
    assert!(
        s.contains("`e]133;C`a"),
        "missing output-end marker ESC]133;C"
    );
    assert!(
        s.contains("`e]133;D;$code`a"),
        "missing exit-code marker ESC]133;D;<code>"
    );

    // 诚实退化：PSReadLine / AddToHistoryHandler 可用性检查 + 提前 return
    // （B 钩子不可用 → 不发任何标记 → 下游 structured=false，绝不伪造）。
    // 检查必须先于钩子注册与 prompt 定义（否则退化路径下 A/C/D 仍会发出）。
    let first_check = s
        .find("Get-Command Set-PSReadLineOption")
        .expect("availability check");
    let param_check = s
        .find("ContainsKey('AddToHistoryHandler')")
        .expect("AddToHistoryHandler parameter check");
    let handler_at = s
        .find("Set-PSReadLineOption -AddToHistoryHandler")
        .expect("handler registration");
    let prompt_at = s.find("function global:prompt").expect("prompt fn def");
    assert!(
        first_check < param_check && param_check < handler_at && handler_at < prompt_at,
        "degradation guards must precede handler registration and prompt override"
    );

    // prompt 体内顺序：C → D（闭合上一块）→ A（开启新块）。
    let body = &s[prompt_at..];
    let c = body.find("133;C").expect("C marker in prompt body");
    let d = body.find("133;D").expect("D marker in prompt body");
    let a = body.find("133;A").expect("A marker in prompt body");
    assert!(c < d && d < a, "prompt body must emit C, then D, then A");

    // $? 捕获必须是 prompt 体首条语句之后的第一件事：赋值会重置 $?，
    // 函数调用边界保留它（PS 5.1/7.7 实证）——先捕获再用于 D 码。
    let capture = body.find("$ok = $?").expect("dollar-question capture");
    assert!(capture < c, "$? must be captured before the C/D emission");

    // cwd 嵌入 prompt：ProviderPath + `$ ` 后缀（解析器分界符）。
    assert!(
        body.contains("(Get-Location).ProviderPath"),
        "prompt must embed cwd via ProviderPath"
    );

    // 历史保持 + secret 卫生（fix round Minor 2）：handler 返回
    // GetDefaultAddToHistoryOption($Line)——保留 PSReadLine 默认敏感过滤
    // （敏感行 → MemoryOnly、不写 history 文件）；`return $true` 会强制
    // MemoryAndFile → 敏感行落盘（secret 泄漏）——钉扎该回归形态缺席。
    let handler_body = &s[handler_at..prompt_at];
    assert!(
        handler_body.contains("GetDefaultAddToHistoryOption($Line)"),
        "handler must return the default add-to-history option (preserves PSReadLine sensitive filtering)"
    );
    assert!(
        !handler_body.contains("return $true"),
        "handler must NOT force MemoryAndFile via `return $true` (would persist sensitive lines to history.txt)"
    );

    // 双重 source 守卫。
    assert!(
        s.contains("__tessera_loaded"),
        "missing double-source guard"
    );
}

// ---------------------------------------------------------------------------
// integration_script_path / bootstrap_command（T6 映射 + 逐 shell 适配）
// ---------------------------------------------------------------------------

/// `integration_script_path`：fish → `integration.fish`；PowerShell →
/// `integration.ps1`；Unknown → None。
#[test]
fn integration_script_path_maps_fish_and_powershell() {
    let fish = integration_script_path(Shell::Fish).expect("fish has a script path");
    assert_eq!(
        fish.file_name().and_then(|n| n.to_str()),
        Some("integration.fish")
    );
    let ps = integration_script_path(Shell::PowerShell).expect("powershell has a script path");
    assert_eq!(
        ps.file_name().and_then(|n| n.to_str()),
        Some("integration.ps1")
    );
    assert!(integration_script_path(Shell::Unknown).is_none());
}

/// `bootstrap_command(shell, path)`：逐 shell 引导命令 + 行终结符约定。
///
/// - bash/zsh：`test -f && source` + `\n`（Unix PTY：LF = Enter，既有 e2e 钉死）；
/// - fish：`test -f; and source` + `\n`（fish 4.2.1 实证 LF/CR 均接受）；
/// - PowerShell：`Test-Path` 守卫 + dot-source + `\r`（Windows 控制台行输入
///   Enter = CR；ConPTY e2e 钉死——LF 不终结 PS 行）；
/// - Unknown：None（inject_into 先行 UnsupportedShell 拒绝，此处保 total）。
#[test]
fn bootstrap_command_adapts_per_shell() {
    use std::path::Path;

    let bash_p = Path::new("/home/dev/.tessera/integration.bash");
    assert_eq!(
        bootstrap_command(Shell::Bash, bash_p),
        Some("test -f '/home/dev/.tessera/integration.bash' && source '/home/dev/.tessera/integration.bash'\n".to_string())
    );
    let zsh_p = Path::new("/home/dev/.tessera/integration.zsh");
    assert_eq!(
        bootstrap_command(Shell::Zsh, zsh_p),
        Some("test -f '/home/dev/.tessera/integration.zsh' && source '/home/dev/.tessera/integration.zsh'\n".to_string())
    );

    let fish_p = Path::new("/home/dev/.tessera/integration.fish");
    assert_eq!(
        bootstrap_command(Shell::Fish, fish_p),
        Some("test -f '/home/dev/.tessera/integration.fish'; and source '/home/dev/.tessera/integration.fish'\n".to_string())
    );

    let ps_p = Path::new(r"C:\Users\dev\AppData\Local\tessera\integration.ps1");
    assert_eq!(
        bootstrap_command(Shell::PowerShell, ps_p),
        Some("if (Test-Path -LiteralPath 'C:\\Users\\dev\\AppData\\Local\\tessera\\integration.ps1') { . 'C:\\Users\\dev\\AppData\\Local\\tessera\\integration.ps1' }\r".to_string())
    );

    // 终结符约定：PS 以 CR 终结（Windows 控制台 Enter = CR）。
    assert!(
        bootstrap_command(Shell::PowerShell, ps_p)
            .unwrap()
            .ends_with('\r')
    );
    // 守卫 + 引用：所有 shell 的引导都带存在性守卫与单引号路径。
    for shell in [Shell::Bash, Shell::Zsh, Shell::Fish, Shell::PowerShell] {
        let b = bootstrap_command(shell, bash_p).unwrap();
        assert!(
            b.contains("integration.bash"),
            "path must appear in bootstrap"
        );
    }

    assert_eq!(bootstrap_command(Shell::Unknown, bash_p), None);
}

// ---------------------------------------------------------------------------
// inject_into（mock 后端；跨平台运行）
// ---------------------------------------------------------------------------

/// 注入 = 脚本落盘（用户缓存目录）+ 恰好一次 `send_input` 引导命令。
#[tokio::test]
async fn inject_into_writes_script_and_sends_bootstrap() {
    let (backend, inputs) = mock_backend(Ok(()));
    let pane = "pane-1".to_string();
    let _guard = INTEGRATION_LOCK.lock().await;

    inject_into(&backend, &pane, Shell::Bash).await.unwrap();

    // 1) 脚本已写入用户缓存目录，内容与 bash_script() 一致。
    let path = integration_script_path(Shell::Bash).expect("bash has a script path");
    let content = std::fs::read_to_string(&path).expect("script file must exist");
    assert_eq!(content, bash_script());

    // 2) 恰好一次 send_input：test -f 守卫 + source 引导，引用落盘路径。
    let recorded = inputs.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1, "exactly one send_input call");
    assert_eq!(recorded[0].0, pane);
    assert_eq!(
        recorded[0].1,
        bootstrap_command(Shell::Bash, &path).expect("bash has a bootstrap")
    );
    assert!(
        recorded[0].1.contains("test -f '"),
        "bootstrap guards with test -f"
    );
    assert!(
        recorded[0].1.contains("source '"),
        "bootstrap sources the script"
    );
    assert!(recorded[0].1.contains(&path.display().to_string()));
    assert!(
        recorded[0].1.ends_with('\n'),
        "bootstrap ends with newline (Enter)"
    );
}

/// zsh 注入写 `integration.zsh`，内容一致。
#[tokio::test]
async fn inject_into_zsh_writes_zsh_script() {
    let (backend, _inputs) = mock_backend(Ok(()));
    let pane = "pane-1".to_string();
    let _guard = INTEGRATION_LOCK.lock().await;

    inject_into(&backend, &pane, Shell::Zsh).await.unwrap();

    let path = integration_script_path(Shell::Zsh).expect("zsh has a script path");
    assert_eq!(
        path.file_name().and_then(|n| n.to_str()),
        Some("integration.zsh")
    );
    assert_eq!(std::fs::read_to_string(path).unwrap(), zsh_script());
}

/// fish 注入写 `integration.fish`，内容一致；引导命令为 fish 形态
/// （`test -f; and source` + LF 终结）。
#[tokio::test]
async fn inject_into_fish_writes_fish_script() {
    let (backend, inputs) = mock_backend(Ok(()));
    let pane = "pane-1".to_string();
    let _guard = INTEGRATION_LOCK.lock().await;

    inject_into(&backend, &pane, Shell::Fish).await.unwrap();

    let path = integration_script_path(Shell::Fish).expect("fish has a script path");
    assert_eq!(
        path.file_name().and_then(|n| n.to_str()),
        Some("integration.fish")
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), fish_script());
    let recorded = inputs.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0].1,
        bootstrap_command(Shell::Fish, &path).expect("fish has a bootstrap")
    );
    assert!(
        recorded[0].1.contains("; and source '"),
        "fish bootstrap uses `and` chaining"
    );
}

/// PowerShell 注入写 `integration.ps1`，内容一致；引导命令为 PS 形态
/// （`Test-Path` 守卫 + dot-source + CR 终结——Windows 控制台 Enter = CR）。
#[tokio::test]
async fn inject_into_powershell_writes_powershell_script() {
    let (backend, inputs) = mock_backend(Ok(()));
    let pane = "pane-1".to_string();
    let _guard = INTEGRATION_LOCK.lock().await;

    inject_into(&backend, &pane, Shell::PowerShell)
        .await
        .unwrap();

    let path = integration_script_path(Shell::PowerShell).expect("powershell has a script path");
    assert_eq!(
        path.file_name().and_then(|n| n.to_str()),
        Some("integration.ps1")
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), powershell_script());
    let recorded = inputs.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0].1,
        bootstrap_command(Shell::PowerShell, &path).expect("powershell has a bootstrap")
    );
    assert!(
        recorded[0].1.contains("Test-Path -LiteralPath '"),
        "PS bootstrap guards with Test-Path -LiteralPath"
    );
    assert!(
        recorded[0].1.ends_with('\r'),
        "PS bootstrap ends with CR (Windows console Enter)"
    );
}

/// `Shell::Unknown` 无对应脚本：显式报错，且不发送任何输入。
#[tokio::test]
async fn inject_into_unknown_shell_is_rejected() {
    let (backend, inputs) = mock_backend(Ok(()));
    let pane = "pane-1".to_string();
    let _guard = INTEGRATION_LOCK.lock().await;

    let err = inject_into(&backend, &pane, Shell::Unknown)
        .await
        .unwrap_err();
    assert!(matches!(err, IntegrationError::UnsupportedShell { .. }));
    assert!(inputs.lock().unwrap().is_empty(), "no input on rejection");
}

/// `send_input` 失败原样上报（不吞错）。
#[tokio::test]
async fn inject_into_propagates_send_input_error() {
    let (backend, _inputs) = mock_backend(Err("unknown pane: pane-9".to_string()));
    let pane = "pane-9".to_string();
    let _guard = INTEGRATION_LOCK.lock().await;

    let err = inject_into(&backend, &pane, Shell::Zsh).await.unwrap_err();
    match err {
        IntegrationError::SendInput { pane: p, source } => {
            assert_eq!(p, pane);
            assert!(
                source.contains("pane-9"),
                "backend error preserved: {source}"
            );
        }
        other => panic!("expected SendInput error, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// PTY 端到端（brief Step 1；unix 门控，CI 首跑）
// ---------------------------------------------------------------------------

/// 在字节流中查找子串首次出现位置。
///
/// unix e2e（bash/zsh/fish）与 windows e2e（PowerShell）共用——纯函数，
/// 不做平台门控。
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// 剥离终端控制序列（CSI / OSC / 单个 ESC 跟随字符）与控制字符，仅留可见文本。
///
/// zsh 的 zle 在 A↔B 区间重绘 prompt 时会前缀控制序列：SGR 复位
/// （`ESC[0m`/`ESC[27m`/`ESC[24m`）、清屏（`ESC[J`）、bracketed paste
/// （`ESC[?2004h/l`），外加键入回显与 `\b`（Ubuntu zsh 5.8/5.9 实证——
/// run #20/#21 ubuntu 红 + WSL 复现一致；macOS zsh 无前缀，故彼处绿）。
/// 直接对原始字节 `starts_with('~')` 必被前导 ESC 破坏——跨环境健壮断言
/// 须先剥离控制序列，再检查可见文本以展开 cwd（`~` 或 `/`）起始。
///
/// unix（zsh/fish）与 windows（PowerShell/PSReadLine 重绘）e2e 共用——
/// 纯函数，不做平台门控。
fn strip_terminal_controls(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.next() {
                // CSI：ESC [ 参数字节… final（@–~）
                Some('[') => {
                    for final_byte in chars.by_ref() {
                        if ('@'..='~').contains(&final_byte) {
                            break;
                        }
                    }
                }
                // OSC：ESC ] 载荷… BEL（\x07）或 ST（ESC \）终止
                Some(']') => {
                    while let Some(o) = chars.next() {
                        if o == '\x07' {
                            break;
                        }
                        if o == '\x1b' {
                            if chars.peek() == Some(&'\\') {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                // 其他 ESC + 单字符（如 ESC ) 0）：消费该字符
                Some(_) => {}
                None => {}
            },
            // 其余控制字符（BEL/BS/CR/LF 等）与 DEL：剥离
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// brief Step 1：spawn /bin/bash → 注入 integration → 发送 `pwd` 与
/// `false`（退出码 1），断言 bus 字节流按序含 `]133;A`、`]133;B`、
/// `]133;C`、`]133;D;1`。
///
/// `#[cfg(unix)]` 门控：Windows 本地 SKIP（与 `tests/pty_backend.rs` 同
/// 模式），首跑在 GitHub Actions CI (ubuntu) / WSL。
#[cfg(unix)]
#[tokio::test]
async fn bash_block_markers_reach_the_bus() {
    use std::time::Duration;

    use session::SessionEvent;
    use session::bus::EventBus;

    // PS0 需 bash >= 4.4（见 integration 模块文档"已知限制"）：运行时检查
    // 主.次版本，不足则 SKIP——macOS 系统 bash 3.2 静默忽略 PS0、永不发
    // B 标记（ubuntu bash 5.x 走完整序列）。无法确定版本时保守跳过。
    let vers = std::process::Command::new("/bin/bash")
        .args([
            "-c",
            "printf '%s %s' ${BASH_VERSINFO[0]} ${BASH_VERSINFO[1]}",
        ])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    let (major, minor) = match vers.split_once(' ') {
        Some((a, b)) => (a.parse::<u32>().unwrap_or(0), b.parse::<u32>().unwrap_or(0)),
        None => (0, 0),
    };
    if (major, minor) < (4, 4) {
        eprintln!(
            "skipping bash e2e: bash {major}.{minor} < 4.4 (PS0 requires bash >= 4.4; \
             macOS system bash 3.2 degrades to A->prompt->output->C->D, no B marker)"
        );
        return;
    }

    // 持锁全程：shell source integration.bash 期间并发 truncate 会损坏脚本。
    let _guard = INTEGRATION_LOCK.lock().await;

    const NEEDLES: [&[u8]; 4] = [b"\x1b]133;A", b"\x1b]133;B", b"\x1b]133;C", b"\x1b]133;D;1"];

    let bus = EventBus::new(64);
    // 先订阅再 spawn/注入：总线无历史回放，避免错过标记。
    let mut rx = bus.subscribe();
    let backend =
        session::pty::PtyBackend::spawn("/bin/bash", &[], bus.clone()).expect("spawn /bin/bash");
    let pane = backend.list_panes().await.remove(0);

    inject_into(&backend, &pane, Shell::Bash)
        .await
        .expect("inject integration");

    // 注入与命令按序写入 PTY：bash 顺序处理 source → pwd → false。
    backend.send_input(&pane, "pwd\n").await.unwrap();
    backend.send_input(&pane, "false\n").await.unwrap();

    // 累积 Output 字节（标记可能跨事件分片），10 秒内确认四个标记齐备。
    let mut received: Vec<u8> = Vec::new();
    let mut positions: [Option<usize>; 4] = [None; 4];
    let done = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(SessionEvent::Output { bytes, .. }) = rx.recv().await {
                received.extend_from_slice(&bytes);
                for (i, needle) in NEEDLES.iter().enumerate() {
                    if positions[i].is_none() && received.len() >= needle.len() {
                        positions[i] = find_subslice(&received, needle);
                    }
                }
                if positions.iter().all(Option::is_some) {
                    break;
                }
            }
        }
    })
    .await
    .is_ok();

    assert!(
        done,
        "timed out waiting for OSC 133 markers; stream so far: {:?}",
        String::from_utf8_lossy(&received)
    );

    // 每块时序：A（prompt）< B（命令开始）< C（输出结束）< D;1（退出码）。
    assert!(
        positions[0] < positions[1] && positions[1] < positions[2] && positions[2] < positions[3],
        "marker order A < B < C < D;1 violated: {positions:?}"
    );
}

/// zsh 端到端（controller 批准的补充，关闭 reviewer 的"无 zsh 运行时测试"
/// ⚠️）：spawn /bin/zsh → 注入 integration → 发送 `pwd` 与 `false`，断言
/// 字节流按序含 A → B → 输出 → C → D;1，**且 A 与 B 之间的 prompt 文本是
/// 展开后的 cwd**（`%~`：以 `~` 或 `/` 开头，且不含字面 `\w`）——Finding 1
/// 修复的运行时证明。
///
/// `/bin/zsh` 缺失时干净 SKIP（ubuntu CI 可能未装 zsh；macOS 自带）。
/// 其余防御模式与 bash e2e 相同（先订阅、超时+流 dump、跨事件分片重扫）。
///
/// 密封性（hermetic）spawn：以 `-f` 启动，跳过所有启动文件。Ubuntu/Debian 的
/// zsh 在用户启动文件（~/.zshenv/.zprofile/.zshrc/.zlogin）缺失时，/etc/zsh 侧
/// 的 newuser-install 向导会弹出菜单等待按键，compinit 的 insecure-directory
/// 提示会二次劫持输入——两者把本测试注入的 bootstrap/pwd/false 字节吃掉
/// （CI runs #11/#15 ubuntu 证据：wizard → compinit 提示 → bootstrap 文本被
/// 截断损坏 → 集成脚本从未 source → 无 OSC 133 标记 → 10s 超时）。`-f` 同时
/// 置 NO_RCS 与 NO_GLOBAL_RCS（`--no-rcs` 单独不够：向导钩子在系统 rc 里），
/// 集成脚本本就经 bootstrap 命令显式 source，跳过 rc 不影响被测契约，测试在
/// 任意机器上确定性运行；脚本逻辑本身已在 macOS zsh 验证正确（run #15 macOS
/// leg 绿）。bash e2e 不受影响：bash 无向导机制，/etc/bash.bashrc 静默。
#[cfg(unix)]
#[tokio::test]
async fn zsh_block_markers_reach_the_bus() {
    use std::time::Duration;

    use session::SessionEvent;
    use session::bus::EventBus;

    if !std::path::Path::new("/bin/zsh").exists() {
        eprintln!("skipping zsh e2e: /bin/zsh not present on this system");
        return;
    }

    // 持锁全程：shell source integration.zsh 期间并发 truncate 会损坏脚本。
    let _guard = INTEGRATION_LOCK.lock().await;

    const NEEDLES: [&[u8]; 4] = [b"\x1b]133;A", b"\x1b]133;B", b"\x1b]133;C", b"\x1b]133;D;1"];
    // 带 BEL 终止符的完整标记：用于切出 A 与 B 之间的 prompt 文本。
    // （Rust 无 `\a` 转义；BEL = `\x07`。）
    const A_FULL: &[u8] = b"\x1b]133;A\x07";
    const B_FULL: &[u8] = b"\x1b]133;B\x07";

    let bus = EventBus::new(64);
    // 先订阅再 spawn/注入：总线无历史回放，避免错过标记。
    let mut rx = bus.subscribe();
    // `-f`：密封 spawn——跳过 ~/.zsh* 与 /etc/zsh/*，避免 Debian/Ubuntu
    // newuser-install 向导与 compinit 提示劫持注入输入（见上方 doc 注释）。
    let backend =
        session::pty::PtyBackend::spawn("/bin/zsh", &["-f"], bus.clone()).expect("spawn /bin/zsh");
    let pane = backend.list_panes().await.remove(0);

    inject_into(&backend, &pane, Shell::Zsh)
        .await
        .expect("inject integration");

    // 注入与命令按序写入 PTY：zsh 顺序处理 source → pwd → false。
    backend.send_input(&pane, "pwd\n").await.unwrap();
    backend.send_input(&pane, "false\n").await.unwrap();

    // 累积 Output 字节（标记可能跨事件分片），10 秒内确认四个标记齐备。
    let mut received: Vec<u8> = Vec::new();
    let mut positions: [Option<usize>; 4] = [None; 4];
    let done = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(SessionEvent::Output { bytes, .. }) = rx.recv().await {
                received.extend_from_slice(&bytes);
                for (i, needle) in NEEDLES.iter().enumerate() {
                    if positions[i].is_none() && received.len() >= needle.len() {
                        positions[i] = find_subslice(&received, needle);
                    }
                }
                if positions.iter().all(Option::is_some) {
                    break;
                }
            }
        }
    })
    .await
    .is_ok();

    assert!(
        done,
        "timed out waiting for OSC 133 markers; stream so far: {:?}",
        String::from_utf8_lossy(&received)
    );

    // 每块时序：A（prompt）< B（命令开始）< C（输出结束）< D;1（退出码）。
    assert!(
        positions[0] < positions[1] && positions[1] < positions[2] && positions[2] < positions[3],
        "marker order A < B < C < D;1 violated: {positions:?}"
    );

    // Finding 1 修复的运行时证明：A 与 B 之间的 prompt 文本是展开后的 cwd
    // （`%~` 以 `~` 或 `/` 开头），且字面 bash 转义 `\w` 不出现。
    // 完整标记必然已在流中（B/C/D;1 短 needle 在其之后且累积连续），
    // let-else 仅作防御。
    let a_end = find_subslice(&received, A_FULL).map(|p| p + A_FULL.len());
    let b_start = find_subslice(&received, B_FULL);
    let (Some(a_end), Some(b_start)) = (a_end, b_start) else {
        panic!(
            "A/B full markers must be present (short needles found); stream: {:?}",
            String::from_utf8_lossy(&received)
        );
    };
    let prompt = String::from_utf8_lossy(&received[a_end..b_start]);
    // 剥离 zle 重绘控制序列（见 strip_terminal_controls 文档）后检查可见文本：
    // prompt 须以展开 cwd（`~` 或 `/`）起始——Finding 1 修复的语义证明。
    let visible = strip_terminal_controls(&prompt);
    let trimmed = visible.trim();
    assert!(
        trimmed.starts_with('~') || trimmed.starts_with('/'),
        "zsh prompt between A and B must show expanded cwd (%~), got visible: {trimmed:?} (raw: {prompt:?})"
    );
    assert!(
        !prompt.contains("\\w"),
        "literal bash escape \\w must not leak into zsh prompt: {trimmed:?}"
    );
}

/// fish 端到端（T6 Step 4 / M7 机制层）：spawn /usr/bin/fish（`--no-config`
/// 密封启动——fish 4.x 选项；3.x 无此选项时 spawn 报错、测试如实失败而非
/// 静默跳过）→ 注入 integration → 发送 `pwd` 与 `false`（退出码 1），断言
/// 字节流按序含 `]133;A`、`]133;B`、`]133;D;1`。
///
/// **无 C 针**：fish 集成有意不发 C（fish ≥ 4 原生 `133;D;<code>` 先闭合块、
/// 冗余 D 被忽略——见 `fish_script` 文档）；且 fish 原生 `133;C;cmdline_url=`
/// 携带参数、被解析器忽略——原始流中的 `133;C` 子串属原生标记，不作断言。
/// `133;D;1` 在 fish 4.x 流中出现两次（原生先、集成脚本后），均满足针。
///
/// `/usr/bin/fish` 缺失时干净 SKIP（与 zsh e2e 同模式）。其余防御模式与
/// bash/zsh e2e 相同（先订阅、超时+流 dump、跨事件分片重扫）。
#[cfg(unix)]
#[tokio::test]
async fn fish_block_markers_reach_the_bus() {
    use std::time::Duration;

    use session::SessionEvent;
    use session::bus::EventBus;

    if !std::path::Path::new("/usr/bin/fish").exists() {
        eprintln!("skipping fish e2e: /usr/bin/fish not present on this system");
        return;
    }

    // 持锁全程：shell source integration.fish 期间并发 truncate 会损坏脚本。
    let _guard = INTEGRATION_LOCK.lock().await;

    const NEEDLES: [&[u8]; 3] = [b"\x1b]133;A", b"\x1b]133;B", b"\x1b]133;D;1"];
    // 带 BEL 终止符的完整 A 标记：用于切出 A 与 B 之间的 prompt 文本。
    const A_FULL: &[u8] = b"\x1b]133;A\x07";
    const B_FULL: &[u8] = b"\x1b]133;B\x07";

    let bus = EventBus::new(64);
    // 先订阅再 spawn/注入：总线无历史回放，避免错过标记。
    let mut rx = bus.subscribe();
    // `--no-config`：密封启动——跳过用户/系统配置文件（fish 4.x 选项名；
    // 集成脚本本就经 bootstrap 显式 source，跳过 rc 不影响被测契约）。
    let backend = session::pty::PtyBackend::spawn("/usr/bin/fish", &["--no-config"], bus.clone())
        .expect("spawn /usr/bin/fish");
    let pane = backend.list_panes().await.remove(0);

    inject_into(&backend, &pane, Shell::Fish)
        .await
        .expect("inject integration");

    // 注入与命令按序写入 PTY：fish 顺序处理 source → pwd → false。
    backend.send_input(&pane, "pwd\n").await.unwrap();
    backend.send_input(&pane, "false\n").await.unwrap();

    // 累积 Output 字节（标记可能跨事件分片），10 秒内确认三个标记齐备。
    let mut received: Vec<u8> = Vec::new();
    let mut positions: [Option<usize>; 3] = [None; 3];
    let done = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(SessionEvent::Output { bytes, .. }) = rx.recv().await {
                received.extend_from_slice(&bytes);
                for (i, needle) in NEEDLES.iter().enumerate() {
                    if positions[i].is_none() && received.len() >= needle.len() {
                        positions[i] = find_subslice(&received, needle);
                    }
                }
                if positions.iter().all(Option::is_some) {
                    break;
                }
            }
        }
    })
    .await
    .is_ok();

    assert!(
        done,
        "timed out waiting for OSC 133 markers; stream so far: {:?}",
        String::from_utf8_lossy(&received)
    );

    // 每块时序：A（prompt）< B（命令开始）< D;1（退出码）。
    assert!(
        positions[0] < positions[1] && positions[1] < positions[2],
        "marker order A < B < D;1 violated: {positions:?}"
    );

    // prompt 装饰运行时证明：A 与 B 之间的 prompt 文本是展开后的 cwd
    // （prompt_pwd：以 `~` 或 `/` 起始）。完整标记必然已在流中。
    let a_end = find_subslice(&received, A_FULL).map(|p| p + A_FULL.len());
    let b_start = find_subslice(&received, B_FULL);
    let (Some(a_end), Some(b_start)) = (a_end, b_start) else {
        panic!(
            "A/B full markers must be present (short needles found); stream: {:?}",
            String::from_utf8_lossy(&received)
        );
    };
    let prompt = String::from_utf8_lossy(&received[a_end..b_start]);
    let visible = strip_terminal_controls(&prompt);
    let trimmed = visible.trim();
    assert!(
        trimmed.starts_with('~') || trimmed.starts_with('/'),
        "fish prompt between A and B must show expanded cwd (prompt_pwd), got visible: {trimmed:?} (raw: {prompt:?})"
    );
}

/// PowerShell 端到端（T6 Step 4 / M4）：spawn pwsh（7.x，`-NoProfile`）→
/// 注入 integration → 发送 `cmd /c exit 1`（原生命令退出码 1），断言字节流
/// 按序含 `]133;A`、`]133;B`、`]133;C`、`]133;D;1`，且 A→B prompt 段含
/// cwd 装饰（`<cwd> $ `）。
///
/// pwsh 缺失时干净 SKIP（本机经 winget 安装 Microsoft.PowerShell 7.x；
/// CI Windows 腿同理）。PS 5.1 best-effort（M4）不入门禁——单独探针记录。
///
/// 注入终结符：PS 引导命令以 CR 终结（Windows 控制台 Enter = CR；
/// `bootstrap_command` 钉死）。测试命令同样以 CR 发送。
#[cfg(windows)]
#[tokio::test]
async fn powershell_block_markers_reach_the_bus() {
    use std::time::Duration;

    use session::SessionEvent;
    use session::bus::EventBus;

    // pwsh 解析：PATH 上的 pwsh（WindowsApps 别名）优先；缺失则 SKIP。
    let pwsh = match shell_which("pwsh") {
        Some(p) => p,
        None => {
            eprintln!(
                "skipping powershell e2e: pwsh not on PATH (install Microsoft.PowerShell 7.x)"
            );
            return;
        }
    };

    // 持锁全程：shell dot-source integration.ps1 期间并发 truncate 会损坏脚本。
    let _guard = INTEGRATION_LOCK.lock().await;

    const NEEDLES: [&[u8]; 4] = [b"\x1b]133;A", b"\x1b]133;B", b"\x1b]133;C", b"\x1b]133;D;1"];
    const A_FULL: &[u8] = b"\x1b]133;A\x07";
    const B_FULL: &[u8] = b"\x1b]133;B\x07";

    let bus = EventBus::new(64);
    let mut rx = bus.subscribe();
    // `-NoProfile`：密封启动——跳过 profile（PSReadLine 仍自动加载；
    // 集成脚本经 bootstrap 显式 dot-source，不受影响）。
    let backend =
        session::pty::PtyBackend::spawn(&pwsh, &["-NoProfile"], bus.clone()).expect("spawn pwsh");
    let pane = backend.list_panes().await.remove(0);

    inject_into(&backend, &pane, Shell::PowerShell)
        .await
        .expect("inject integration");

    // 命令：原生命令退出码 1（`$?` = False、`$LASTEXITCODE` = 1 → D;1）。
    backend.send_input(&pane, "cmd /c exit 1\r").await.unwrap();

    let mut received: Vec<u8> = Vec::new();
    let mut positions: [Option<usize>; 4] = [None; 4];
    let done = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(SessionEvent::Output { bytes, .. }) = rx.recv().await {
                received.extend_from_slice(&bytes);
                for (i, needle) in NEEDLES.iter().enumerate() {
                    if positions[i].is_none() && received.len() >= needle.len() {
                        positions[i] = find_subslice(&received, needle);
                    }
                }
                if positions.iter().all(Option::is_some) {
                    break;
                }
            }
        }
    })
    .await
    .is_ok();

    assert!(
        done,
        "timed out waiting for OSC 133 markers; stream so far: {:?}",
        String::from_utf8_lossy(&received)
    );

    // 每块时序：A（prompt）< B（命令开始）< C（输出结束）< D;1（退出码）。
    assert!(
        positions[0] < positions[1] && positions[1] < positions[2] && positions[2] < positions[3],
        "marker order A < B < C < D;1 violated: {positions:?}"
    );

    // prompt 装饰运行时证明：A 与 B 之间的 prompt 文本含 cwd + `$ ` 装饰。
    let a_end = find_subslice(&received, A_FULL).map(|p| p + A_FULL.len());
    let b_start = find_subslice(&received, B_FULL);
    let (Some(a_end), Some(b_start)) = (a_end, b_start) else {
        panic!(
            "A/B full markers must be present (short needles found); stream: {:?}",
            String::from_utf8_lossy(&received)
        );
    };
    let prompt = String::from_utf8_lossy(&received[a_end..b_start]);
    let visible = strip_terminal_controls(&prompt);
    assert!(
        visible.contains("$ "),
        "PS prompt between A and B must carry the `<cwd> $ ` decoration, got visible: {visible:?} (raw: {prompt:?})"
    );
}

/// 在 PATH 中查找可执行文件（Windows：逐个候选名尝试 `where` 语义的
/// 简化——直接试 spawn 不可行时，用 PATH 扫描）。
#[cfg(windows)]
fn shell_which(name: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(format!("{name}.exe")))
        .find(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
}
