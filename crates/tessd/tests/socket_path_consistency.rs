//! `default_socket_path` / `default_audit_dir` 同步核验（T9 Step 0；
//! T8 报告 §7.1/§8#2 交接、brief 行 66；Task 1 扩展审计目录镜像）。
//!
//! `tess::default_socket_path` / `tess::default_audit_dir` **镜像**
//! `tessd::config` 同名默认（两 crate 各一份；tess → tessd 为分层倒置，
//! 刻意不依赖）。改一处必须改另一处，否则 CLI 默认连错端点 / 验证错目录。
//! 本测试以**运行时断言**钉扎两者逐字一致（同一进程环境求值——消除
//! "读代码看着一样"的盲区）。
//!
//! Phase 1 收敛候选：默认路径移入共享 crate（protocol 或 config）消除镜像
//! ——本测试届时随收敛删除（或改为共享实现的单源断言）。
//!
//! dev-dependency：`tess`（仅测试目标；无运行时耦合——依赖方向 tessd ← tess
//! 不构成环：tess 只依赖 protocol）。

use tessd::config::{AuditSink, Config};

#[test]
fn tess_and_tessd_default_socket_paths_agree() {
    let tess_path = tess::default_socket_path();
    let tessd_path = Config::default_paths().socket_path;
    assert_eq!(
        tess_path,
        tessd_path,
        "tess::default_socket_path 与 tessd::config::default_socket_path 必须逐字一致 \
         （T8 §7.1 同步义务；Phase 1 收敛候选：共享 crate）。\n\
         tess: {}\n\
         tessd: {}",
        tess_path.display(),
        tessd_path.display()
    );
}

#[test]
fn tess_and_tessd_default_audit_dirs_agree() {
    let tess_dir = tess::default_audit_dir();
    let tessd_dir = match Config::default_paths().audit {
        AuditSink::Dir(dir) => dir,
        AuditSink::File(path) => {
            panic!(
                "默认 sink 必须为 Dir（生产轮转模式），实际 File: {}",
                path.display()
            )
        }
    };
    assert_eq!(
        tess_dir,
        tessd_dir,
        "tess::default_audit_dir 与 tessd::config::default_audit_dir 必须逐字一致 \
         （Task 1 同步义务——CLI 验证默认目录 = daemon 写入目录）。\n\
         tess: {}\n\
         tessd: {}",
        tess_dir.display(),
        tessd_dir.display()
    );
}
