//! [`ZellijBackend`]：zellij 只读观测后端（Task 7；设计文档 §4.3）。
//!
//! # 架构（T0 spike §5 机制结论）
//!
//! 每个后端实例 attach 到一个**已存在**的 zellij 会话（只读旁观，绝不注入）：
//!
//! - **事件流（T0 首选事件源）**：`zellij --session <name> events` 子进程输出
//!   JSONL——首帧 `initial_state` 全量 pane 快照 + 增量事件（`pane_opened` /
//!   `pane_closed` / `pane_exited` / `pane_focused` / ...）。reader 线程逐行解析：
//!   - 带 pane 的事件行 → [`SessionEvent::Output`]（bytes = 原始 JSONL 行；
//!     **注意**：payload 是 zellij 结构化会话事件，非终端原始字节——zellij
//!     events 机制不携带终端输出；内容捕获 = `dump-screen`，Phase 1 范围外）。
//!     pane 标识两种线格式都要认：`pane_closed`/`pane_exited`/`pane_focused`
//!     为顶层 `pane_id`；`pane_opened` 为嵌套 `pane.pane_id`（T7 探针实证，
//!     0.46.2）。
//!   - `pane_closed` → 额外 publish [`SessionEvent::PaneDestroyed`] 并移出注册表
//!     （pane 生命周期属最小契约集，设计文档 §3.3；tmux 后端同型）。
//!     `pane_exited`（命令退出）**不**触发销毁——pane 在 zellij 中存活
//!     （无 `--close-on-exit` 时命令退出后 pane 保留，T7 探针实证）。
//!   - `initial_state` → 仅初始化/替换注册表（快照非事件；当前状态经
//!     `list_panes` 查询）。
//!   - 无 pane 归属的事件（`tab_*` / `mode_changed` / `client_*` /
//!     `session_renamed` / `session_ending`）→ 忽略（pane 中心契约无归属；
//!     `session_ending` 后流随会话死亡 EOF → mark_dead 兜底）。
//!   - 畸形 JSON 行 → 忽略（防御；不 panic）。
//! - **EOF / 读错误**（会话被杀 → events 进程退出，T7 探针实证）→ 对全部注册
//!   pane publish `PaneDestroyed` 并标记后端死亡（**不 panic**，tmux 同型）。
//! - **`list_panes`（zellij CLI）**：每次调用 spawn 一个短命
//!   `zellij --session <name> events`，读取首帧 `initial_state` 解析**终端 pane**
//!   （`is_plugin != true`；zellij 会话恒含 bars/tab-bar/status-bar 等插件 pane，
//!   属 UI chrome 非终端，T7 探针实证）后立即 kill 子进程。`dump-layout` 不携带
//!   运行时 pane id（探针实证），故 events 首帧是唯一 CLI pane 快照源。会话缺失/
//!   CLI 失败 → 空 vec（tmux 后端同型；reader 线程将经 EOF 标记死亡）。
//! - **`send_input` = 诚实拒绝（Phase 1 安全不变量，load-bearing）**：
//!   `Err("zellij backend is read-only (Phase 1)")`——无条件、任何 pane、任何
//!   文本；**绝不调用** `zellij action write/write-chars/send-keys/paste` 等注入
//!   命令，绝不伪造成功。Phase 1 zellij = 只读观测（注入须经审批 bridge +
//!   审计，属 protocol 层职责，未来任务）。
//!
//! # 生命周期
//!
//! - `attach` 预检会话存在（`zellij list-sessions -s`）→ spawn events 流 →
//!   **同步消费首帧**（initial_state 种子注册表 + 保证流已连接：attach 返回后
//!   会话事件必达 reader，集成测试据此免 sleep 竞态）→ spawn reader 线程。
//! - 后端持有 events 子进程句柄；**drop → kill + wait**（zellij events 不读
//!   stdin，stdin EOF 不终止进程——T7 探针实证；故不同于 tmux 的 stdin 保活
//!   模式）。reader 线程不收割子进程（所有权在后端）：会话先死时子进程成为
//!   zombie 直至后端 drop（有界；drop 收割）。
//! - 单拥有者模型（T7 契约）：状态经 `Arc<Inner>` + `Mutex` 共享；两个 future
//!   仅捕获 owned 值（session 克隆 / 无捕获），`Send` 经编译器验证。
//!
//! # 已知限制（Phase 1）
//!
//! - 只读：无输入注入（有意，安全不变量）。
//! - `Output` payload = zellij 事件 JSONL（非终端字节）；终端内容捕获
//!   （`dump-screen` / `subscribe`）属未来任务。
//! - 仅观测 attach 时存在的会话；会话创建（headless 需 pty，T0 §5）不在本后端
//!   职责内。
//! - `list_panes` 每次调用 spawn 一个 zellij 进程（毫秒级；tmux CLI 同级别）。
//! - `attach` 同步等待 events 首帧：会话存在但 zellij 服务端僵死时 attach 阻塞
//!   （tmux 阻塞 CLI 调用同级别已知限制）。

use std::future::Future;
use std::io::{BufRead, Read};
use std::pin::Pin;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use crate::bus::EventBus;
use crate::{PaneId, SessionBackend, SessionEvent};

/// `send_input` 的诚实拒绝错误文本（Phase 1 只读安全不变量——精确字符串，
/// 测试钉扎；永不变化直至 Phase 2 注入路径经审批 bridge 落地）。
pub const READ_ONLY_REJECTION: &str = "zellij backend is read-only (Phase 1)";

/// [`ZellijBackend::attach`] 失败的错误类型。
#[derive(Debug)]
pub enum ZellijError {
    /// 目标会话不存在（或 zellij 服务器未运行/会话未创建）。
    SessionNotFound {
        /// 目标会话名。
        session: String,
        /// `zellij list-sessions` 报告的错误信息。
        detail: String,
    },
    /// `zellij` 子进程 spawn 失败（如 zellij 未安装）。
    Spawn {
        /// 底层 IO 错误。
        source: std::io::Error,
    },
}

impl std::fmt::Display for ZellijError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SessionNotFound { session, detail } => {
                write!(f, "zellij session {session:?} not found: {detail}")
            }
            Self::Spawn { source } => {
                write!(f, "failed to spawn zellij process: {source}")
            }
        }
    }
}

impl std::error::Error for ZellijError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Spawn { source } => Some(source),
            Self::SessionNotFound { .. } => None,
        }
    }
}

/// 预检：`zellij list-sessions -s`（仅会话名，一行一个）中是否存在 `session`。
///
/// 返回 `Ok(true/false)`；spawn 失败（zellij 未安装）→ [`ZellijError::Spawn`]。
fn session_exists(session: &str) -> Result<bool, ZellijError> {
    let out = Command::new("zellij")
        .args(["list-sessions", "-s"])
        .stderr(Stdio::piped())
        .output()
        .map_err(|source| ZellijError::Spawn { source })?;
    if !out.status.success() {
        // 双 rc 约定（如实记录）：无会话时 T0 spike 记录 rc=0（长格式
        // `list-sessions`，spike-results §5.2）；T7 探针记录 rc=1（`-s` 短
        // 格式）——两次观察均 0.46.2，成因未定（疑 flag 形式差异）。对两种
        // 约定均稳健：!success() → false + 下方精确文本匹配（皆不误判）。
        return Ok(false);
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(text.lines().any(|line| line.trim() == session))
}

/// 从 `initial_state` 帧提取**终端 pane** id（`is_plugin != true`；插件 pane
/// ——bars/tab-bar/status-bar/about——属 UI chrome 非终端，排除）。
///
/// 畸形帧（无 `panes` 数组 / 元素无字符串 `pane_id`）→ 跳过该元素（防御）。
fn initial_state_panes(frame: &Value) -> Vec<PaneId> {
    let Some(panes) = frame.get("panes").and_then(Value::as_array) else {
        return Vec::new();
    };
    panes
        .iter()
        .filter(|p| p.get("is_plugin").and_then(Value::as_bool) != Some(true))
        .filter_map(|p| p.get("pane_id").and_then(Value::as_str))
        .map(str::to_owned)
        .collect()
}

/// spawn 短命 `zellij --session <name> events`，读取首帧 `initial_state` 并提取
/// 终端 pane id，随后 kill 子进程（`list_panes` 与 attach 首帧共用）。
///
/// 会话缺失（events rc=1 + 错误）/ EOF 无 initial_state / spawn 失败 → `None`
/// （调用方视为"列不出 pane"，tmux 后端 `list_tmux_panes` 同型）。
fn list_zellij_panes(session: &str) -> Option<Vec<PaneId>> {
    let mut child = Command::new("zellij")
        .args(["--session", session, "events"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // stdout 恒 piped（take 的 None 分支为防御）：无论读取结果如何都收割子
    // 进程（不留孤儿）。
    let result = match child.stdout.take() {
        Some(stdout) => read_initial_state_panes(stdout),
        None => None,
    };
    let _ = child.kill();
    let _ = child.wait();
    result
}

/// 从 events 子进程 stdout 读取至首帧 `initial_state`（JSON 解析 + `panes`
/// 数组存在即认定），返回终端 pane id。非 JSON 行/无 pane 字段行跳过（防御）；
/// EOF 未见 initial_state → `None`。
fn read_initial_state_panes(stdout: impl Read) -> Option<Vec<PaneId>> {
    let mut reader = std::io::BufReader::new(stdout);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => return None, // EOF：会话不存在/已死。
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
        let Ok(frame) = serde_json::from_str::<Value>(line.trim_end()) else {
            continue; // 非 JSON 行（防御）：继续读。
        };
        if frame.get("event").and_then(Value::as_str) == Some("initial_state")
            && frame.get("panes").is_some()
        {
            return Some(initial_state_panes(&frame));
        }
        // 首帧前的其他事件行（不应出现）：跳过。
    }
}

/// 后端句柄与 reader 线程共享的状态。
struct Inner {
    state: Mutex<State>,
}

struct State {
    /// 已知**终端 pane** 注册表（mark_dead diff 基准；插件 pane 不入册）。
    panes: Vec<PaneId>,
    /// events 流已丢失（会话被杀/进程退出）。
    dead: bool,
}

/// 标记后端死亡：对全部已知 pane publish `PaneDestroyed`（幂等——`dead` 标志
/// 防重复），随后清空注册表。events 流 EOF/读错误时调用。**不 panic**。
fn mark_dead(inner: &Inner, bus: &EventBus) {
    let panes = {
        let mut state = inner.state.lock().unwrap();
        if state.dead {
            return;
        }
        state.dead = true;
        std::mem::take(&mut state.panes)
    };
    for pane in panes {
        let _ = bus.publish(SessionEvent::PaneDestroyed { pane });
    }
}

/// 事件的 pane 归属：顶层 `pane_id`（`pane_closed`/`pane_exited`/`pane_focused`
/// 等）或嵌套 `pane.pane_id`（`pane_opened`，T7 探针实证两种线格式）。
/// 无归属 → `None`（调用方忽略该行）。
fn event_pane_id(event: &Value) -> Option<PaneId> {
    if let Some(id) = event.get("pane_id").and_then(Value::as_str) {
        return Some(id.to_owned());
    }
    event
        .get("pane")
        .and_then(|p| p.get("pane_id"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// 解析一行 zellij events JSONL 并派发事件（reader 线程与 attach 首帧共用）。
fn handle_line(inner: &Inner, bus: &EventBus, line: &[u8]) {
    let Ok(event) = serde_json::from_slice::<Value>(line) else {
        return; // 畸形行（防御）：忽略，不 panic。
    };
    let event_type = event.get("event").and_then(Value::as_str).unwrap_or("");

    if event_type == "initial_state" {
        // 全量快照：替换注册表（仅终端 pane）。快照非事件——不 publish。
        let panes = initial_state_panes(&event);
        let mut state = inner.state.lock().unwrap();
        if !state.dead {
            state.panes = panes;
        }
        return;
    }

    let Some(pane) = event_pane_id(&event) else {
        return; // 无 pane 归属（tab_*/mode/client/session 事件）：忽略。
    };

    // 事件流忠实回流：原始 JSONL 行 → Output（pane 标识见上）。
    let _ = bus.publish(SessionEvent::Output {
        pane: pane.clone(),
        bytes: line.to_vec(),
    });

    if event_type == "pane_closed" {
        // pane 销毁（最小契约集，§3.3）：publish PaneDestroyed + 移出注册表。
        let _ = bus.publish(SessionEvent::PaneDestroyed { pane: pane.clone() });
        inner.state.lock().unwrap().panes.retain(|p| *p != pane);
    } else if event_type == "pane_opened" {
        // pane_opened：终端 pane 入册（mark_dead 覆盖完备——快照后新开的 pane
        // 在流死亡时也能收到 PaneDestroyed）；插件 pane 不入册。
        let is_plugin = event
            .get("pane")
            .and_then(|p| p.get("is_plugin"))
            .and_then(Value::as_bool);
        if is_plugin != Some(true) {
            let mut state = inner.state.lock().unwrap();
            if !state.dead && !state.panes.contains(&pane) {
                state.panes.push(pane.clone());
            }
        }
    }
    // pane_exited（命令退出，pane 存活——注册表保留）及其他 pane 事件：仅
    // Output 回流。
}

/// 启动 events 流 stdout 的 reader 线程：逐行解析 JSONL、派发事件；EOF/读错误
/// → mark_dead。阻塞读不需要 tokio（bus publish 是同步 `broadcast::send`），
/// 与 PtyBackend/TmuxBackend reader 线程同理由。子进程收割归后端 drop（见模块
/// 文档）：reader 不持有 `Child`。
fn spawn_reader(inner: Arc<Inner>, stdout: impl Read + Send + 'static, bus: EventBus) {
    std::thread::spawn(move || {
        let mut reader = std::io::BufReader::new(stdout);
        let mut line: Vec<u8> = Vec::new();
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) => break, // EOF：events 进程退出（会话被杀等）。
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                // 读错误视同流丢失：不 panic。
                Err(_) => break,
            }
            if line.last() == Some(&b'\n') {
                line.pop();
            }
            handle_line(&inner, &bus, &line);
        }
        mark_dead(&inner, &bus);
    });
}

/// zellij 只读观测后端（Task 7）。
///
/// 后端自身仅持有会话名 + events 子进程句柄（均 `Send`）；trait 方法的 future
/// 仅捕获 owned 值，`Send` 经编译器验证。pane 注册表（`Arc<Inner>`）仅与
/// reader 线程共享——状态属观测流侧：后端 drop 后 reader 经 EOF 标记死亡退出。
pub struct ZellijBackend {
    /// attach 的 zellij 会话名（future 克隆用；immutable）。
    session: String,
    /// events 流子进程：drop 时 kill + wait 收割（zellij events 不读 stdin，
    /// 无 tmux 式 stdin 保活路径——T7 探针实证）。`None` = 已收割/未 spawn。
    child: Option<Child>,
}

impl ZellijBackend {
    /// attach 到已存在的 zellij 会话 `session_name`（只读旁观），返回后端句柄。
    ///
    /// 会话所有权不变量（计划钉扎，tmux 同型）：仅 attach 用户显式命名的会话；
    /// 演示/测试一律 `tess-*` 前缀。本函数不强制前缀，调用方须遵守。
    ///
    /// # Errors
    ///
    /// - 会话不存在（含 zellij 服务器未运行）→ [`ZellijError::SessionNotFound`]；
    /// - `zellij` 子进程 spawn 失败 → [`ZellijError::Spawn`]。
    pub fn attach(session_name: &str, bus: EventBus) -> Result<Self, ZellijError> {
        // 预检会话存在：缺失时给出清晰错误（tmux has-session 预检同型）。
        if !session_exists(session_name)? {
            return Err(ZellijError::SessionNotFound {
                session: session_name.to_owned(),
                detail: "zellij list-sessions does not list the session".to_owned(),
            });
        }

        // events 流子进程：stdout → reader 线程；stdin/stderr → null（events
        // 不读 stdin；stderr 为空——探针实证；错误经退出码 + EOF 检测）。
        let mut child = Command::new("zellij")
            .args(["--session", session_name, "events"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|source| ZellijError::Spawn { source })?;
        let stdout = child.stdout.take().expect("stdout 已 piped");

        let inner = Arc::new(Inner {
            state: Mutex::new(State {
                panes: Vec::new(),
                dead: false,
            }),
        });

        // 同步消费首帧（initial_state）：种子注册表 + 保证流已连接（attach
        // 返回后会话事件必达 reader——集成测试免 sleep 竞态的确定性基础）。
        // 首帧读取失败/EOF（会话恰在此刻死亡）：注册表留空，reader 线程将经
        // EOF 标记死亡（不 panic）。
        let mut first = std::io::BufReader::new(stdout);
        let mut line: Vec<u8> = Vec::new();
        let got_first = loop {
            match first.read_until(b'\n', &mut line) {
                Ok(0) => break false,
                Ok(_) => break true,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break false,
            }
        };
        if got_first {
            if line.last() == Some(&b'\n') {
                line.pop();
            }
            handle_line(&inner, &bus, &line);
        }

        spawn_reader(Arc::clone(&inner), first, bus);

        Ok(Self {
            session: session_name.to_owned(),
            child: Some(child),
        })
    }
}

impl Drop for ZellijBackend {
    fn drop(&mut self) {
        // kill + wait 收割 events 子进程（会话仍活时后端 drop 不留孤儿进程；
        // 会话先死时此处收割 zombie）。reader 线程随后经 EOF 退出（mark_dead
        // 幂等，不阻塞 drop）。
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl SessionBackend for ZellijBackend {
    fn list_panes(&self) -> Pin<Box<dyn Future<Output = Vec<PaneId>> + Send + '_>> {
        // 仅捕获 owned session（R9 boxed future Send；不依赖 &self 生命周期）。
        let session = self.session.clone();
        Box::pin(async move {
            // 短命 events spawn 读首帧（权威快照；CLI 失败/会话缺失 → 空）。
            list_zellij_panes(&session).unwrap_or_default()
        })
    }

    fn send_input(
        &self,
        _pane: &PaneId,
        _text: &str,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        // 诚实拒绝（Phase 1 只读安全不变量）：无条件 Err，绝不注入、绝不伪造
        // 成功。无 self/注册表捕获（拒绝不依赖实例或流状态）。
        Box::pin(async move { Err(READ_ONLY_REJECTION.to_owned()) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SessionEvent;

    /// T7 探针实capture的 initial_state 帧（0.46.2；终端 pane + 4 插件 pane）。
    const INITIAL_STATE_FIXTURE: &str = r#"{"event":"initial_state","session_name":"probe","tabs":[{"tab_id":0,"position":0,"name":"Tab #1","is_fullscreen_active":false,"is_sync_panes_active":false,"are_floating_panes_visible":true}],"panes":[{"pane_id":"terminal_0","tab_id":0,"title":"root@host: ~","is_plugin":false,"is_floating":false,"is_fullscreen":false,"is_suppressed":false,"is_selectable":true,"exited":false,"exit_status":null,"terminal_command":null,"plugin_url":null},{"pane_id":"plugin_0","tab_id":0,"title":"(.) - zellij:bars","is_plugin":true,"is_floating":false,"is_fullscreen":false,"is_suppressed":true,"is_selectable":true,"exited":false,"exit_status":null,"terminal_command":null,"plugin_url":"zellij:bars"},{"pane_id":"plugin_2","tab_id":0,"title":"tab-bar","is_plugin":true,"is_floating":false,"is_fullscreen":false,"is_suppressed":false,"is_selectable":false,"exited":false,"exit_status":null,"terminal_command":null,"plugin_url":"tab-bar"},{"pane_id":"plugin_3","tab_id":0,"title":"status-bar","is_plugin":true,"is_floating":false,"is_fullscreen":false,"is_suppressed":false,"is_selectable":false,"exited":false,"exit_status":null,"terminal_command":null,"plugin_url":"status-bar"},{"pane_id":"plugin_4","tab_id":0,"title":"About Zellij","is_plugin":true,"is_floating":true,"is_fullscreen":false,"is_suppressed":false,"is_selectable":true,"exited":false,"exit_status":null,"terminal_command":null,"plugin_url":"about"}],"clients":[{"client_id":1,"is_web_client":false,"tab_id":0,"pane_id":"plugin_4","mode":"normal"}]}"#;

    /// T7 探针实capture的 pane_opened 行（嵌套 `pane.pane_id` 线格式）。
    const PANE_OPENED_FIXTURE: &str = r#"{"event":"pane_opened","pane":{"pane_id":"terminal_1","tab_id":0,"title":"bash -c echo T7_S3; sleep 60","is_plugin":false,"is_floating":false,"is_fullscreen":false,"is_suppressed":false,"is_selectable":true,"exited":false,"exit_status":null,"terminal_command":"bash -c echo T7_S3; sleep 60","plugin_url":null}}"#;

    /// T7 探针实capture的 pane_closed 行（顶层 `pane_id` 线格式）。
    const PANE_CLOSED_FIXTURE: &str =
        r#"{"event":"pane_closed","pane_id":"terminal_1","tab_id":0}"#;

    /// T7 探针实capture的 pane_exited 行（命令退出；pane 存活）。
    const PANE_EXITED_FIXTURE: &str =
        r#"{"event":"pane_exited","pane_id":"terminal_2","tab_id":0,"exit_status":0}"#;

    fn fixture() -> (
        Arc<Inner>,
        ZellijBackend,
        EventBus,
        tokio::sync::broadcast::Receiver<SessionEvent>,
    ) {
        let bus = EventBus::new(64);
        let rx = bus.subscribe();
        let inner = Arc::new(Inner {
            state: Mutex::new(State {
                panes: vec!["terminal_0".to_owned()],
                dead: false,
            }),
        });
        let backend = ZellijBackend {
            session: "tess-test-unit".to_owned(),
            child: None,
        };
        (inner, backend, bus, rx)
    }

    // ---- list_panes 解析（mock CLI 输出 = 探针实证帧）----

    #[test]
    fn initial_state_extracts_terminal_panes_only() {
        let frame: Value = serde_json::from_str(INITIAL_STATE_FIXTURE).unwrap();
        assert_eq!(initial_state_panes(&frame), vec!["terminal_0".to_owned()]);
    }

    #[test]
    fn initial_state_keeps_multiple_terminal_panes() {
        let frame: Value = serde_json::from_str(
            r#"{"event":"initial_state","panes":[{"pane_id":"terminal_0","is_plugin":false},{"pane_id":"plugin_0","is_plugin":true},{"pane_id":"terminal_1","is_plugin":false}]}"#,
        )
        .unwrap();
        assert_eq!(
            initial_state_panes(&frame),
            vec!["terminal_0".to_owned(), "terminal_1".to_owned()]
        );
    }

    #[test]
    fn initial_state_malformed_elements_skipped() {
        // 元素无 pane_id / 非对象：跳过不 panic。
        let frame: Value = serde_json::from_str(
            r#"{"event":"initial_state","panes":[{"is_plugin":false},{"pane_id":"terminal_0","is_plugin":false},"junk",null]}"#,
        )
        .unwrap();
        assert_eq!(initial_state_panes(&frame), vec!["terminal_0".to_owned()]);
    }

    #[test]
    fn read_initial_state_panes_skips_non_json_then_parses() {
        // 首帧前混入非 JSON 行（防御路径）：跳过后仍解析 initial_state。
        let data = format!("not json at all\n{INITIAL_STATE_FIXTURE}\n");
        assert_eq!(
            read_initial_state_panes(data.as_bytes()),
            Some(vec!["terminal_0".to_owned()])
        );
    }

    #[test]
    fn read_initial_state_panes_eof_without_frame_is_none() {
        assert_eq!(read_initial_state_panes("".as_bytes()), None);
        assert_eq!(
            read_initial_state_panes(&b"garbage\nmore garbage\n"[..]),
            None
        );
    }

    // ---- 事件派发（mock CLI 输出 → SessionEvent）----

    #[test]
    fn pane_opened_nested_shape_routes_to_output_and_registers() {
        let (inner, _backend, bus, mut rx) = fixture();
        handle_line(&inner, &bus, PANE_OPENED_FIXTURE.as_bytes());
        match rx.try_recv() {
            Ok(SessionEvent::Output { pane, bytes }) => {
                assert_eq!(pane, "terminal_1");
                assert_eq!(bytes, PANE_OPENED_FIXTURE.as_bytes());
            }
            other => panic!("expected Output, got {other:?}"),
        }
        // pane_opened 不触发销毁；终端 pane 入册（mark_dead 覆盖完备）。
        assert_eq!(
            inner.state.lock().unwrap().panes,
            vec!["terminal_0".to_owned(), "terminal_1".to_owned()]
        );
    }

    #[test]
    fn pane_opened_plugin_pane_not_registered() {
        // 插件 pane 的 pane_opened：Output 仍忠实回流，但不入注册表（UI chrome）。
        let (inner, _backend, bus, mut rx) = fixture();
        handle_line(
            &inner,
            &bus,
            r#"{"event":"pane_opened","pane":{"pane_id":"plugin_9","is_plugin":true}}"#.as_bytes(),
        );
        match rx.try_recv() {
            Ok(SessionEvent::Output { pane, .. }) => assert_eq!(pane, "plugin_9"),
            other => panic!("expected Output, got {other:?}"),
        }
        assert_eq!(
            inner.state.lock().unwrap().panes,
            vec!["terminal_0"],
            "plugin pane not registered"
        );
    }

    #[test]
    fn pane_closed_top_level_shape_publishes_output_and_destroyed() {
        let (inner, _backend, bus, mut rx) = fixture();
        // 注册表预置 terminal_1（快照语义），pane_closed 应移出。
        inner.state.lock().unwrap().panes = vec!["terminal_0".to_owned(), "terminal_1".to_owned()];
        handle_line(&inner, &bus, PANE_CLOSED_FIXTURE.as_bytes());
        match rx.try_recv() {
            Ok(SessionEvent::Output { pane, .. }) => assert_eq!(pane, "terminal_1"),
            other => panic!("expected Output, got {other:?}"),
        }
        match rx.try_recv() {
            Ok(SessionEvent::PaneDestroyed { pane }) => assert_eq!(pane, "terminal_1"),
            other => panic!("expected PaneDestroyed, got {other:?}"),
        }
        assert_eq!(
            rx.try_recv().unwrap_err(),
            tokio::sync::broadcast::error::TryRecvError::Empty
        );
        assert_eq!(
            inner.state.lock().unwrap().panes,
            vec!["terminal_0"],
            "closed pane removed from registry"
        );
    }

    #[test]
    fn pane_exited_is_output_only_pane_survives() {
        // pane_exited（命令退出）≠ 销毁：pane 在 zellij 中存活（探针实证）。
        let (inner, _backend, bus, mut rx) = fixture();
        inner.state.lock().unwrap().panes = vec!["terminal_0".to_owned(), "terminal_2".to_owned()];
        handle_line(&inner, &bus, PANE_EXITED_FIXTURE.as_bytes());
        match rx.try_recv() {
            Ok(SessionEvent::Output { pane, .. }) => assert_eq!(pane, "terminal_2"),
            other => panic!("expected Output, got {other:?}"),
        }
        assert!(
            matches!(
                rx.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ),
            "pane_exited must NOT publish PaneDestroyed"
        );
        assert_eq!(
            inner.state.lock().unwrap().panes,
            vec!["terminal_0".to_owned(), "terminal_2".to_owned()],
            "exited pane stays in registry"
        );
    }

    #[test]
    fn initial_state_line_seeds_registry_without_publishing() {
        let (inner, _backend, bus, mut rx) = fixture();
        handle_line(&inner, &bus, INITIAL_STATE_FIXTURE.as_bytes());
        assert!(
            matches!(
                rx.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ),
            "initial_state is a snapshot, not an event"
        );
        assert_eq!(
            inner.state.lock().unwrap().panes,
            vec!["terminal_0".to_owned()]
        );
    }

    #[test]
    fn paneless_events_are_ignored() {
        // tab_*/client_*/session_* 无 pane 归属：忽略（pane 中心契约）。
        let (inner, _backend, bus, mut rx) = fixture();
        for line in [
            r#"{"event":"tab_created","tab_id":1}"#,
            r#"{"event":"mode_changed","mode":"Normal"}"#,
            r#"{"event":"client_attached","client_id":2}"#,
            r#"{"event":"session_renamed","session_name":"new"}"#,
            r#"{"event":"session_ending"}"#,
        ] {
            handle_line(&inner, &bus, line.as_bytes());
        }
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn malformed_lines_are_ignored_without_panic() {
        let (inner, _backend, bus, mut rx) = fixture();
        for line in [
            "",
            "not json",
            r#"{"no_event_field":"x"}"#,
            r#"{"event":123}"#,
            r#"{"event":"pane_closed"}"#, // 无 pane 归属
            "{\"broken\": ",
        ] {
            handle_line(&inner, &bus, line.as_bytes());
        }
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn mark_dead_publishes_destroyed_for_registry_panes_idempotently() {
        let (inner, _backend, bus, mut rx) = fixture();
        inner.state.lock().unwrap().panes = vec!["terminal_0".to_owned(), "terminal_1".to_owned()];
        mark_dead(&inner, &bus);
        let mut destroyed = Vec::new();
        while let Ok(SessionEvent::PaneDestroyed { pane }) = rx.try_recv() {
            destroyed.push(pane);
        }
        destroyed.sort();
        assert_eq!(
            destroyed,
            vec!["terminal_0".to_owned(), "terminal_1".to_owned()]
        );
        assert!(inner.state.lock().unwrap().panes.is_empty());
        // 幂等：第二次 mark_dead 不再 publish。
        mark_dead(&inner, &bus);
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
    }

    // ---- read-only 拒绝（精确字符串 + 无条件性）----

    #[tokio::test]
    async fn send_input_rejects_with_exact_read_only_error() {
        let (_inner, backend, _bus, _rx) = fixture();
        let err = backend
            .send_input(&"terminal_0".to_owned(), "echo hello\n")
            .await
            .unwrap_err();
        assert_eq!(err, READ_ONLY_REJECTION);
        assert_eq!(err, "zellij backend is read-only (Phase 1)");
    }

    #[tokio::test]
    async fn send_input_rejects_unknown_pane_and_empty_text_identically() {
        // 拒绝无条件：未知 pane / 空文本 / 任意文本同一精确错误。
        let (_inner, backend, _bus, _rx) = fixture();
        for (pane, text) in [
            ("%99".to_owned(), "x"),
            ("terminal_999".to_owned(), ""),
            (String::new(), "rm -rf /"),
        ] {
            let err = backend.send_input(&pane, text).await.unwrap_err();
            assert_eq!(err, READ_ONLY_REJECTION);
        }
    }
}
