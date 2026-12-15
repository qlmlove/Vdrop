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

    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let assets = manifest.join("assets");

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
        .arg("vdrop.rc")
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
