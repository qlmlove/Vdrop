//! 通知接力的出口：走 Windows 通知平台，而不是自己画窗。
//!
//! 只有走系统 Toast，「设置 → 通知」里才会有 vdrop 这一项，
//! 横幅开关、勿扰、通知中心这些才会真的管到它。

use windows::core::HSTRING;
use windows::Data::Xml::Dom::XmlDocument;
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};

/// 应用标识。注册表里登记的键名、发通知用的 id 都必须是它
const AUMID: &str = "Vdrop";

/// 调试期可换一个标识，绕开系统对同一应用的通知节流
fn aumid() -> String {
    std::env::var("VDROP_AUMID").unwrap_or_else(|_| AUMID.to_string())
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// 登记一次应用标识（HKCU，不需要管理员）。
/// 顺带把当前进程也认领到这个标识上，通知才会挂到本程序名下
pub fn ensure_aumid() {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY_CURRENT_USER, KEY_WRITE,
        REG_OPTION_NON_VOLATILE, REG_SZ,
    };

    // 应用图标必须是一个 .ico 文件：IconUri 指向 exe 时系统取不到，通知左边就空着。
    // 官方 pcsuite 也是这么干的（IconUri = …\pcsuite\logo.ico）。所以先把 ico 落到程序目录。
    let icon = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|d| d.join("vdrop.ico")));
    if let Some(p) = &icon {
        let want: &[u8] = include_bytes!("../assets/vdrop.ico");
        let stale = match std::fs::metadata(p) {
            Ok(m) => m.len() as usize != want.len(),
            Err(_) => true,
        };
        if stale {
            let _ = std::fs::write(p, want);
        }
    }

    unsafe {
        let path = wide(&format!("Software\\Classes\\AppUserModelId\\{}", aumid()));
        let mut key = std::ptr::null_mut();
        let rc = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            path.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            std::ptr::null(),
            &mut key,
            std::ptr::null_mut(),
        );
        if rc != 0 {
            return;
        }
        let set = |name: &str, val: &str| {
            let n = wide(name);
            let v = wide(val);
            RegSetValueExW(
                key,
                n.as_ptr(),
                0,
                REG_SZ,
                v.as_ptr() as *const u8,
                (v.len() * 2) as u32,
            );
        };
        set("DisplayName", "vdrop");
        if let Some(p) = &icon {
            set("IconUri", &p.display().to_string());
        }
        RegCloseKey(key);
    }

    let id = wide(&aumid());
    unsafe {
        windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(id.as_ptr());
    }
}

/// 系统当前允许我们发通知吗（0 = 允许）。用户在系统设置里关掉就返回 false
pub fn enabled() -> bool {
    unsafe {
        let Ok(n) = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(aumid().as_str()))
        else {
            return false;
        };
        n.Setting().map(|s| s.0 == 0).unwrap_or(false)
    }
}

/// 本地路径转成通知 XML 能吃的 src。
///
/// 最朴素那版：`file:///` + 正斜杠，路径里的非 ASCII（中文目录）、空格做
/// percent-encode——不编码时系统拿到的是乱码路径，读不到图。
fn file_uri(p: &str) -> String {
    if p.starts_with("http://") || p.starts_with("https://") {
        return p.to_string();
    }
    let mut out = String::from("file:///");
    for b in p.replace('\\', "/").as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' | b':' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 发一条系统通知：标题一行、内容一行。点它不做跳转（手机上也没有对应应用可去）
///
/// `icon` 给了就在标题左边放这张图（`appLogoOverride`，圆形裁切）——手机通知左边
/// 显示什么这里就显示什么，群是群头像、单聊是对方头像。没给就用 AUMID 的 IconUri
/// 那个应用图标，见 `ensure_aumid`
pub fn toast_icon(title: &str, body: &str, icon: &str) -> bool {
    let img = if icon.trim().is_empty() {
        crate::engine::log("[toast] 这条不带图");
        String::new()
    } else {
        let src = file_uri(icon.trim());
        crate::engine::log(&format!("[toast] 图地址 {src}"));
        format!(
            "<image placement=\"appLogoOverride\" hint-crop=\"circle\" src=\"{}\"/>",
            esc(&src)
        )
    };
    let xml = format!(
        "<toast><visual><binding template=\"ToastGeneric\">{img}<text>{}</text><text>{}</text></binding></visual></toast>",
        esc(title),
        esc(body)
    );
    unsafe {
        let Ok(doc) = XmlDocument::new() else { return false };
        if doc.LoadXml(&HSTRING::from(xml)).is_err() {
            return false;
        }
        let Ok(t) = ToastNotification::CreateToastNotification(&doc) else { return false };
        let Ok(n) = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(aumid().as_str()))
        else {
            return false;
        };
        n.Show(&t).is_ok()
    }
}

/// 不带自定义图标的那一条（链接 / 验证码这些也用不到图）
pub fn toast(title: &str, body: &str) -> bool {
    toast_icon(title, body, "")
}
