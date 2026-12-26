// build.rs — libghostty-vt 1.1.0 provisioning：Windows 链接官方 prebuilt DLL；
// unix 为 no-op（FFI 自 T2 起在源码 cfg-gate；Linux prebuilt 链接属后续增量，设计 §12.3）。
//
// Port 自 experiments/narrow-spike-render/build.rs（S1 probe 链接模式）+ fetch/SHA256 校验。
// zip（ghostty-vt-1.1.0-x86_64-windows-gnu.zip）解包结构：
//   bin/ghostty-vt.dll (+ .pdb)
//   lib/ghostty-vt.lib（import lib）
//   include/ghostty/... headers
//
// Prebuilt 根目录解析优先级：
//   ① env `GHOSTTY_VT_WIN` —— 显式覆盖（须含 bin/ghostty-vt.dll + lib/ghostty-vt.lib）
//   ② 缓存 `target/ghostty-vt-cache/ghostty-vt-1.1.0-x86_64-windows-gnu/`（经 /target/ repo-ignored）
//   ③ fetch：系统工具下载官方 zip（不引入新 crate 依赖），**先校验 SHA256 再解包**入缓存。
//
// 风险标注（计划 T1 Step 2）：build-time 网络 fetch 可能因网络/代理失败；env/预置缓存
// 是可靠路径。fetch 失败时诚实报错并给出 URL + SHA256，指引用户预下载后重跑。
//
// silent-exec=0：所有失败路径 panic 携带可操作信息；无 `let _ =` 吞错。

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// 官方 prebuilt 钉扎（S1 README）：精确 URL + zip SHA256。
const ZIP_URL: &str =
    "https://release.files.ghostty.org/libghostty-vt/1.1.0/ghostty-vt-1.1.0-x86_64-windows-gnu.zip";
const ZIP_SHA256: &str = "60682358c929102311e06f73581359bbf2f14deeb6aa146ceb56d013755a2d7c";
/// zip 解包出的目录名（缓存子目录同名）。
const PREBUILT_DIR: &str = "ghostty-vt-1.1.0-x86_64-windows-gnu";

fn main() {
    println!("cargo:rerun-if-env-changed=GHOSTTY_VT_WIN");
    println!("cargo:rerun-if-changed=build.rs");

    // 平台门：cargo 必设 CARGO_CFG_TARGET_OS（交叉编译时也正确）；缺失则退回 host 判定。
    // 非 Windows target：不链接、不 provisioning（unix 首增量仅编译；FFI 源码 cfg-gate 见 T2）。
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_windows = if target_os.is_empty() {
        cfg!(windows)
    } else {
        target_os == "windows"
    };
    if !target_windows {
        return;
    }

    let target_root = target_root();
    let cache_root = target_root.join("ghostty-vt-cache");
    let cache_dir = cache_root.join(PREBUILT_DIR);

    // ① 显式覆盖 → ② 缓存命中 → ③ fetch 入缓存。
    let root = match env::var_os("GHOSTTY_VT_WIN") {
        Some(dir) => {
            let dir = PathBuf::from(dir);
            require_layout(&dir, &format!("GHOSTTY_VT_WIN={}", dir.display()));
            dir
        }
        None if has_layout(&cache_dir) => cache_dir,
        None => {
            fetch_into_cache(&cache_root, &cache_dir);
            require_layout(&cache_dir, "缓存目录（fetch 后）");
            cache_dir
        }
    };

    // 链接 import lib（MSVC rustc + windows-gnu import lib：narrow spike 已证可行）。
    println!(
        "cargo:rustc-link-search=native={}",
        root.join("lib").display()
    );
    println!("cargo:rustc-link-lib=dylib=ghostty-vt");

    // 把 ghostty-vt.dll (+ .pdb) 拷到 target/<profile>/（exe 旁），运行期免 PATH 手术
    // （Windows DLL 搜索：exe 目录优先）。
    let profile = env::var("PROFILE").unwrap_or_else(|_| "debug".to_string());
    let dest_dir = target_root.join(profile);
    fs::create_dir_all(&dest_dir)
        .unwrap_or_else(|e| panic!("创建 {} 失败: {e}", dest_dir.display()));
    for name in ["ghostty-vt.dll", "ghostty-vt.pdb"] {
        let src = root.join("bin").join(name);
        if src.exists() {
            fs::copy(&src, dest_dir.join(name)).unwrap_or_else(|e| {
                panic!(
                    "拷贝 {} -> {} 失败: {e}",
                    src.display(),
                    dest_dir.display()
                )
            });
        }
    }
}

/// workspace target 目录：绝对 `CARGO_TARGET_DIR` 优先；否则标准 workspace 布局
/// `<repo>/target`（本 crate 位于 `<repo>/crates/render`）。
/// 注意：build script 的 CWD = 包根（非 workspace 根，2026-12-26 实测），spike 的
/// 相对 `"target"` 回退不可照搬；相对 CARGO_TARGET_DIR 无法在 script 内可靠还原
/// （cargo 按调用目录解析），此场景回退 workspace 布局。
fn target_root() -> PathBuf {
    if let Ok(t) = env::var("CARGO_TARGET_DIR") {
        let p = PathBuf::from(&t);
        if p.is_absolute() {
            return p;
        }
    }
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo_root = crate_dir
        .parent()
        .and_then(|p| p.parent())
        .unwrap_or_else(|| panic!("无法定位 workspace 根（{crate_dir:?} 之上两级不存在）"));
    repo_root.join("target")
}

/// prebuilt 根必须含所链接/拷贝的 DLL + import lib。
fn has_layout(root: &Path) -> bool {
    root.join("bin").join("ghostty-vt.dll").is_file()
        && root.join("lib").join("ghostty-vt.lib").is_file()
}

fn require_layout(root: &Path, source: &str) {
    if !has_layout(root) {
        panic!(
            "{source} 不是有效的 libghostty-vt prebuilt 根：{} 下缺 bin/ghostty-vt.dll 或 lib/ghostty-vt.lib",
            root.display()
        );
    }
}

/// PowerShell 单引号字符串转义（T1 M3，fix-wave）：路径内 `'` → `''`
/// （PowerShell 单引号串的唯一转义规则）——缓存路径含撇号时脚本不被截断。
/// **仅用于 PowerShell 插值**；curl/tar/unzip 参数与 panic 消息用原始路径。
fn ps_escape(s: &str) -> String {
    s.replace('\'', "''")
}

/// 下载官方 zip → 校验 SHA256（解包前——绝不解包未校验的压缩包）→ 解包入 cache_root。
/// 工具按 **host** OS 选择（build.rs 在 host 上运行）：Windows 用 powershell/certutil，
/// unix 用 curl/tar(或 unzip)/sha256sum；全部系统工具，无新 crate 依赖（计划 T1）。
fn fetch_into_cache(cache_root: &Path, cache_dir: &Path) {
    fs::create_dir_all(cache_root)
        .unwrap_or_else(|e| panic!("创建 {} 失败: {e}", cache_root.display()));
    let zip = cache_root.join(format!("{PREBUILT_DIR}.zip"));
    let zip_s = zip.to_string_lossy();
    let cache_s = cache_root.to_string_lossy();
    let cache_dir_s = cache_dir.to_string_lossy();
    // M3：PowerShell 单引号串插值专用转义副本（原始 zip_s/cache_s 供非 PS 路径）。
    let zip_ps = ps_escape(&zip_s);
    let cache_ps = ps_escape(&cache_s);

    // 1. 下载（覆盖上次失败运行的残留 zip）。ZIP_URL 为钉扎常量（无引号）。
    let download = if cfg!(windows) {
        // $ProgressPreference 只关进度 UI；错误仍使命令非零退出。
        run_powershell(&format!(
            "$ProgressPreference='SilentlyContinue'; Invoke-WebRequest -Uri '{url}' -OutFile '{zip}'",
            url = ZIP_URL,
            zip = zip_ps,
        ))
    } else {
        run_tool("curl", &["-L", "-o", &zip_s, ZIP_URL])
    };
    if !download.status.success() {
        panic!(
            "下载 {ZIP_URL} 失败（{}）: {}\n\
             离线路径：手动下载该 zip（SHA256 {ZIP_SHA256}）并解包到 {cache_dir_s}，\n\
             或设 GHOSTTY_VT_WIN 指向已解包的 prebuilt 目录。",
            download.status,
            String::from_utf8_lossy(&download.stderr).trim(),
        );
    }

    // 2. 校验 SHA256（钉扎值），不符即 panic，绝不静默。
    let actual = sha256_hex(&zip);
    if actual != ZIP_SHA256 {
        panic!(
            "SHA256 不符（{zip_s}）：期望 {ZIP_SHA256}，实际 {actual}。\n\
             请删除该 zip 后重跑，或手动核对 {ZIP_URL}。"
        );
    }

    // 3. 解包到 cache_root（生成 cache_root/PREBUILT_DIR/...）。
    if cfg!(windows) {
        let out = run_powershell(&format!(
            "Expand-Archive -LiteralPath '{zip}' -DestinationPath '{root}' -Force",
            zip = zip_ps,
            root = cache_ps,
        ));
        ensure_success("powershell Expand-Archive", &out);
    } else {
        // GNU tar 读不了 zip；bsdtar（macOS）可以。先 tar，失败退 unzip，均败诚实报错。
        let tar = run_tool("tar", &["-xf", &zip_s, "-C", &cache_s]);
        if !tar.status.success() {
            let unzip = run_tool("unzip", &["-oq", &zip_s, "-d", &cache_s]);
            ensure_success("unzip", &unzip);
        }
    }

    println!(
        "cargo:warning=已下载并校验 libghostty-vt 1.1.0 prebuilt（SHA256 {ZIP_SHA256}），缓存于 {cache_s}"
    );
}

fn run_powershell(script: &str) -> Output {
    run_tool(
        "powershell",
        &["-NoProfile", "-NonInteractive", "-Command", script],
    )
}

fn run_tool(program: &str, args: &[&str]) -> Output {
    Command::new(program)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("启动 {program} 失败: {e}"))
}

fn ensure_success(program: &str, out: &Output) {
    if !out.status.success() {
        panic!(
            "{program} 失败（{}）: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim(),
        );
    }
}

/// zip 的 SHA256（小写 hex）。certutil 输出 `SHA256 <file>:\n<hash>\nCertUtil: ...`，
/// sha256sum 输出 `<hash>  <file>`——两者都含独立的 64 位 hex token，取第一个。
fn sha256_hex(zip: &Path) -> String {
    let zip_s = zip.to_string_lossy();
    let (program, args): (&str, Vec<&str>) = if cfg!(windows) {
        ("certutil", vec!["-hashfile", &zip_s, "SHA256"])
    } else {
        ("sha256sum", vec![&zip_s])
    };
    let out = run_tool(program, &args);
    ensure_success(program, &out);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    stdout
        .split_whitespace()
        .find(|t| t.len() == 64 && t.chars().all(|c| c.is_ascii_hexdigit()))
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| panic!("无法从 {program} 输出解析 SHA256: {stdout}"))
}
