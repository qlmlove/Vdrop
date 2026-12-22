//! 把 assets/vdrop.ico 作为资源编进 exe，任务栏、托盘、资源管理器里显示的都是它。
//!
//! 不引第三方 crate：直接找 Windows SDK 里的 rc.exe 编出 .res，再交给链接器。

use std::path::{Path, PathBuf};
use std::process::Command;

fn find_rc() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("RC_EXE") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(path) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path) {
            let c = dir.join("rc.exe");
            if c.is_file() {
                return Some(c);
            }
        }
    }
    let base = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(base) {
        for e in rd.flatten() {
            let dir = e.path();
            for sub in ["x64", "x86"] {
                let c = dir.join(sub).join("rc.exe");
                if c.is_file() {
                    cands.push(c);
                }
            }
        }
    }
    cands.sort();
    cands.pop()
}

fn main() {
    println!("cargo:rerun-if-changed=assets/vdrop.rc");
    println!("cargo:rerun-if-changed=assets/vdrop.ico");
    println!("cargo:rerun-if-changed=changelog.md");
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");

    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    // 版本号只在 Cargo.toml 里写一次：这里拿它生成 rc 的版本段，
    // 资源文件里的 FILEVERSION / ProductVersion 不再需要手改
    let cur = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    // changelog 最新一条要跟版本对上，漏写会在这里提醒
    if let Ok(cl) = std::fs::read_to_string(manifest.join("changelog.md")) {
        if let Some(top) = cl
            .lines()
            .find(|l| l.starts_with("## 2026.") || l.starts_with("## 2027."))
        {
            // 标题是 `## 2026.12.98 — 2026-12-19` 这种，先剥掉所有 #，再取破折号前面那段
            let top = top.trim_start_matches('#').trim();
            let top = top.split('—').next().unwrap_or(top).trim();
            if !cur.is_empty() && !top.starts_with(&cur) {
                println!(
                    "cargo:warning=版本号不一致：Cargo.toml 是 {cur}，changelog 最新一条是 {top}。changelog 要补上这一版"
                );
            }
        }
    }

    let assets = manifest.join("assets");

    let Ok(rc_text) = std::fs::read_to_string(assets.join("vdrop.rc")) else {
        println!("cargo:warning=读不到 assets/vdrop.rc，exe 不带图标和版本资源");
        return;
    };
    // "2026.12.98" → 2026,12,98,0（Windows 的版本资源固定四段）
    let mut parts: Vec<u32> = cur.split('.').filter_map(|s| s.parse().ok()).collect();
    while parts.len() < 4 {
        parts.push(0);
    }
    let nums = format!("{},{},{},{}", parts[0], parts[1], parts[2], parts[3]);
    let gen: Vec<String> = rc_text
        .lines()
        .map(|l| {
            let t = l.trim_start();
            if t.starts_with("FILEVERSION ") {
                format!("FILEVERSION {nums}")
            } else if t.starts_with("PRODUCTVERSION ") {
                format!("PRODUCTVERSION {nums}")
            } else if t.contains("\"FileVersion\"") {
                format!("    VALUE \"FileVersion\", \"{cur}\"")
            } else if t.contains("\"ProductVersion\"") {
                format!("    VALUE \"ProductVersion\", \"{cur}\"")
            } else {
                l.to_string()
            }
        })
        .collect();
    let gen_path = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("vdrop.rc");
    if let Err(e) = std::fs::write(&gen_path, gen.join("\r\n")) {
        println!("cargo:warning=写临时 rc 失败：{e}");
        return;
    }

    let Some(rc) = find_rc() else {
        println!("cargo:warning=没找到 rc.exe，编译出的 exe 不带图标资源");
        return;
    };
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("vdrop.res");

    let res = Command::new(&rc)
        .current_dir(&assets)
        .arg("/nologo")
        .arg("/c65001")
        .arg(format!("/fo{}", out.display()))
        .arg(&gen_path)
        .output();

    match res {
        Ok(o) if o.status.success() => println!("cargo:rustc-link-arg={}", out.display()),
        Ok(o) => println!(
            "cargo:warning=图标资源编译失败：{}",
            String::from_utf8_lossy(&o.stderr).trim()
        ),
        Err(e) => println!("cargo:warning=调用 rc.exe 失败：{e}"),
    }
}
