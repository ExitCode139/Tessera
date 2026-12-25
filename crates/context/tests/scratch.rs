//! scratch 归档/恢复测试（T5 Step 1 RED → Step 2 GREEN）。
//!
//! 钉扎内容（brief Step 1 + 验收"持久经 archive/restore"）：
//! - `archive_session` → 可读 markdown（context.md）+ sidecar jsonl
//!   （context.jsonl）+ [`ArchiveRef`]（path/sha256/block_count/event_count）；
//! - `restore_archive` **无损往返**：blocks + joints 与原输入逐字段相等
//!   （diff 验证——byte-equivalent 经 PartialEq）；
//! - 完整性：篡改 sidecar → sha256 校验拒绝（诚实 Err，不伪造恢复）；
//! - 畸形 sidecar（非 JSON 行 / 未知 kind）→ 诚实 Err；
//! - 空输入 → 合法归档（0 块 0 事件）+ 恢复空集。

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::UNIX_EPOCH;

use context::CommandBlock;
use context::index::RepoState;
use context::joint::{JointEvent, compose};
use context::scratch::{ArchiveRef, archive_session, restore_archive};

fn unique_nonce() -> String {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64 % 100_000_000)
        .unwrap_or(0);
    format!("{}-{}-{}", std::process::id(), nanos, n)
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tessera-t5s-{tag}-{}", unique_nonce()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn sample_blocks() -> Vec<CommandBlock> {
    vec![
        CommandBlock {
            pane: "pane-1".to_owned(),
            command: "cargo build".to_owned(),
            cwd: Some("/repo".to_owned()),
            exit_code: Some(0),
            output: "   Compiling tessera v0.1.0\n    Finished\n".to_owned(),
            duration_ms: Some(4200),
            timestamp: Some("2026-12-25T08:00:00Z".to_owned()),
            structured: true,
        },
        CommandBlock {
            pane: "pane-1".to_owned(),
            command: "cargo test assemble_helper".to_owned(),
            cwd: Some("/repo".to_owned()),
            exit_code: Some(101),
            output: "error: test failed\n".to_owned(),
            duration_ms: Some(1200),
            timestamp: Some("2026-12-25T08:01:00Z".to_owned()),
            structured: true,
        },
        // 退化块（structured=false——诚实形态也须无损）。
        CommandBlock {
            pane: "pane-2".to_owned(),
            command: "top".to_owned(),
            cwd: None,
            exit_code: None,
            output: "PID USER ...".to_owned(),
            duration_ms: None,
            timestamp: None,
            structured: false,
        },
    ]
}

fn sample_joints(blocks: &[CommandBlock]) -> Vec<JointEvent> {
    // repo_state_at 对非 git 目录诚实降级（空 branch/head）——归档语义不依赖 git。
    let repo = RepoState {
        branch: "main".to_owned(),
        head: "abc123".to_owned(),
        dirty: vec![PathBuf::from("/repo/src/lib.rs")],
    };
    blocks
        .iter()
        .filter(|b| b.exit_code == Some(101))
        .map(|b| {
            let mut evt = compose(b, &repo);
            evt.dirty_under_cwd = vec![PathBuf::from("/repo/src/lib.rs")];
            evt
        })
        .collect()
}

#[test]
fn archive_roundtrip_is_lossless() {
    let dir = temp_dir("roundtrip");
    let blocks = sample_blocks();
    let joints = sample_joints(&blocks);

    let r#ref = archive_session(&blocks, &joints, &dir.join("archive-1")).expect("archive");
    // ArchiveRef 元数据。
    assert_eq!(r#ref.block_count, 3);
    assert_eq!(r#ref.event_count, 1);
    assert_eq!(r#ref.sha256.len(), 64, "sha256 hex（小写 64 位）");
    assert!(r#ref.path.is_file(), "sidecar 路径必须是真实文件");

    // 双文件约定：markdown（可读）+ jsonl（恢复保真）。
    let base = r#ref.path.parent().expect("archive dir");
    assert!(base.join("context.md").is_file(), "context.md 必须存在");
    assert!(
        base.join("context.jsonl").is_file(),
        "context.jsonl 必须存在"
    );

    // markdown 可读性：命令 + 退出码呈现。
    let md = std::fs::read_to_string(base.join("context.md")).expect("read md");
    assert!(md.contains("cargo build"), "markdown 含命令：{md}");
    assert!(md.contains("101"), "markdown 含退出码：{md}");

    // **无损往返 diff 验证**：blocks + joints 逐字段相等。
    let restored = restore_archive(&r#ref).expect("restore");
    assert_eq!(restored.blocks, blocks, "blocks 必须无损（diff 验证）");
    assert_eq!(restored.joints, joints, "joints 必须无损（diff 验证）");
    assert_eq!(restored.blocks.len(), r#ref.block_count as usize);
    assert_eq!(restored.joints.len(), r#ref.event_count as usize);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn restore_rejects_tampered_sidecar() {
    let dir = temp_dir("tamper");
    let blocks = sample_blocks();
    let joints = sample_joints(&blocks);
    let r#ref = archive_session(&blocks, &joints, &dir.join("a")).expect("archive");

    // 篡改 sidecar：首个 '1' 翻转为 '9'（无 '1' 则破坏 JSON 结构）。
    let bytes = std::fs::read(&r#ref.path).expect("read sidecar");
    let mut tampered = bytes.clone();
    match tampered.iter().position(|b| *b == b'1') {
        Some(p) => tampered[p] = b'9',
        None => tampered[0] = b'x',
    }
    std::fs::write(&r#ref.path, &tampered).expect("write tampered");

    let err = restore_archive(&r#ref).expect_err("篡改 sidecar 必须被 sha256 校验拒绝");
    assert!(
        err.to_string().contains("sha256") || err.to_string().contains("integrity"),
        "错误必须说明完整性问题：{err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn restore_rejects_malformed_sidecar() {
    let dir = temp_dir("malformed");
    // 手写畸形 sidecar：合法 sha 但内容非归档 JSONL。
    let path = dir.join("context.jsonl");
    std::fs::write(&path, b"not json at all\n").expect("write malformed");
    let digest = {
        use sha2::{Digest, Sha256};
        let d = Sha256::digest(b"not json at all\n");
        d.iter().map(|b| format!("{b:02x}")).collect::<String>()
    };
    let r#ref = ArchiveRef {
        path: path.clone(),
        sha256: digest,
        block_count: 0,
        event_count: 0,
    };
    let err = restore_archive(&r#ref).expect_err("畸形 sidecar 必须诚实报错");
    assert!(!err.to_string().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn archive_empty_session_is_valid() {
    let dir = temp_dir("empty");
    let r#ref = archive_session(&[], &[], &dir.join("e")).expect("empty archive");
    assert_eq!(r#ref.block_count, 0);
    assert_eq!(r#ref.event_count, 0);
    let restored = restore_archive(&r#ref).expect("restore empty");
    assert!(restored.blocks.is_empty());
    assert!(restored.joints.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn archive_restore_preserves_unicode_and_control_chars() {
    let dir = temp_dir("unicode");
    let blocks = vec![CommandBlock {
        pane: "pane-é".to_owned(),
        command: "echo 你好\tworld".to_owned(),
        cwd: Some("/répo".to_owned()),
        exit_code: Some(0),
        output: "你好\nworld\u{1b}[0m".to_owned(), // 含 ESC 控制字符。
        duration_ms: Some(1),
        timestamp: Some("2026-12-25T08:00:00Z".to_owned()),
        structured: true,
    }];
    let joints = sample_joints(&blocks);
    let r#ref = archive_session(&blocks, &joints, &dir.join("u")).expect("archive");
    let restored = restore_archive(&r#ref).expect("restore");
    assert_eq!(restored.blocks, blocks, "Unicode/控制字符无损");
    let _ = std::fs::remove_dir_all(&dir);
}
