//! 通知接力的出口：走 Windows 通知平台，而不是自己画窗。
//!
//! 只有走系统 Toast，「设置 → 通知」里才会有 vdrop 这一项，
//! 横幅开关、勿扰、通知中心这些才会真的管到它。

use windows::core::HSTRING;
use windows::Data::Xml::Dom::XmlDocument;
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};

/// 应用标识。注册表里登记的键名、发通知用的 id 都必须是它
const AUMID: &str = "Vdrop";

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
        let path = wide(&format!("Software\\Classes\\AppUserModelId\\{AUMID}"));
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

    let id = wide(AUMID);
    unsafe {
        windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(id.as_ptr());
    }
}

/// 系统当前允许我们发通知吗（0 = 允许）。用户在系统设置里关掉就返回 false
pub fn enabled() -> bool {
    unsafe {
        let Ok(n) = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(AUMID))
        else {
            return false;
        };
        n.Setting().map(|s| s.0 == 0).unwrap_or(false)
    }
}

/// 发一条系统通知：标题一行、内容一行。点它不做跳转（手机上也没有对应应用可去）
///
/// 这里只放两行文字，不放 `appLogoOverride` —— 那个位置的图会跑到通知标题左边，
/// 而应用图标（应用名左边那个）由 AUMID 的 IconUri 决定，见 `ensure_aumid`
pub fn toast(title: &str, body: &str) -> bool {
    let xml = format!(
        "<toast><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual></toast>",
        esc(title),
        esc(body)
    );
    unsafe {
        let Ok(doc) = XmlDocument::new() else { return false };
        if doc.LoadXml(&HSTRING::from(xml)).is_err() {
            return false;
        }
        let Ok(t) = ToastNotification::CreateToastNotification(&doc) else { return false };
        let Ok(n) = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(AUMID))
        else {
            return false;
        };
        n.Show(&t).is_ok()
    }
}
