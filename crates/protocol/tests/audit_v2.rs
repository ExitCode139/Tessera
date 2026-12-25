//! Task 1（不可变审计日志 v2）集成测试——TDD RED 先行。
//!
//! 钉扎 brief 接口契约（task-1-brief.md）：
//! - 哈希口径：`hash = hex(sha256(compact JSON of {seq,ts,agent_id,session_id,
//!   pane_id,kind,payload,prev_hash}))`，字段序 = 结构声明序；首条
//!   `prev_hash = "0"*64`（已知向量钉扎，独立 sha256 实现交叉验证）；
//! - 脱敏内置规则：AWS key / GitHub token / JWT / 私钥头 / `sk-` 模式 →
//!   `[REDACTED:<name>]`；写入时脱敏（明文 secret 永不落盘）；
//! - 轮转：按日（日期变化 → 新文件，链跨文件延续）+ 64 MiB 帽（容量入口
//!   以 1 字节帽确定性钉扎轮转逻辑，不依赖精确记录字节数）；
//! - 验证器：legacy 前缀（无 seq 字段）按 legacy 段报告；篡改/截断/seq 空洞
//!   → `broken_at` 精确；legacy-after-v2 = 结构违规；空源 = 空洞完整。
//!
//! hermetic：每个测试独占临时子目录（Phase 0 EPERM 教训）+ Drop 清理；
//! 日期轮转测试用"伪造历史日期段"（2020-01-01，恒在过去）实现无时钟注入。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use protocol::ApprovalDecision;
use protocol::audit_v2::{
    AuditChainLog, AuditKind, AuditPayload, AuditRecordV2, InjectionPayload, LEGACY_AUDIT_FILENAME,
    PermissionDecisionPayload, Redactor, ToolCallPayload, record_hash, tail_records, verify_chain,
};

// ---------------------------------------------------------------------------
// 临时目录助手（Phase 0 EPERM 教训：独占子目录，非共享 /tmp 裸路径）
// ---------------------------------------------------------------------------

fn unique_nonce() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    ((std::process::id() as u64) << 32) | n
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("tessera-t1-{tag}-{}", unique_nonce()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn genesis_hash() -> String {
    "0".repeat(64)
}

/// 独立 sha256 hex（测试侧实现，与 crate 内手动 hex 编码交叉验证）。
fn sha256_hex(data: &str) -> String {
    let digest = Sha256::digest(data.as_bytes());
    let mut s = String::with_capacity(64);
    for b in digest {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn injection_payload(command: &str) -> AuditPayload {
    AuditPayload::Injection(InjectionPayload {
        command: command.to_owned(),
        exit_code: None,
        cwd: None,
        decision: None,
    })
}

fn tool_call_payload(tool: &str, args: &str) -> AuditPayload {
    AuditPayload::ToolCall(ToolCallPayload {
        tool: tool.to_owned(),
        args: args.to_owned(),
        // T5：默认无 budget-exceeded 注记（None → 线字节缺席——旧记录兼容）。
        budget_exceeded: None,
    })
}

/// 构造合法 v2 记录（hash 经 [`record_hash`] 计算——测试不重复实现哈希）。
/// 8 参数 = [`record_hash`] 钉扎字段集（allow 理由同彼）。
#[allow(clippy::too_many_arguments)]
fn make_record(
    seq: u64,
    ts: &str,
    agent_id: &str,
    session_id: Option<&str>,
    pane_id: Option<&str>,
    kind: AuditKind,
    payload: AuditPayload,
    prev_hash: &str,
) -> AuditRecordV2 {
    let hash = record_hash(
        seq, ts, agent_id, session_id, pane_id, &kind, &payload, prev_hash,
    );
    AuditRecordV2 {
        seq,
        ts: ts.to_owned(),
        agent_id: agent_id.to_owned(),
        session_id: session_id.map(str::to_owned),
        pane_id: pane_id.map(str::to_owned),
        kind,
        payload,
        prev_hash: prev_hash.to_owned(),
        hash,
    }
}

fn read_lines(path: &Path) -> Vec<String> {
    let text =
        std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    text.lines().map(str::to_owned).collect()
}

fn read_records(path: &Path) -> Vec<Value> {
    read_lines(path)
        .into_iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(&l).expect("line is valid JSON"))
        .collect()
}

/// 目录内 `audit-*.jsonl` 段文件名（字典序 = 时间序）。
fn audit_segments(dir: &Path) -> Vec<String> {
    let mut files: Vec<String> = std::fs::read_dir(dir)
        .expect("read dir")
        .map(|e| {
            e.expect("dir entry")
                .file_name()
                .into_string()
                .expect("utf8 name")
        })
        .filter(|n| n.starts_with("audit-") && n.ends_with(".jsonl"))
        .collect();
    files.sort();
    files
}

// ---------------------------------------------------------------------------
// 哈希口径：已知向量（canonical JSON 字段序 = 声明序，外部交叉验证）
// ---------------------------------------------------------------------------

#[test]
fn known_vector_injection_record_hash() {
    let canonical = format!(
        r#"{{"seq":1,"ts":"2026-01-02T03:04:05Z","agent_id":"agent-a","session_id":null,"pane_id":"pane-1","kind":"injection","payload":{{"injection":{{"command":"ls -la","exit_code":null,"cwd":null,"decision":null}}}},"prev_hash":"{}"}}"#,
        genesis_hash()
    );
    let payload = injection_payload("ls -la");
    let hash = record_hash(
        1,
        "2026-01-02T03:04:05Z",
        "agent-a",
        None,
        Some("pane-1"),
        &AuditKind::Injection,
        &payload,
        &genesis_hash(),
    );
    assert_eq!(
        hash,
        sha256_hex(&canonical),
        "canonical JSON 钉扎（字段序 = 声明序，payload 外部标签）"
    );
}

#[test]
fn known_vector_tool_call_record_hash() {
    let prev = "ab".repeat(32);
    let canonical = format!(
        r#"{{"seq":7,"ts":"2026-06-07T08:09:10Z","agent_id":"opencode","session_id":"s-1","pane_id":null,"kind":"tool_call","payload":{{"tool_call":{{"tool":"session.list","args":"pane=pane-1"}}}},"prev_hash":"{}"}}"#,
        prev
    );
    let payload = tool_call_payload("session.list", "pane=pane-1");
    let hash = record_hash(
        7,
        "2026-06-07T08:09:10Z",
        "opencode",
        Some("s-1"),
        None,
        &AuditKind::ToolCall,
        &payload,
        &prev,
    );
    assert_eq!(hash, sha256_hex(&canonical));
}

#[test]
fn record_hash_is_deterministic() {
    let payload = injection_payload("ls");
    let h1 = record_hash(
        1,
        "2026-01-01T00:00:00Z",
        "a",
        None,
        None,
        &AuditKind::Injection,
        &payload,
        &genesis_hash(),
    );
    let h2 = record_hash(
        1,
        "2026-01-01T00:00:00Z",
        "a",
        None,
        None,
        &AuditKind::Injection,
        &payload,
        &genesis_hash(),
    );
    assert_eq!(h1, h2);
    assert_eq!(h1.len(), 64);
    assert!(
        h1.chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
}

// ---------------------------------------------------------------------------
// 写入路径：canonical 字段序 + 外部标签 + 脱敏先于哈希
// ---------------------------------------------------------------------------

#[test]
fn stored_line_field_order_and_tagging() {
    let tmp = TempDir::new("canon");
    let path = tmp.path().join("chain.jsonl");
    let mut log = AuditChainLog::open_file(&path).expect("open_file");
    log.log(
        AuditKind::Injection,
        "agent-a",
        None,
        Some("pane-1"),
        injection_payload("ls -la"),
    )
    .expect("log");

    let line = read_lines(&path).remove(0);
    assert!(
        line.starts_with(r#"{"seq":1,"ts":"#),
        "字段序以 seq,ts 起始: {line}"
    );
    assert!(
        line.contains(r#""kind":"injection""#),
        "kind snake_case: {line}"
    );
    assert!(
        line.contains(
            r#""payload":{"injection":{"command":"ls -la","exit_code":null,"cwd":null,"decision":null}}"#
        ),
        "payload 外部标签 + 字段序: {line}"
    );
    let v: Value = serde_json::from_str(&line).expect("valid JSON");
    let hash = v["hash"].as_str().expect("hash field");
    assert_eq!(hash.len(), 64, "hex sha256: {hash}");
    assert!(
        hash.chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
}

#[test]
fn redact_builtins_covers_all_secret_patterns() {
    let r = Redactor::with_builtins();
    // AWS access key（AKIA + 16 位大写alnum）。
    assert_eq!(
        r.redact("key=AKIAIOSFODNN7EXAMPLE!"),
        "key=[REDACTED:aws_access_key]!"
    );
    // GitHub token（ghp_ + 恰 36 位）。
    let gh = format!("ghp_{}", "123456789012345678901234567890123456");
    assert_eq!(
        r.redact(&format!("token:{gh}")),
        "token:[REDACTED:github_token]"
    );
    // JWT（三段 base64url，首段 eyJ 起）。
    let jwt =
        "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    assert_eq!(r.redact(&format!("Bearer {jwt}")), "Bearer [REDACTED:jwt]");
    // 私钥头（含 OPENSSH 变体）。
    assert_eq!(
        r.redact("-----BEGIN OPENSSH PRIVATE KEY-----"),
        "[REDACTED:private_key]"
    );
    // sk- 模式（OpenAI/Anthropic 风格，≥16 位）。
    let sk = format!("sk-{}", "a1B2c3D4e5F6g7H8i9J0k1L2");
    assert_eq!(r.redact(&sk), "[REDACTED:api_key]");
    // 多命中：同文本各自独立替换。
    assert_eq!(
        r.redact("AKIAIOSFODNN7EXAMPLE ghp_123456789012345678901234567890123456"),
        "[REDACTED:aws_access_key] [REDACTED:github_token]"
    );
    // 负例：干净文本不变。
    assert_eq!(r.redact("ls -la /tmp && echo ok"), "ls -la /tmp && echo ok");
    // 负例：短 near-miss 不命中（长度守卫）。
    assert_eq!(r.redact("AKIA123"), "AKIA123");
    assert_eq!(r.redact("ghp_short"), "ghp_short");
}

/// Fix round Minor 4：GitHub token 脱敏覆盖全部官方前缀——classic
/// gh{p,o,u,s,r}_（≥36 位；>36 位亦完整脱敏，无尾部残留）+ fine-grained
/// `github_pat_`（≥20 位）；非 token 对照不命中。
#[test]
fn github_token_redaction_covers_all_prefixes() {
    let r = Redactor::with_builtins();
    // classic 全前缀（ghp/gho/ghu/ghs/ghr）+ 36 位。
    for prefix in ["ghp_", "gho_", "ghu_", "ghs_", "ghr_"] {
        let tok = format!("{}{}", prefix, "123456789012345678901234567890123456");
        assert_eq!(
            r.redact(&format!("token={tok}")),
            "token=[REDACTED:github_token]",
            "classic 前缀 {prefix} 应命中"
        );
    }
    // >36 位：完整脱敏（旧规则恰 36 位只匹配前 36，尾部残留磁盘）。
    let long = format!("ghp_{}", "Z".repeat(50));
    assert_eq!(r.redact(&long), "[REDACTED:github_token]");
    // fine-grained PAT（github_pat_ + ≥20 位 alnum/下划线）。
    let fine = format!("github_pat_{}", "AbCdEfGhIjKlMnOpQrStUvWxYz");
    assert_eq!(r.redact(&fine), "[REDACTED:github_token]");
    // 多命中：classic + fine-grained 各自独立替换。
    assert_eq!(
        r.redact(&format!("{long} {fine}")),
        "[REDACTED:github_token] [REDACTED:github_token]"
    );
    // 负例：短 near-miss 不命中（长度守卫）。
    assert_eq!(r.redact("github_pat_short"), "github_pat_short");
    // 负例：未知前缀不命中（ghx_ 非官方前缀）。
    let unknown = format!("ghx_{}", "123456789012345678901234567890123456");
    assert_eq!(r.redact(&unknown), unknown);
}

#[test]
fn log_redacts_secrets_before_hashing() {
    let tmp = TempDir::new("redact-log");
    let path = tmp.path().join("chain.jsonl");
    let mut log = AuditChainLog::open_file(&path).expect("open_file");
    log.log(
        AuditKind::Injection,
        "agent-a",
        None,
        Some("p1"),
        injection_payload("export K=AKIAIOSFODNN7EXAMPLE && rm -rf /"),
    )
    .expect("log");

    let text = std::fs::read_to_string(&path).expect("read");
    assert!(
        !text.contains("AKIAIOSFODNN7EXAMPLE"),
        "明文 secret 永不落盘: {text}"
    );
    let records = read_records(&path);
    assert_eq!(
        records[0]["payload"]["injection"]["command"],
        json!("export K=[REDACTED:aws_access_key] && rm -rf /")
    );
    // 脱敏后的记录仍构成完整链（哈希覆盖脱敏后形态）。
    let report = verify_chain(&path).expect("verify");
    assert_eq!(report.verified, 1);
    assert_eq!(report.broken_at, None);
    assert_eq!(report.reason, None);
}

// ---------------------------------------------------------------------------
// 链基础：open_file / 重开续链 / 空源
// ---------------------------------------------------------------------------

#[test]
fn open_file_chain_basics() {
    let tmp = TempDir::new("file-chain");
    let path = tmp.path().join("chain.jsonl");
    let mut log = AuditChainLog::open_file(&path).expect("open_file");
    log.log(
        AuditKind::ToolCall,
        "agent-a",
        Some("s-1"),
        None,
        tool_call_payload("session.list", ""),
    )
    .expect("log 1");
    log.log(
        AuditKind::PermissionDecision,
        "agent-a",
        Some("s-1"),
        Some("p1"),
        AuditPayload::PermissionDecision(PermissionDecisionPayload {
            approval_id: 1,
            decision: Some(ApprovalDecision::Approve),
            action: "ls\n".to_owned(),
        }),
    )
    .expect("log 2");

    let records = read_records(&path);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["seq"], json!(1));
    assert_eq!(records[0]["prev_hash"], json!(genesis_hash()));
    assert_eq!(records[0]["kind"], json!("tool_call"));
    assert_eq!(records[1]["seq"], json!(2));
    assert_eq!(records[1]["prev_hash"], json!(records[0]["hash"]));
    assert_eq!(records[1]["kind"], json!("permission_decision"));

    let report = verify_chain(&path).expect("verify");
    assert_eq!(report.verified, 2);
    assert_eq!(report.broken_at, None);
    assert_eq!(report.reason, None);
    assert_eq!(report.legacy_records, 0);
}

#[test]
fn reopen_file_continues_chain() {
    let tmp = TempDir::new("reopen-file");
    let path = tmp.path().join("chain.jsonl");
    {
        let mut log = AuditChainLog::open_file(&path).expect("open_file");
        log.log(
            AuditKind::ToolCall,
            "a",
            None,
            None,
            tool_call_payload("session.list", "1"),
        )
        .expect("log 1");
    }
    let mut log = AuditChainLog::open_file(&path).expect("reopen");
    log.log(
        AuditKind::ToolCall,
        "a",
        None,
        None,
        tool_call_payload("session.list", "2"),
    )
    .expect("log 2");

    let records = read_records(&path);
    assert_eq!(records[1]["seq"], json!(2));
    assert_eq!(records[1]["prev_hash"], json!(records[0]["hash"]));
    let report = verify_chain(&path).expect("verify");
    assert_eq!(report.verified, 2);
    assert_eq!(report.broken_at, None);
}

#[test]
fn reopen_dir_same_day_continues_same_file() {
    let tmp = TempDir::new("reopen-dir");
    let dir = tmp.path();
    {
        let mut log = AuditChainLog::open(dir).expect("open dir");
        log.log(
            AuditKind::ToolCall,
            "a",
            None,
            None,
            tool_call_payload("session.list", "1"),
        )
        .expect("log 1");
    }
    let mut log = AuditChainLog::open(dir).expect("reopen dir");
    log.log(
        AuditKind::ToolCall,
        "a",
        None,
        None,
        tool_call_payload("session.list", "2"),
    )
    .expect("log 2");

    let files = audit_segments(dir);
    assert_eq!(files.len(), 1, "同日重开不轮转: {files:?}");
    let report = verify_chain(dir).expect("verify dir");
    assert_eq!(report.verified, 2);
    assert_eq!(report.broken_at, None);
}

#[test]
fn verify_empty_sources_are_intact() {
    let tmp = TempDir::new("empty");
    let path = tmp.path().join("empty.jsonl");
    std::fs::write(&path, "").expect("write empty");
    let report = verify_chain(&path).expect("verify empty file");
    assert_eq!(report.verified, 0);
    assert_eq!(report.broken_at, None);
    assert_eq!(report.reason, None);

    let dir = tmp.path().join("emptydir");
    std::fs::create_dir(&dir).expect("create dir");
    let report = verify_chain(&dir).expect("verify empty dir");
    assert_eq!(report.verified, 0);
    assert_eq!(report.broken_at, None);

    assert!(
        verify_chain(tmp.path().join("nonexistent")).is_err(),
        "不存在路径 → IO 错误"
    );
}

// ---------------------------------------------------------------------------
// 轮转：按日（伪造历史日期段）+ 容量帽（1 字节帽确定性钉扎）
// ---------------------------------------------------------------------------

#[test]
fn rotation_daily_continues_chain_across_files() {
    let tmp = TempDir::new("rotate-daily");
    let dir = tmp.path();

    // 伪造历史日期段（2020-01-01 恒在过去）：无时钟注入的 hermetic 日期轮转。
    let old_path = dir.join("audit-2020-01-01-001.jsonl");
    let old_record = make_record(
        1,
        "2020-01-01T12:00:00Z",
        "agent-a",
        None,
        Some("p1"),
        AuditKind::ToolCall,
        tool_call_payload("session.list", "x"),
        &genesis_hash(),
    );
    std::fs::write(
        &old_path,
        serde_json::to_string(&old_record).expect("ser") + "\n",
    )
    .expect("write fabricated segment");
    let old_bytes_before = std::fs::read(&old_path).expect("read old");

    let mut log = AuditChainLog::open(dir).expect("open dir");
    log.log(
        AuditKind::Injection,
        "agent-a",
        None,
        Some("p1"),
        injection_payload("ls"),
    )
    .expect("log");

    let files = audit_segments(dir);
    assert_eq!(files.len(), 2, "日期变化必须轮转出新文件: {files:?}");
    assert_eq!(files[0], "audit-2020-01-01-001.jsonl");
    let new_name = &files[1];
    assert!(new_name.starts_with("audit-") && new_name.ends_with("-001.jsonl"));
    let date_part = &new_name["audit-".len()..new_name.len() - "-001.jsonl".len()];
    assert_eq!(
        date_part.len(),
        10,
        "audit-YYYY-MM-DD-NNN.jsonl: {new_name}"
    );
    assert!(date_part.chars().all(|c| c.is_ascii_digit() || c == '-'));
    assert_ne!(date_part, "2020-01-01", "新段日期 ≠ 历史段日期");

    // 历史段 append-only 不变。
    assert_eq!(
        std::fs::read(&old_path).expect("read old after"),
        old_bytes_before
    );

    // 新段：seq=2、prev_hash = 历史段头哈希（链跨文件延续）。
    let new_records = read_records(&dir.join(new_name));
    assert_eq!(new_records.len(), 1);
    assert_eq!(new_records[0]["seq"], json!(2));
    assert_eq!(new_records[0]["prev_hash"], json!(old_record.hash));

    let report = verify_chain(dir).expect("verify dir");
    assert_eq!(report.verified, 2);
    assert_eq!(report.broken_at, None);
}

#[test]
fn rotation_size_cap_rotates_and_keeps_chain() {
    let tmp = TempDir::new("rotate-size");
    let dir = tmp.path();
    // 1 字节帽：每条记录写入后必超限 → 确定性一条一文件（不依赖精确记录字节数）。
    let mut log = AuditChainLog::open_with_max_bytes(dir, 1).expect("open_with_max_bytes");
    for i in 0..3 {
        log.log(
            AuditKind::ToolCall,
            "a",
            None,
            None,
            tool_call_payload("session.list", &format!("i={i}")),
        )
        .expect("log");
    }

    let files = audit_segments(dir);
    assert_eq!(files.len(), 3, "容量帽必须轮转: {files:?}");
    let mut prev = genesis_hash();
    for f in &files {
        let recs = read_records(&dir.join(f));
        assert_eq!(recs.len(), 1, "一条一文件: {f}");
        assert_eq!(recs[0]["prev_hash"], json!(prev), "链跨文件延续: {f}");
        prev = recs[0]["hash"].as_str().expect("hash").to_owned();
    }
    let report = verify_chain(dir).expect("verify dir");
    assert_eq!(report.verified, 3);
    assert_eq!(report.broken_at, None);
}

// ---------------------------------------------------------------------------
// 验证器：legacy 前缀 / 篡改 / 截断 / seq 空洞 / legacy-after-v2 / 首条违规
// ---------------------------------------------------------------------------

#[test]
fn verify_legacy_prefix_then_v2() {
    let tmp = TempDir::new("legacy-prefix");
    let path = tmp.path().join("mixed.jsonl");
    let mut text = String::new();
    // v1 legacy 记录（无 seq 字段——audit.jsonl 历史格式）。
    text.push_str(
        r#"{"ts":"2025-01-01T00:00:00Z","agent":"legacy-agent","session":null,"pane":"p1","command":"ls","decision":null}"#,
    );
    text.push('\n');
    text.push_str(
        r#"{"ts":"2025-01-02T00:00:00Z","agent":"legacy-agent","session":null,"pane":"p1","command":"rm x","decision":"approve"}"#,
    );
    text.push('\n');
    // v2 段：seq 从 1 起、genesis prev_hash。
    let r1 = make_record(
        1,
        "2026-01-01T00:00:00Z",
        "agent-a",
        None,
        Some("p1"),
        AuditKind::Injection,
        injection_payload("ls"),
        &genesis_hash(),
    );
    text.push_str(&(serde_json::to_string(&r1).expect("ser1") + "\n"));
    let r2 = make_record(
        2,
        "2026-01-02T00:00:00Z",
        "agent-a",
        None,
        Some("p1"),
        AuditKind::Injection,
        injection_payload("pwd"),
        &r1.hash,
    );
    text.push_str(&(serde_json::to_string(&r2).expect("ser2") + "\n"));
    std::fs::write(&path, &text).expect("write");

    let report = verify_chain(&path).expect("verify");
    assert_eq!(report.legacy_records, 2);
    assert_eq!(report.verified, 2);
    assert_eq!(report.broken_at, None);
    assert_eq!(report.reason, None);
}

#[test]
fn verify_detects_tampered_payload() {
    let tmp = TempDir::new("tamper");
    let path = tmp.path().join("chain.jsonl");
    let mut log = AuditChainLog::open_file(&path).expect("open_file");
    for cmd in ["alpha", "bravo", "charlie"] {
        log.log(
            AuditKind::Injection,
            "a",
            None,
            None,
            injection_payload(cmd),
        )
        .expect("log");
    }
    // 篡改中间记录（不重算哈希）。
    let mut lines = read_lines(&path);
    let mut v: Value = serde_json::from_str(&lines[1]).expect("parse");
    v["payload"]["injection"]["command"] = json!("TAMPERED");
    lines[1] = serde_json::to_string(&v).expect("ser");
    std::fs::write(&path, lines.join("\n") + "\n").expect("write tampered");

    let report = verify_chain(&path).expect("verify");
    assert_eq!(report.broken_at, Some(2), "broken_at = 首条违规记录 seq");
    assert!(
        report.reason.as_deref().is_some_and(|r| r.contains("哈希")),
        "reason 指向哈希不符: {:?}",
        report.reason
    );
    assert_eq!(report.verified, 1, "verified 只计断点前完整记录");
}

/// Fix round Critical 1：**首条** v2 记录篡改（payload 改写，seq/prev_hash/
/// hash 字段保持原样）必须被检出。旧验证器首条只查 seq/prev_hash、跳过
/// 哈希重算——伪造的最旧记录可随"完整"链通过（后续记录 prev_hash 链接
/// 的正是未变的存储哈希）。
#[test]
fn verify_detects_tampered_first_record_payload() {
    let tmp = TempDir::new("tamper-first");
    let path = tmp.path().join("chain.jsonl");
    let mut log = AuditChainLog::open_file(&path).expect("open_file");
    for cmd in ["alpha", "bravo", "charlie"] {
        log.log(
            AuditKind::Injection,
            "a",
            None,
            None,
            injection_payload(cmd),
        )
        .expect("log");
    }
    // 篡改首条记录 payload（不重算哈希）。
    let mut lines = read_lines(&path);
    let mut v: Value = serde_json::from_str(&lines[0]).expect("parse");
    v["payload"]["injection"]["command"] = json!("TAMPERED");
    lines[0] = serde_json::to_string(&v).expect("ser");
    std::fs::write(&path, lines.join("\n") + "\n").expect("write tampered");

    let report = verify_chain(&path).expect("verify");
    assert_eq!(
        report.broken_at,
        Some(1),
        "首条篡改 → broken_at = 1: {report:?}"
    );
    assert!(
        report.reason.as_deref().is_some_and(|r| r.contains("哈希")),
        "reason 指向哈希不符: {:?}",
        report.reason
    );
    assert_eq!(report.verified, 0, "首条即违规点 → verified 0");
}

/// Fix round Minor 2：记录携带未知字段 = 数据夹带面（哈希重算只覆盖
/// 声明字段——未覆盖数据可随"完整"记录搭载）。`deny_unknown_fields` →
/// 解析拒绝 → 按畸形记录报告（broken_at = 该记录 seq）。
#[test]
fn verify_rejects_unknown_field_in_record() {
    let tmp = TempDir::new("unknown-field");
    let path = tmp.path().join("chain.jsonl");
    let mut log = AuditChainLog::open_file(&path).expect("open_file");
    for cmd in ["alpha", "bravo", "charlie"] {
        log.log(
            AuditKind::Injection,
            "a",
            None,
            None,
            injection_payload(cmd),
        )
        .expect("log");
    }
    // 第二条记录夹带未知字段（其余字段与存储 hash 不变）。
    let mut lines = read_lines(&path);
    let mut v: Value = serde_json::from_str(&lines[1]).expect("parse");
    v["smuggled"] = json!("payload riding inside an intact record");
    lines[1] = serde_json::to_string(&v).expect("ser");
    std::fs::write(&path, lines.join("\n") + "\n").expect("write");

    let report = verify_chain(&path).expect("verify");
    assert_eq!(
        report.broken_at,
        Some(2),
        "未知字段 → 记录按畸形拒绝: {report:?}"
    );
    assert!(report.reason.is_some(), "reason 应说明解析拒绝");
    assert_eq!(report.verified, 1, "verified 只计断点前完整记录");
}

/// Fix round Minor 2（尾行面）：尾行记录携带未知字段 → `open_file`
/// fail-closed Err（拒绝续链——与损坏尾行同一语义）。
#[test]
fn open_file_rejects_unknown_field_tail() {
    let tmp = TempDir::new("unknown-field-tail");
    let path = tmp.path().join("chain.jsonl");
    let mut log = AuditChainLog::open_file(&path).expect("open_file");
    log.log(
        AuditKind::Injection,
        "a",
        None,
        None,
        injection_payload("alpha"),
    )
    .expect("log");
    drop(log);

    let mut lines = read_lines(&path);
    let mut v: Value = serde_json::from_str(&lines[0]).expect("parse");
    v["smuggled"] = json!("x");
    lines[0] = serde_json::to_string(&v).expect("ser");
    std::fs::write(&path, lines.join("\n") + "\n").expect("write");

    let err = match AuditChainLog::open_file(&path) {
        Ok(_) => panic!("未知字段尾行 → 应 fail-closed 拒绝"),
        Err(e) => e,
    };
    assert_eq!(
        err.kind(),
        std::io::ErrorKind::InvalidData,
        "应为 InvalidData（损坏尾行语义）: {err:?}"
    );
}

#[test]
fn verify_torn_tail_reports_broken_at_next_seq() {
    let tmp = TempDir::new("torn");
    let path = tmp.path().join("chain.jsonl");
    let mut log = AuditChainLog::open_file(&path).expect("open_file");
    for i in 0..3 {
        log.log(
            AuditKind::ToolCall,
            "a",
            None,
            None,
            tool_call_payload("t", &format!("{i}")),
        )
        .expect("log");
    }
    // 撕裂尾：半截 JSON（模拟崩溃写入）。
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("open append");
    f.write_all(b"{\"seq\":4,\"ts\":\"2026-")
        .expect("write torn");
    f.flush().expect("flush");
    drop(f);

    let report = verify_chain(&path).expect("verify");
    assert_eq!(report.verified, 3);
    assert_eq!(
        report.broken_at,
        Some(4),
        "撕裂尾 → broken_at = 最后合法 seq + 1"
    );
    assert!(report.reason.is_some());
}

#[test]
fn verify_seq_gap_detected() {
    let tmp = TempDir::new("gap");
    let path = tmp.path().join("chain.jsonl");
    let r1 = make_record(
        1,
        "2026-01-01T00:00:00Z",
        "a",
        None,
        None,
        AuditKind::ToolCall,
        tool_call_payload("t", "1"),
        &genesis_hash(),
    );
    let r3 = make_record(
        3,
        "2026-01-02T00:00:00Z",
        "a",
        None,
        None,
        AuditKind::ToolCall,
        tool_call_payload("t", "3"),
        &r1.hash,
    );
    std::fs::write(
        &path,
        serde_json::to_string(&r1).expect("ser1")
            + "\n"
            + &serde_json::to_string(&r3).expect("ser3")
            + "\n",
    )
    .expect("write");

    let report = verify_chain(&path).expect("verify");
    assert_eq!(report.broken_at, Some(3));
    assert!(report.reason.as_deref().is_some_and(|r| r.contains("seq")));
}

#[test]
fn verify_legacy_after_v2_is_structural_violation() {
    let tmp = TempDir::new("legacy-after");
    let path = tmp.path().join("chain.jsonl");
    let r1 = make_record(
        1,
        "2026-01-01T00:00:00Z",
        "a",
        None,
        None,
        AuditKind::ToolCall,
        tool_call_payload("t", "1"),
        &genesis_hash(),
    );
    let mut text = serde_json::to_string(&r1).expect("ser") + "\n";
    text.push_str(
        r#"{"ts":"2026-01-02T00:00:00Z","agent":"legacy","session":null,"pane":"p","command":"ls","decision":null}"#,
    );
    text.push('\n');
    std::fs::write(&path, &text).expect("write");

    let report = verify_chain(&path).expect("verify");
    assert_eq!(report.broken_at, None, "legacy-after-v2 无 seq 可指认");
    assert!(report.reason.is_some(), "但仍是违规（reason 非空）");
    assert_eq!(report.verified, 1);
}

#[test]
fn verify_first_record_violations() {
    let tmp = TempDir::new("first-violation");
    // Case A：首条 prev_hash ≠ genesis。
    let path_a = tmp.path().join("a.jsonl");
    let fake_prev = "f".repeat(64);
    let ra = make_record(
        1,
        "2026-01-01T00:00:00Z",
        "a",
        None,
        None,
        AuditKind::ToolCall,
        tool_call_payload("t", "1"),
        &fake_prev,
    );
    std::fs::write(&path_a, serde_json::to_string(&ra).expect("ser") + "\n").expect("write a");
    let report = verify_chain(&path_a).expect("verify a");
    assert_eq!(report.broken_at, Some(1));
    assert!(
        report
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("prev_hash")),
        "{:?}",
        report.reason
    );

    // Case B：首条 seq ≠ 1。
    let path_b = tmp.path().join("b.jsonl");
    let rb = make_record(
        2,
        "2026-01-01T00:00:00Z",
        "a",
        None,
        None,
        AuditKind::ToolCall,
        tool_call_payload("t", "1"),
        &genesis_hash(),
    );
    std::fs::write(&path_b, serde_json::to_string(&rb).expect("ser") + "\n").expect("write b");
    let report = verify_chain(&path_b).expect("verify b");
    assert_eq!(report.broken_at, Some(2), "broken_at = 违规记录自身 seq");
    assert!(report.reason.as_deref().is_some_and(|r| r.contains("seq")));
}

// ---------------------------------------------------------------------------
// open fail-closed：损坏尾 → Err（不静默截断）
// ---------------------------------------------------------------------------

#[test]
fn open_fails_closed_on_corrupt_tail() {
    let tmp = TempDir::new("corrupt-open");
    // 文件模式：唯一一行即撕裂。
    let path = tmp.path().join("chain.jsonl");
    std::fs::write(&path, "{\"seq\":1,\"ts\":\"2026-").expect("write torn");
    assert!(
        AuditChainLog::open_file(&path).is_err(),
        "不可解析尾 → open_file 必须 fail-closed"
    );

    // 目录模式：最新段撕裂。
    let dir = tmp.path().join("d");
    std::fs::create_dir(&dir).expect("create dir");
    std::fs::write(
        dir.join("audit-2026-01-01-001.jsonl"),
        "{\"seq\":1,\"ts\":\"2026-",
    )
    .expect("write torn segment");
    assert!(
        AuditChainLog::open(&dir).is_err(),
        "目录模式同样 fail-closed"
    );
}

// ---------------------------------------------------------------------------
// tail：只读展示（取最后 n 条，时间序）
// ---------------------------------------------------------------------------

#[test]
fn tail_records_returns_last_n_chronological() {
    let tmp = TempDir::new("tail");
    let path = tmp.path().join("chain.jsonl");
    let mut log = AuditChainLog::open_file(&path).expect("open_file");
    for i in 0..5 {
        log.log(
            AuditKind::ToolCall,
            "a",
            None,
            None,
            tool_call_payload("t", &format!("{i}")),
        )
        .expect("log");
    }
    let last3 = tail_records(&path, 3).expect("tail 3");
    assert_eq!(last3.len(), 3);
    assert_eq!(last3[0].seq, 3);
    assert_eq!(last3[2].seq, 5);
    let all = tail_records(&path, 100).expect("tail all");
    assert_eq!(all.len(), 5);
    assert_eq!(all[0].seq, 1);
}

// ---------------------------------------------------------------------------
// 常量钉扎
// ---------------------------------------------------------------------------

#[test]
fn legacy_filename_constant() {
    assert_eq!(LEGACY_AUDIT_FILENAME, "audit.jsonl");
}

// ---------------------------------------------------------------------------
// T5/D15：budget_exceeded 注记的 additive 线兼容（R22）
// ---------------------------------------------------------------------------

#[test]
fn budget_exceeded_field_is_additive_wire_compatible() {
    // （一）None → 字段缺席：序列化 JSON 与旧版（无字段）**逐字节一致**
    // ——canonical_record_json 经 payload serde 序列化 → 旧记录哈希重算不变。
    let plain = ToolCallPayload {
        tool: "session.list".to_owned(),
        args: "pane=pane-1".to_owned(),
        budget_exceeded: None,
    };
    let plain_json = serde_json::to_string(&plain).expect("serialize");
    assert!(
        !plain_json.contains("budget_exceeded"),
        "None 注记不得携带字段（skip_serializing_if）：{plain_json}"
    );
    // 旧版线形态精确等价（字段序 = 结构声明序：tool, args）。
    assert_eq!(
        plain_json,
        r#"{"tool":"session.list","args":"pane=pane-1"}"#
    );

    // （二）Some(true) → 注记在场。
    let annotated = ToolCallPayload {
        tool: "context.assemble".to_owned(),
        args: "layer=Static".to_owned(),
        budget_exceeded: Some(true),
    };
    let annotated_json = serde_json::to_string(&annotated).expect("serialize");
    assert!(
        annotated_json.contains(r#""budget_exceeded":true"#),
        "Some(true) 注记应在场：{annotated_json}"
    );

    // （三）旧记录（无字段）→ serde(default) 容错解析为 None。
    let legacy_line = r#"{"tool":"index.files","args":"glob=*.rs"}"#;
    let parsed: ToolCallPayload = serde_json::from_str(legacy_line).expect("parse legacy");
    assert_eq!(parsed.budget_exceeded, None, "旧记录无字段 → None");
    assert_eq!(parsed.tool, "index.files");

    // （四）deny_unknown_fields 维持：注记字段名拼错 → 拒绝（防伪造通道）。
    let bogus = r#"{"tool":"t","args":"a","budgetExceeded":true}"#;
    assert!(
        serde_json::from_str::<ToolCallPayload>(bogus).is_err(),
        "未知字段应被 deny_unknown_fields 拒绝"
    );
}
