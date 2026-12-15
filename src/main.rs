#![windows_subsystem = "windows"]

mod engine;
mod tar;

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::Com::*;
use windows_sys::Win32::System::DataExchange::COPYDATASTRUCT;
use windows_sys::Win32::System::LibraryLoader::*;
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::UI::Controls::Dialogs::*;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const WM_TRAY: u32 = WM_APP + 1;
const WM_DONE: u32 = WM_APP + 2;
const WM_DIRS: u32 = WM_APP + 10;

// 逻辑尺寸（96 DPI 下的像素），实际按系统 DPI 等比放大
const CW: i32 = 560;
const CH: i32 = 430;

const C_BG: u32 = 0x00201f1d;
const C_PANEL: u32 = 0x002a2927;
const C_TEXT: u32 = 0x00eae6e1;
const C_DIM: u32 = 0x009a948d;
const C_OK: u32 = 0x0078d16a;
const C_WARN: u32 = 0x005a9ef0;

struct App {
    sh: Arc<engine::Shared>,
    hwnd: HWND,
    dpi: u32,
    font_big: HFONT,
    font_mid: HFONT,
    font_small: HFONT,
    btn_pair: RECT,
    btn_send: RECT,
    btn_open: RECT,
    /// “更改”小按钮，仅连接后可见
    dir_btn: RECT,
    tip: Mutex<String>,
    /// (文字, 是否成功) —— 发送结果就地显示，不再弹窗
    toast: Mutex<(String, bool)>,
    recv_dir: PathBuf,
    /// 鼠标是否停在右上角状态文字上（悬浮气泡开关）
    hover: Mutex<bool>,
    /// 绘制时记下的“更改”按钮位置 (行号, 矩形)，点击时按这个命中
    row_btns: Mutex<Vec<(usize, RECT)>>,
    /// 上次画过的状态指纹，用来避免无谓重绘
    last: Mutex<(u8, String, usize, usize)>,
}

unsafe fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

impl App {
    fn sc(&self, v: i32) -> i32 {
        (v as f32 * self.dpi as f32 / 96.0).round() as i32
    }

    fn layout(&mut self) {
        let w = self.sc(CW);
        let h = self.sc(CH);
        let bh = self.sc(42);
        // 底部留出状态栏高度，按钮整体上移
        let by = h - self.sc(28) - self.sc(10) - bh;
        let pad = self.sc(20);
        self.btn_pair = RECT { left: pad, top: by, right: pad + self.sc(160), bottom: by + bh };
        self.btn_send = RECT { left: pad + self.sc(172), top: by, right: pad + self.sc(332), bottom: by + bh };
        self.btn_open = RECT { left: pad + self.sc(344), top: by, right: w - pad, bottom: by + bh };
    }

    fn client(&self) -> (i32, i32) {
        let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        unsafe { GetClientRect(self.hwnd, &mut r) };
        (r.right - r.left, r.bottom - r.top)
    }

    /// 底部整条状态栏
    fn bar_rect(&self, w: i32, h: i32) -> RECT {
        RECT { left: 0, top: h - self.sc(28), right: w, bottom: h }
    }

    /// 状态栏右侧“已连接 XXX”的区域（悬浮判定与气泡锚点）
    fn status_rect(&self, w: i32, h: i32) -> RECT {
        RECT {
            left: w / 2,
            top: h - self.sc(28),
            right: w - self.sc(10),
            bottom: h,
        }
    }
}

unsafe fn fill(hdc: HDC, r: &RECT, color: u32) {
    let br = CreateSolidBrush(color);
    FillRect(hdc, r, br);
    DeleteObject(br);
}

unsafe fn text(hdc: HDC, s: &str, r: &mut RECT, font: HFONT, color: u32, format: u32) {
    let mut buf: Vec<u16> = s.encode_utf16().collect();
    SelectObject(hdc, font as HGDIOBJ);
    SetTextColor(hdc, color);
    SetBkMode(hdc, TRANSPARENT as i32);
    DrawTextW(hdc, buf.as_mut_ptr(), buf.len() as i32, r, format);
}

/// 单行串的实际像素宽度（按当前选中的字体）
unsafe fn str_width(hdc: HDC, font: HFONT, s: &str) -> i32 {
    SelectObject(hdc, font as HGDIOBJ);
    let mut buf: Vec<u16> = s.encode_utf16().collect();
    let mut sz = SIZE { cx: 0, cy: 0 };
    if GetTextExtentPoint32W(hdc, buf.as_mut_ptr(), buf.len() as i32, &mut sz) == 0 {
        return 0;
    }
    sz.cx
}

/// 按像素宽度手动折行：优先在 \ 或 / 之后断开，实在不行按字符断。
/// GDI 的 DT_WORDBREAK 遇到没有空格的超长路径会直接裁掉，所以不用它。
unsafe fn wrap_path(hdc: HDC, font: HFONT, s: &str, maxw: i32) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    for ch in s.chars() {
        let mut probe = cur.clone();
        probe.push(ch);
        if str_width(hdc, font, &probe) > maxw && !cur.is_empty() {
            if let Some(pos) = cur.rfind(|c| c == '\\' || c == '/') {
                let (head, tail) = cur.split_at(pos + 1);
                out.push(head.to_string());
                cur = format!("{tail}{ch}");
            } else {
                out.push(cur.clone());
                cur = ch.to_string();
            }
        } else {
            cur = probe;
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

unsafe fn button(hdc: HDC, r: &RECT, label: &str, app: &App) {
    fill(hdc, r, C_PANEL);
    let mut inner = *r;
    text(hdc, label, &mut inner, app.font_mid, 0x00ddd7cf, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
}

unsafe fn paint(app: &App) {
    let mut ps = std::mem::zeroed::<PAINTSTRUCT>();
    let hdc = BeginPaint(app.hwnd, &mut ps);
    let (w, h) = app.client();

    // 双缓冲，避免闪烁
    let mem = CreateCompatibleDC(hdc);
    let bmp = CreateCompatibleBitmap(hdc, w, h);
    let old = SelectObject(mem, bmp as HGDIOBJ);

    let full = RECT { left: 0, top: 0, right: w, bottom: h };
    fill(mem, &full, C_BG);

    // 顶栏
    let bar = RECT { left: 0, top: 0, right: w, bottom: app.sc(64) };
    fill(mem, &bar, C_PANEL);
    let mut t = RECT { left: app.sc(20), top: app.sc(10), right: w - app.sc(210), bottom: app.sc(40) };
    text(mem, "Vdrop 极简互传", &mut t, app.font_big, C_TEXT, DT_LEFT | DT_SINGLELINE);
    let mut sub = RECT { left: app.sc(20), top: app.sc(38), right: w - app.sc(20), bottom: app.sc(58) };
    text(mem, "手机 ⇄ 电脑 · 把文件拖进窗口即可发送", &mut sub, app.font_small, C_DIM, DT_LEFT | DT_SINGLELINE);

    let (phase, msg) = {
        let g = app.sh.st.lock().unwrap();
        (g.phase, g.msg.clone())
    };
    // 连上之后状态栏右侧显示手机设备名，账号和 IP 放进悬浮气泡
    let (dev_name, puser_hint, ip_hint) = if phase == 2 {
        (
            app.sh.phone_name.lock().unwrap().clone(),
            app.sh.phone_user.lock().unwrap().clone(),
            app.sh.ip.lock().unwrap().clone(),
        )
    } else {
        (String::new(), String::new(), String::new())
    };
    let status = if phase == 2 && !dev_name.is_empty() {
        format!("已连接 {dev_name}")
    } else {
        msg.clone()
    };
    let dot_color = if phase == 2 { C_OK } else if phase == 1 { C_WARN } else { 0x00706a63 };

    let qr = {
        let g = app.sh.st.lock().unwrap();
        g.qr.as_ref().map(|q| (q.n, q.cells.clone()))
    };

    if let Some((n, cells)) = qr {
        if n > 0 {
            // 整格尺寸先定，白底严格贴住二维码
            let want = app.sc(230);
            let cell = (want / n as i32).max(1);
            let side = cell * n as i32;
            let ox = (w - side) / 2;
            let oy = app.sc(74);
            let pad = app.sc(10);
            let bg = RECT {
                left: ox - pad,
                top: oy - pad,
                right: ox + side + pad,
                bottom: oy + side + pad,
            };
            fill(mem, &bg, 0x00ffffff);
            for y in 0..n {
                for x in 0..n {
                    if cells[y * n + x] {
                        let r = RECT {
                            left: ox + x as i32 * cell,
                            top: oy + y as i32 * cell,
                            right: ox + x as i32 * cell + cell,
                            bottom: oy + y as i32 * cell + cell,
                        };
                        fill(mem, &r, 0x00000000);
                    }
                }
            }
            let cap_top = oy + side + pad + app.sc(6);
            let mut cap = RECT { left: 0, top: cap_top, right: w, bottom: cap_top + app.sc(22) };
            text(
                mem,
                "用手机相机或「扫一扫」扫描上方二维码",
                &mut cap,
                app.font_small,
                C_DIM,
                DT_CENTER | DT_SINGLELINE,
            );
        }
    } else {
        let recv = app.recv_dir.display().to_string();
        let pdir = app.sh.phone_dir.lock().unwrap().clone();
        let myname = app.sh.cfg.lock().unwrap().name.clone();
        // 设备名在顶部状态行、账号和地址在悬浮气泡，这里只放三项可改设置
        let rows = [
            ("本机名称".to_string(), myname),
            ("电脑接收目录".to_string(), recv),
            ("手机保存目录".to_string(), pdir),
        ];
        let mut y = app.sc(84);
        let mut btns: Vec<(usize, RECT)> = Vec::new();
        let label_w = app.sc(118);
        for (idx, (k, v)) in rows.iter().enumerate() {
            let mut kr = RECT { left: app.sc(24), top: y, right: app.sc(24) + label_w, bottom: y + app.sc(20) };
            text(mem, k, &mut kr, app.font_small, C_DIM, DT_LEFT | DT_SINGLELINE);

            let editable = true;
            let right = if editable { w - app.sc(24) - app.sc(76) } else { w - app.sc(24) };
            let left = app.sc(24) + label_w + app.sc(10);
            // 自己按像素折行，GDI 的 DT_WORDBREAK 遇到无空格长路径会裁掉中间一段
            let lines = wrap_path(mem, app.font_mid, v, right - left);
            let lh = app.sc(22);
            let vh = lh * lines.len() as i32;
            for (i, ln) in lines.iter().enumerate() {
                let mut lr = RECT {
                    left,
                    top: y + i as i32 * lh,
                    right,
                    bottom: y + (i as i32 + 1) * lh,
                };
                text(mem, ln, &mut lr, app.font_mid, C_TEXT, DT_LEFT | DT_SINGLELINE);
            }

            if editable {
                let r = RECT {
                    left: w - app.sc(24) - app.sc(64),
                    top: y - app.sc(2),
                    right: w - app.sc(24),
                    bottom: y - app.sc(2) + app.sc(24),
                };
                fill(mem, &r, C_PANEL);
                let mut tr = r;
                text(mem, "更改", &mut tr, app.font_small, 0x00c8c2ba, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                btns.push((idx, r));
            }
            y += vh.max(app.sc(24)) + app.sc(10);
        }
        *app.row_btns.lock().unwrap() = btns;
    }

    let pair_label = if phase == 2 {
        "断开连接"
    } else if phase == 1 {
        "重新出码"
    } else {
        "扫码连接"
    };
    button(mem, &app.btn_pair, pair_label, app);
    button(mem, &app.btn_send, "发送文件…", app);
    button(mem, &app.btn_open, "打开接收目录", app);

    let tipstr = app.tip.lock().unwrap().clone();
    let (toast, ok) = {
        let g = app.toast.lock().unwrap();
        (g.0.clone(), g.1)
    };

    // 底部状态栏：左边是传送结果/错误提示，右边是连接状态
    let bar = app.bar_rect(w, h);
    fill(mem, &bar, C_PANEL);
    let bar_line = RECT { left: 0, top: bar.top, right: w, bottom: bar.top + app.sc(1) };
    fill(mem, &bar_line, 0x00383330);

    let (left_text, left_color) = if !tipstr.is_empty() {
        (tipstr, C_DIM)
    } else if !toast.is_empty() {
        (toast, if ok { C_OK } else { 0x006060f0 })
    } else {
        (String::new(), C_DIM)
    };
    if !left_text.is_empty() {
        let mut lr = RECT {
            left: app.sc(12),
            top: bar.top + app.sc(4),
            right: w / 2 - app.sc(8),
            bottom: bar.bottom - app.sc(4),
        };
        text(
            mem,
            &left_text,
            &mut lr,
            app.font_small,
            left_color,
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
        );
    }

    // 右侧：状态点 + “已连接 设备名”，长名字右对齐靠左截断
    let sr = app.status_rect(w, h);
    let sw = str_width(mem, app.font_small, &status);
    let ds = app.sc(8);
    let text_left = (sr.right - sw).max(sr.left + ds + app.sc(8));
    let dr = RECT {
        left: text_left - ds - app.sc(6),
        top: (bar.top + bar.bottom - ds) / 2,
        right: text_left - app.sc(6),
        bottom: (bar.top + bar.bottom - ds) / 2 + ds,
    };
    fill(mem, &dr, dot_color);
    let mut st = RECT {
        left: text_left,
        top: bar.top + app.sc(4),
        right: sr.right,
        bottom: bar.bottom - app.sc(4),
    };
    text(mem, &status, &mut st, app.font_small, C_DIM, DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);

    // 悬停在状态栏右侧时，向上弹气泡显示手机账号和地址
    if phase == 2 && *app.hover.lock().unwrap() {
        let user_line = if puser_hint.is_empty() { "—".to_string() } else { puser_hint.clone() };
        let ip_line = if ip_hint.is_empty() { "—".to_string() } else { ip_hint.clone() };
        let lines = format!("手机账号：{user_line}\n手机地址：{ip_line}");
        let mut calc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        let mut cbuf: Vec<u16> = lines.encode_utf16().collect();
        SelectObject(mem, app.font_small as HGDIOBJ);
        DrawTextW(mem, cbuf.as_mut_ptr(), cbuf.len() as i32, &mut calc, DT_CALCRECT | DT_LEFT);
        let pw = calc.right - calc.left + app.sc(22);
        let ph = calc.bottom - calc.top + app.sc(16);
        let mut br = RECT {
            right: w - app.sc(10),
            left: w - app.sc(10) - pw,
            bottom: bar.top - app.sc(4),
            top: bar.top - app.sc(4) - ph,
        };
        if br.left < app.sc(10) {
            br.left = app.sc(10);
            br.right = br.left + pw;
        }
        fill(mem, &br, 0x000f0e0d);
        let edge = RECT { left: br.left, top: br.top, right: br.right, bottom: br.top + app.sc(1) };
        fill(mem, &edge, 0x00403d39);
        let mut tr = RECT {
            left: br.left + app.sc(11),
            top: br.top + app.sc(8),
            right: br.right - app.sc(11),
            bottom: br.bottom - app.sc(8),
        };
        text(mem, &lines, &mut tr, app.font_small, C_TEXT, DT_LEFT);
    }

    BitBlt(hdc, 0, 0, w, h, mem, 0, 0, SRCCOPY);
    SelectObject(mem, old);
    DeleteObject(bmp as HGDIOBJ);
    DeleteDC(mem);
    EndPaint(app.hwnd, &ps);
}

unsafe fn make_font(app: &App, size: i32, weight: i32) -> HFONT {
    let name = wide("微软雅黑");
    CreateFontW(
        -app.sc(size),
        0,
        0,
        0,
        weight,
        0,
        0,
        0,
        DEFAULT_CHARSET as u32,
        OUT_DEFAULT_PRECIS as u32,
        CLIP_DEFAULT_PRECIS as u32,
        CLEARTYPE_QUALITY as u32,
        DEFAULT_PITCH as u32,
        name.as_ptr(),
    )
}

unsafe fn rebuild_fonts(app: &mut App) {
    if !app.font_big.is_null() {
        DeleteObject(app.font_big as HGDIOBJ);
        DeleteObject(app.font_mid as HGDIOBJ);
        DeleteObject(app.font_small as HGDIOBJ);
    }
    app.font_big = make_font(app, 22, FW_SEMIBOLD as i32);
    app.font_mid = make_font(app, 16, FW_NORMAL as i32);
    app.font_small = make_font(app, 14, FW_NORMAL as i32);
    app.layout();
}

unsafe fn pick_files(hwnd: HWND) -> Vec<PathBuf> {
    let mut buf = vec![0u16; 32768];
    let filter: Vec<u16> = "所有文件\0*.*\0\0".encode_utf16().collect();
    let title = wide("选择要发送到手机的文件");
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd,
        lpstrFilter: filter.as_ptr(),
        lpstrFile: buf.as_mut_ptr(),
        nMaxFile: buf.len() as u32,
        lpstrTitle: title.as_ptr(),
        Flags: OFN_EXPLORER
            | OFN_ALLOWMULTISELECT
            | OFN_FILEMUSTEXIST
            | OFN_PATHMUSTEXIST
            | OFN_NOCHANGEDIR,
        ..std::mem::zeroed()
    };
    if GetOpenFileNameW(&mut ofn) == 0 {
        return Vec::new();
    }
    let mut parts: Vec<String> = Vec::new();
    let mut idx = 0;
    while idx < buf.len() && buf[idx] != 0 {
        let start = idx;
        while idx < buf.len() && buf[idx] != 0 {
            idx += 1;
        }
        parts.push(String::from_utf16_lossy(&buf[start..idx]));
        idx += 1;
    }
    if parts.is_empty() {
        return Vec::new();
    }
    if parts.len() == 1 {
        return vec![PathBuf::from(&parts[0])];
    }
    let dir = PathBuf::from(&parts[0]);
    parts[1..].iter().map(|f| dir.join(f)).collect()
}

unsafe fn do_send(app_ptr: *mut App, files: Vec<PathBuf>) {
    if files.is_empty() {
        return;
    }
    let app = &*app_ptr;
    *app.tip.lock().unwrap() = format!("正在发送 {} 个文件…", files.len());
    InvalidateRect(app.hwnd, std::ptr::null(), 0);

    let sh = Arc::clone(&app.sh);
    let hwnd_raw = app.hwnd as usize;
    std::thread::spawn(move || {
        let result = engine::upload(&sh, &files);
        let (text, ok) = match result {
            Ok(s) => (s, true),
            Err(e) => (format!("发送失败：{e}"), false),
        };
        let boxed = Box::new(text);
        let ptr = Box::into_raw(boxed);
        PostMessageW(hwnd_raw as HWND, WM_DONE, ptr as usize, if ok { 1 } else { 0 });
    });
}

unsafe fn register_context_menu() {
    let mut exe = vec![0u16; 1024];
    let n = GetModuleFileNameW(std::ptr::null_mut(), exe.as_mut_ptr(), exe.len() as u32) as usize;
    exe.truncate(n);
    let exe_path = String::from_utf16_lossy(&exe);

    let key = wide("Software\\Classes\\*\\shell\\Vdrop");
    let mut hkey: HKEY = std::ptr::null_mut();
    if RegCreateKeyW(HKEY_CURRENT_USER, key.as_ptr(), &mut hkey) == 0 {
        let name = wide("发送到手机");
        RegSetValueExW(hkey, std::ptr::null(), 0, REG_SZ, name.as_ptr() as *const u8, (name.len() * 2) as u32);
        let multi = wide("Player");
        RegSetValueExW(
            hkey,
            wide("MultiSelectModel").as_ptr(),
            0,
            REG_SZ,
            multi.as_ptr() as *const u8,
            (multi.len() * 2) as u32,
        );
        RegCloseKey(hkey);
    }

    let ckey = wide("Software\\Classes\\*\\shell\\Vdrop\\command");
    let mut hkey2: HKEY = std::ptr::null_mut();
    if RegCreateKeyW(HKEY_CURRENT_USER, ckey.as_ptr(), &mut hkey2) == 0 {
        let cmd = wide(&format!("\"{exe_path}\" \"%1\""));
        RegSetValueExW(hkey2, std::ptr::null(), 0, REG_SZ, cmd.as_ptr() as *const u8, (cmd.len() * 2) as u32);
        RegCloseKey(hkey2);
    }
}

unsafe fn add_tray(hwnd: HWND) {
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = LoadIconW(std::ptr::null_mut(), IDI_APPLICATION);
    let mut i = 0;
    for c in "Vdrop 极简互传".encode_utf16() {
        if i < 127 {
            nid.szTip[i] = c;
            i += 1;
        }
    }
    Shell_NotifyIconW(NIM_ADD, &mut nid);
}

unsafe fn tray_menu(app_ptr: *mut App) {
    let app = &*app_ptr;
    let menu = CreatePopupMenu();
    let m1 = wide("显示设置");
    let m2 = wide("发送文件到手机…");
    let m3 = wide("打开接收目录");
    let m4 = wide("退出");
    AppendMenuW(menu, MF_STRING, 1, m1.as_ptr());
    AppendMenuW(menu, MF_STRING, 2, m2.as_ptr());
    AppendMenuW(menu, MF_STRING, 3, m3.as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    AppendMenuW(menu, MF_STRING, 4, m4.as_ptr());
    let mut pt = POINT { x: 0, y: 0 };
    GetCursorPos(&mut pt);
    SetForegroundWindow(app.hwnd);
    let cmd = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON,
        pt.x,
        pt.y,
        0,
        app.hwnd,
        std::ptr::null(),
    );
    DestroyMenu(menu);
    match cmd {
        1 => {
            ShowWindow(app.hwnd, SW_SHOW);
            SetForegroundWindow(app.hwnd);
        }
        2 => {
            let files = pick_files(app.hwnd);
            do_send(app_ptr, files);
        }
        3 => {
            let _ = std::fs::create_dir_all(&app.recv_dir);
            std::process::Command::new("explorer").arg(app.recv_dir.clone()).spawn().ok();
        }
        4 => PostQuitMessage(0),
        _ => {}
    }
}

// ---------------- 手机目录选择窗口 ----------------

const ID_LIST: i32 = 100;
const ID_UP: i32 = 101;
const ID_OK: i32 = 102;
const ID_CANCEL: i32 = 103;
const ID_EDIT: i32 = 104;
const ID_NAME_OK: i32 = 105;
const ID_NAME_CANCEL: i32 = 106;

// ---------------- 改电脑名 ----------------

struct NameDlg {
    parent: HWND,
    app: *mut App,
    edit: HWND,
}

unsafe extern "system" fn name_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut NameDlg;
    match msg {
        WM_CREATE => {
            let cs = &*(lp as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            let p = &mut *(cs.lpCreateParams as *mut NameDlg);
            let dpi = GetDpiForWindow(hwnd);
            let sc = |v: i32| (v as f32 * (if dpi == 0 { 96 } else { dpi }) as f32 / 96.0).round() as i32;
            let mut cr = RECT { left: 0, top: 0, right: 0, bottom: 0 };
            GetClientRect(hwnd, &mut cr);
            let cw = cr.right;
            let chh = cr.bottom;

            let mut tip = RECT { left: sc(16), top: sc(14), right: cw - sc(16), bottom: sc(38) };
            let mut lb = CreateWindowExW(
                0,
                wide("STATIC").as_ptr(),
                wide("手机通知栏和配对列表里显示的电脑名").as_ptr(),
                WS_CHILD | WS_VISIBLE,
                tip.left,
                tip.top,
                tip.right - tip.left,
                tip.bottom - tip.top,
                hwnd,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            );
            let _ = &mut lb;

            let cur = p.app.as_ref().map(|a| a.sh.cfg.lock().unwrap().name.clone()).unwrap_or_default();
            p.edit = CreateWindowExW(
                WS_EX_CLIENTEDGE,
                wide("EDIT").as_ptr(),
                wide(&cur).as_ptr(),
                WS_CHILD | WS_VISIBLE | ES_AUTOHSCROLL as u32,
                sc(16),
                sc(44),
                cw - sc(32),
                sc(30),
                hwnd,
                ID_EDIT as usize as *mut core::ffi::c_void,
                std::ptr::null_mut(),
                std::ptr::null(),
            );
            let mk = |text: &str, id: i32, x: i32, w: i32| {
                CreateWindowExW(
                    0,
                    wide("BUTTON").as_ptr(),
                    wide(text).as_ptr(),
                    WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32,
                    x,
                    chh - sc(48),
                    w,
                    sc(32),
                    hwnd,
                    id as usize as *mut core::ffi::c_void,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                )
            };
            mk("确定", ID_NAME_OK, cw - sc(16) - sc(80) - sc(88) - sc(8), sc(80));
            mk("取消", ID_NAME_CANCEL, cw - sc(16) - sc(80), sc(80));
            let font = make_font_raw(dpi, 14, FW_NORMAL as i32);
            for h in [
                lb,
                p.edit,
                GetDlgItem(hwnd, ID_NAME_OK),
                GetDlgItem(hwnd, ID_NAME_CANCEL),
            ] {
                if !h.is_null() {
                    SendMessageW(h, WM_SETFONT, font as usize, 1);
                }
            }
            SetFocus(p.edit);
            SendMessageW(p.edit, windows_sys::Win32::UI::Controls::EM_SETSEL, 0, -1);
            0
        }
        WM_COMMAND => {
            let id = (wp & 0xffff) as i32;
            if ptr.is_null() {
                return 0;
            }
            let p = &mut *ptr;
            match id {
                ID_NAME_OK => {
                    let mut buf = [0u16; 128];
                    let n = GetWindowTextW(p.edit, buf.as_mut_ptr(), buf.len() as i32);
                    let v = String::from_utf16_lossy(&buf[..n.max(0) as usize]).trim().to_string();
                    let v = if v.is_empty() {
                        engine::default_name()
                    } else {
                        v.chars().take(24).collect::<String>()
                    };
                    if let Some(app) = p.app.as_ref() {
                        {
                            let mut c = app.sh.cfg.lock().unwrap();
                            c.name = v.clone();
                            c.save();
                        }
                        *app.tip.lock().unwrap() = format!("电脑名已改为 {v}（下次扫码生效）");
                        InvalidateRect(p.parent, std::ptr::null(), 0);
                    }
                    DestroyWindow(hwnd);
                }
                ID_NAME_CANCEL => {
                    DestroyWindow(hwnd);
                }
                _ => {}
            }
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            if !ptr.is_null() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr));
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe fn open_name_dialog(app_ptr: *mut App) {
    let app = &*app_ptr;
    let hinst = GetModuleHandleW(std::ptr::null());
    let cls = wide("VdropName");
    let mut wc = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(name_proc),
        hInstance: hinst,
        hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
        hbrBackground: (COLOR_WINDOW + 1) as isize as *mut core::ffi::c_void,
        lpszClassName: cls.as_ptr(),
        ..std::mem::zeroed()
    };
    RegisterClassW(&mut wc);

    let dpi = GetDpiForWindow(app.hwnd);
    let sc = |v: i32| (v as f32 * (if dpi == 0 { 96 } else { dpi }) as f32 / 96.0).round() as i32;
    let boxed = Box::new(NameDlg {
        parent: app.hwnd,
        app: app_ptr,
        edit: std::ptr::null_mut(),
    });
    let p = Box::into_raw(boxed);
    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VISIBLE;
    let mut wr = RECT { left: 0, top: 0, right: sc(400), bottom: sc(130) };
    AdjustWindowRectExForDpi(&mut wr, style, 0, WS_EX_DLGMODALFRAME, if dpi == 0 { 96 } else { dpi });
    let ww = wr.right - wr.left;
    let wh = wr.bottom - wr.top;
    let mut pr = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    GetWindowRect(app.hwnd, &mut pr);
    let px = pr.left + ((pr.right - pr.left) - ww) / 2;
    let py = pr.top + ((pr.bottom - pr.top) - wh) / 2;
    let hwnd = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        cls.as_ptr(),
        wide("电脑名称").as_ptr(),
        style,
        px,
        py,
        ww,
        wh,
        app.hwnd,
        std::ptr::null_mut(),
        hinst,
        p as *const core::ffi::c_void,
    );
    if hwnd.is_null() {
        drop(Box::from_raw(p));
        return;
    }
    SetForegroundWindow(hwnd);
}

struct Picker {
    parent: HWND,
    app: *mut App,
    path: String,
    list: HWND,
    label: HWND,
    dirs: Vec<(String, String)>,
}

unsafe fn picker_set_label(p: &Picker, text: &str) {
    let mut w = wide(text);
    SetWindowTextW(p.label, w.as_mut_ptr());
}

unsafe fn picker_reload(hwnd: HWND) {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Picker;
    if ptr.is_null() {
        return;
    }
    let p = &mut *ptr;
    picker_set_label(p, &p.path);
    SendMessageW(p.list, LB_RESETCONTENT, 0, 0);
    p.dirs.clear();
    let sh = Arc::clone(&p.app.as_ref().unwrap().sh);
    let path = p.path.clone();
    let target = hwnd as usize;
    std::thread::spawn(move || {
        let r = engine::list_dirs(&sh, &path);
        let boxed = Box::new(r);
        PostMessageW(target as HWND, WM_DIRS, Box::into_raw(boxed) as usize, 0);
    });
}

unsafe extern "system" fn picker_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Picker;
    match msg {
        WM_CREATE => {
            let cs = &*(lp as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            let p = &mut *(cs.lpCreateParams as *mut Picker);
            let dpi = GetDpiForWindow(hwnd);
            let sc = |v: i32| (v as f32 * (if dpi == 0 { 96 } else { dpi }) as f32 / 96.0).round() as i32;
            let mut cr = RECT { left: 0, top: 0, right: 0, bottom: 0 };
            GetClientRect(hwnd, &mut cr);
            let cw = cr.right;
            let chh = cr.bottom;

            p.label = CreateWindowExW(
                0,
                wide("STATIC").as_ptr(),
                wide("").as_ptr(),
                WS_CHILD | WS_VISIBLE,
                sc(16),
                sc(12),
                cw - sc(32),
                sc(20),
                hwnd,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            );
            p.list = CreateWindowExW(
                WS_EX_CLIENTEDGE,
                wide("LISTBOX").as_ptr(),
                wide("").as_ptr(),
                WS_CHILD | WS_VISIBLE | WS_VSCROLL | LBS_NOTIFY as u32 | LBS_NOINTEGRALHEIGHT as u32,
                sc(16),
                sc(40),
                cw - sc(32),
                chh - sc(40) - sc(64),
                hwnd,
                ID_LIST as usize as *mut core::ffi::c_void,
                std::ptr::null_mut(),
                std::ptr::null(),
            );
            let mk = |text: &str, id: i32, x: i32, w: i32| {
                CreateWindowExW(
                    0,
                    wide("BUTTON").as_ptr(),
                    wide(text).as_ptr(),
                    WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32,
                    x,
                    chh - sc(48),
                    w,
                    sc(32),
                    hwnd,
                    id as usize as *mut core::ffi::c_void,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                )
            };
            mk("上一级", ID_UP, sc(16), sc(84));
            mk("取消", ID_CANCEL, cw - sc(16) - sc(84), sc(84));
            mk("选择此目录", ID_OK, cw - sc(16) - sc(84) - sc(10) - sc(112), sc(112));
            let font = (0..1).map(|_| {
                make_font_raw(dpi, 14, FW_NORMAL as i32)
            }).next().unwrap_or(std::ptr::null_mut());
            SendMessageW(p.label, WM_SETFONT, font as usize, 1);
            SendMessageW(p.list, WM_SETFONT, font as usize, 1);
            0
        }
        WM_DIRS => {
            if ptr.is_null() {
                return 0;
            }
            let r = Box::from_raw(wp as *mut Result<Vec<(String, String)>, String>);
            let p = &mut *ptr;
            match &*r {
                Ok(dirs) => {
                    p.dirs = dirs.clone();
                    for (name, _) in dirs {
                        let mut w = wide(name);
                        SendMessageW(p.list, LB_ADDSTRING, 0, w.as_mut_ptr() as LPARAM);
                    }
                    if dirs.is_empty() {
                        picker_set_label(p, &format!("{}（无子目录，可点“上一级”往上选）", p.path));
                    }
                }
                Err(e) => picker_set_label(p, &format!("{}（读取失败: {e}）", p.path)),
            }
            0
        }
        WM_COMMAND => {
            let id = (wp & 0xffff) as i32;
            let code = ((wp >> 16) & 0xffff) as u32;
            if ptr.is_null() {
                return 0;
            }
            let p = &mut *ptr;
            match id {
                ID_UP => {
                    p.path = engine::parent_of(&p.path);
                    picker_reload(hwnd);
                }
                ID_CANCEL => {
                    DestroyWindow(hwnd);
                }
                ID_OK => {
                    let app = &*p.app;
                    {
                        let mut c = app.sh.cfg.lock().unwrap();
                        c.phone_dir = p.path.clone();
                        c.save();
                    }
                    *app.sh.phone_dir.lock().unwrap() = p.path.clone();
                    InvalidateRect(p.parent, std::ptr::null(), 0);
                    DestroyWindow(hwnd);
                }
                ID_LIST if code == LBN_DBLCLK => {
                    let sel = SendMessageW(p.list, LB_GETCURSEL, 0, 0);
                    if sel >= 0 {
                        if let Some((_, full)) = p.dirs.get(sel as usize).cloned() {
                            p.path = full;
                            picker_reload(hwnd);
                        }
                    }
                }
                _ => {}
            }
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            if !ptr.is_null() {
                
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr));
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe fn make_font_raw(dpi: u32, size: i32, weight: i32) -> HFONT {
    let name = wide("微软雅黑");
    let px = -((size as f32 * dpi as f32 / 96.0).round() as i32);
    CreateFontW(
        px,
        0,
        0,
        0,
        weight,
        0,
        0,
        0,
        DEFAULT_CHARSET as u32,
        OUT_DEFAULT_PRECIS as u32,
        CLIP_DEFAULT_PRECIS as u32,
        CLEARTYPE_QUALITY as u32,
        DEFAULT_PITCH as u32,
        name.as_ptr(),
    )
}

unsafe fn choose_recv_dir(app_ptr: *mut App) {
    let app = &mut *app_ptr;
    let title = wide("选择电脑接收目录");
    let mut bi: BROWSEINFOW = std::mem::zeroed();
    bi.hwndOwner = app.hwnd;
    bi.lpszTitle = title.as_ptr();
    bi.ulFlags = BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE;
    let pidl = SHBrowseForFolderW(&bi);
    if pidl.is_null() {
        return;
    }
    let mut buf = [0u16; 1024];
    if SHGetPathFromIDListW(pidl as *const windows_sys::Win32::UI::Shell::Common::ITEMIDLIST, buf.as_mut_ptr()) != 0 {
        let n = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
        let picked = String::from_utf16_lossy(&buf[..n]);
        if !picked.is_empty() {
            app.recv_dir = PathBuf::from(&picked);
            let _ = std::fs::create_dir_all(&app.recv_dir);
            {
                let mut c = app.sh.cfg.lock().unwrap();
                c.recv_dir = picked.clone();
                c.save();
            }
            *app.tip.lock().unwrap() = format!("接收目录已改为 {picked}");
            InvalidateRect(app.hwnd, std::ptr::null(), 0);
        }
    }
    CoTaskMemFree(pidl as *const core::ffi::c_void);
}

unsafe fn open_picker(app_ptr: *mut App) {
    let app = &*app_ptr;
    let hinst = GetModuleHandleW(std::ptr::null());
    let cls = wide("VdropPick");
    let mut wc = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(picker_proc),
        hInstance: hinst,
        hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
        hbrBackground: (COLOR_WINDOW + 1) as isize as *mut core::ffi::c_void,
        lpszClassName: cls.as_ptr(),
        ..std::mem::zeroed()
    };
    RegisterClassW(&mut wc);

    let dpi = GetDpiForWindow(app.hwnd);
    let sc = |v: i32| (v as f32 * (if dpi == 0 { 96 } else { dpi }) as f32 / 96.0).round() as i32;
    let start = app.sh.cfg.lock().unwrap().phone_dir.clone();
    let boxed = Box::new(Picker {
        parent: app.hwnd,
        app: app_ptr,
        path: start,
        list: std::ptr::null_mut(),
        label: std::ptr::null_mut(),
        dirs: Vec::new(),
    });
    let p = Box::into_raw(boxed);
    // 客户区 520x430（逻辑）→ 按 DPI 换算整窗尺寸，并居中于主窗口
    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VISIBLE;
    let mut wr = RECT { left: 0, top: 0, right: sc(520), bottom: sc(430) };
    AdjustWindowRectExForDpi(&mut wr, style, 0, WS_EX_DLGMODALFRAME, if dpi == 0 { 96 } else { dpi });
    let ww = wr.right - wr.left;
    let wh = wr.bottom - wr.top;
    let mut pr = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    GetWindowRect(app.hwnd, &mut pr);
    let px = pr.left + ((pr.right - pr.left) - ww) / 2;
    let py = pr.top + ((pr.bottom - pr.top) - wh) / 2;
    let hwnd = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        cls.as_ptr(),
        wide("选择手机保存目录").as_ptr(),
        style,
        px,
        py,
        ww,
        wh,
        app.hwnd,
        std::ptr::null_mut(),
        hinst,
        p as *const core::ffi::c_void,
    );
    if hwnd.is_null() {
        drop(Box::from_raw(p));
        return;
    }

    picker_reload(hwnd);
    SetForegroundWindow(hwnd);
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let app_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut App;

    match msg {
        WM_CREATE => {
            let dpi = GetDpiForWindow(hwnd);
            let app = Box::new(App {
                sh: engine::Shared::new(),
                hwnd,
                dpi: if dpi == 0 { 96 } else { dpi },
                font_big: std::ptr::null_mut(),
                font_mid: std::ptr::null_mut(),
                font_small: std::ptr::null_mut(),
                btn_pair: RECT { left: 0, top: 0, right: 0, bottom: 0 },
                btn_send: RECT { left: 0, top: 0, right: 0, bottom: 0 },
                btn_open: RECT { left: 0, top: 0, right: 0, bottom: 0 },
                dir_btn: RECT { left: 0, top: 0, right: 0, bottom: 0 },
                tip: Mutex::new(String::new()),
                toast: Mutex::new((String::new(), true)),
                recv_dir: PathBuf::new(),
                hover: Mutex::new(false),
                row_btns: Mutex::new(Vec::new()),
                last: Mutex::new((255, String::new(), 0, 0)),
            });
            let leaked = Box::into_raw(app);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, leaked as isize);
            let app = &mut *leaked;

            let mut buf = vec![0u16; 1024];
            let n = GetModuleFileNameW(std::ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32) as usize;
            buf.truncate(n);
            let exe = PathBuf::from(String::from_utf16_lossy(&buf));
            let dir = exe.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."));
            let custom = app.sh.cfg.lock().unwrap().recv_dir.clone();
            app.recv_dir = if custom.trim().is_empty() {
                dir.join("接收")
            } else {
                PathBuf::from(custom)
            };
            let _ = std::fs::create_dir_all(&app.recv_dir);

            rebuild_fonts(app);
            add_tray(hwnd);
            // 允许把文件直接拖到窗口里发送
            DragAcceptFiles(hwnd, 1);
            SetTimer(hwnd, 1, 400, None);
            engine::spawn(Arc::clone(&app.sh));
            let sh2 = Arc::clone(&app.sh);
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(400));
                sh2.want_pair.store(true, Ordering::Relaxed);
            });
            0
        }
        WM_DPICHANGED => {
            if !app_ptr.is_null() {
                let app = &mut *app_ptr;
                app.dpi = (wp & 0xffff) as u32;
                rebuild_fonts(app);
                let target = &*(lp as *const RECT);
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    target.left,
                    target.top,
                    target.right - target.left,
                    target.bottom - target.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_PAINT => {
            if !app_ptr.is_null() {
                paint(&*app_ptr);
            }
            0
        }
        WM_ERASEBKGND => 1,
        WM_TIMER => {
            if !app_ptr.is_null() {
                let app = &*app_ptr;
                // 后台线程（比如接收完成）交过来的提示
                let pending = app.sh.notice.lock().unwrap().take();
                if let Some((text, ok)) = pending {
                    *app.toast.lock().unwrap() = (text, ok);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                // 鼠标移出窗口时收不到 MOUSEMOVE，定时核一次，免得气泡留在界面上
                if *app.hover.lock().unwrap() {
                    let mut p = POINT { x: 0, y: 0 };
                    GetCursorPos(&mut p);
                    let mut cr = POINT { x: p.x, y: p.y };
                    ScreenToClient(hwnd, &mut cr);
                    let (w, h) = app.client();
                    let r = app.status_rect(w, h);
                    let inside = cr.x >= r.left && cr.x <= r.right && cr.y >= r.top && cr.y <= r.bottom;
                    if !inside {
                        *app.hover.lock().unwrap() = false;
                        InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                }
                let (phase, msg, qr_n, dev) = {
                    let g = app.sh.st.lock().unwrap();
                    (
                        g.phase,
                        g.msg.clone(),
                        g.qr.as_ref().map(|q| q.n).unwrap_or(0),
                        app.sh.phone_name.lock().unwrap().clone(),
                    )
                };
                let stamp = format!("{msg}|{dev}");
                let tip_len = app.tip.lock().unwrap().len() + app.toast.lock().unwrap().0.len();
                let mut last = app.last.lock().unwrap();
                if last.0 != phase || last.1 != stamp || last.2 != qr_n || last.3 != tip_len {
                    *last = (phase, stamp, qr_n, tip_len);
                    drop(last);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
            }
            0
        }
        WM_MOUSEMOVE => {
            if !app_ptr.is_null() {
                let app = &*app_ptr;
                let x = (lp & 0xffff) as i16 as i32;
                let y = ((lp >> 16) & 0xffff) as i16 as i32;
                let (w, h) = app.client();
                let r = app.status_rect(w, h);
                let inside = x >= r.left && x <= r.right && y >= r.top && y <= r.bottom;
                let mut h = app.hover.lock().unwrap();
                if *h != inside {
                    *h = inside;
                    drop(h);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
            }
            0
        }
        WM_LBUTTONDOWN => {
            if app_ptr.is_null() {
                return 0;
            }
            let app = &*app_ptr;
            let x = (lp & 0xffff) as i16 as i32;
            let y = ((lp >> 16) & 0xffff) as i16 as i32;
            let hit = |r: &RECT| x >= r.left && x <= r.right && y >= r.top && y <= r.bottom;

            if hit(&app.btn_pair) {
                let connected = app.sh.st.lock().unwrap().phase == 2;
                if connected {
                    // 主动断开：保活线程关掉 WS，随后自动回到扫码界面
                    {
                        let mut g = app.sh.st.lock().unwrap();
                        g.msg = "正在断开…".into();
                    }
                    app.sh.want_drop.store(true, Ordering::Relaxed);
                } else {
                    {
                        let mut g = app.sh.st.lock().unwrap();
                        g.phase = 1;
                        g.msg = "正在申请二维码…".into();
                    }
                    app.sh.want_pair.store(true, Ordering::Relaxed);
                }
                InvalidateRect(hwnd, std::ptr::null(), 0);
            } else if hit(&app.btn_send) {
                let files = pick_files(hwnd);
                do_send(app_ptr, files);
            } else if hit(&app.btn_open) {
                let _ = std::fs::create_dir_all(&app.recv_dir);
                std::process::Command::new("explorer").arg(app.recv_dir.clone()).spawn().ok();
            } else if app.sh.st.lock().unwrap().qr.is_none() {
                // 行高随目录换行变化，按钮位置用上次绘制时记下的矩形，行号：0 本机名称 1 接收目录 2 手机目录
                let picked = app
                    .row_btns
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(_, r)| hit(r))
                    .map(|(i, _)| *i)
                    .next();
                match picked {
                    Some(2) => open_picker(app_ptr),
                    Some(1) => choose_recv_dir(app_ptr),
                    Some(0) => open_name_dialog(app_ptr),
                    _ => {}
                }
            }
            0
        }
        WM_DROPFILES => {
            if app_ptr.is_null() {
                return 0;
            }
            let hdrop = wp as HDROP;
            let count = DragQueryFileW(hdrop, 0xFFFFFFFF, std::ptr::null_mut(), 0);
            let mut files: Vec<PathBuf> = Vec::new();
            for i in 0..count {
                let len = DragQueryFileW(hdrop, i, std::ptr::null_mut(), 0);
                if len == 0 {
                    continue;
                }
                let mut buf = vec![0u16; len as usize + 1];
                let n = DragQueryFileW(hdrop, i, buf.as_mut_ptr(), buf.len() as u32);
                buf.truncate(n as usize);
                let p = PathBuf::from(String::from_utf16_lossy(&buf));
                if p.is_file() {
                    files.push(p);
                }
            }
            DragFinish(hdrop);

            if files.is_empty() {
                let app = &*app_ptr;
                *app.toast.lock().unwrap() = ("只支持拖入文件，不支持文件夹".into(), false);
                InvalidateRect(hwnd, std::ptr::null(), 0);
                return 0;
            }
            let multi = files.len() > 1;
            if multi {
                {
                    let app = &*app_ptr;
                    *app.toast.lock().unwrap() = (format!("准备发送 {} 个文件…", files.len()), true);
                }
            }
            do_send(app_ptr, files);
            0
        }
        WM_DONE => {
            let boxed = Box::from_raw(wp as *mut String);
            let shown = (*boxed).clone();
            let ok = lp != 0;
            if !app_ptr.is_null() {
                let app = &*app_ptr;
                *app.tip.lock().unwrap() = String::new();
                *app.toast.lock().unwrap() = (shown, ok);
            }
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_COPYDATA => {
            if app_ptr.is_null() {
                return 0;
            }
            let cds = &*(lp as *const COPYDATASTRUCT);
            if cds.dwData == 0x56445250 {
                let data = std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize);
                if let Ok(s) = std::str::from_utf8(data) {
                    let files: Vec<PathBuf> =
                        s.split('\n').filter(|x| !x.is_empty()).map(PathBuf::from).collect();
                    do_send(app_ptr, files);
                }
            }
            1
        }
        WM_TRAY => {
            let event = lp as u32;
            if event == WM_RBUTTONUP || event == WM_CONTEXTMENU {
                if !app_ptr.is_null() {
                    tray_menu(app_ptr);
                }
            } else if event == WM_LBUTTONDBLCLK {
                ShowWindow(hwnd, SW_SHOW);
                SetForegroundWindow(hwnd);
            }
            0
        }
        WM_CLOSE => {
            ShowWindow(hwnd, SW_HIDE);
            0
        }
        WM_DESTROY => {
            KillTimer(hwnd, 1);
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe fn forward_to_existing(files: &[PathBuf]) -> bool {
    let cls = wide("VdropMain");
    let hwnd = FindWindowW(cls.as_ptr(), std::ptr::null());
    if hwnd.is_null() {
        return false;
    }
    let joined = files.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("\n");
    let bytes = joined.as_bytes();
    let cds = COPYDATASTRUCT {
        dwData: 0x56445250,
        cbData: bytes.len() as u32,
        lpData: bytes.as_ptr() as *mut core::ffi::c_void,
    };
    SendMessageW(hwnd, WM_COPYDATA, 0, &cds as *const _ as isize);
    true
}

/// 按当前 DPI 把客户区换算成窗口外框尺寸
unsafe fn fit_window(hwnd: HWND, app: &App) {
    let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
    let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
    let mut r = RECT { left: 0, top: 0, right: app.sc(CW), bottom: app.sc(CH) };
    AdjustWindowRectExForDpi(&mut r, style, 0, ex, app.dpi);
    SetWindowPos(
        hwnd,
        std::ptr::null_mut(),
        0,
        0,
        r.right - r.left,
        r.bottom - r.top,
        SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
    );
}

fn main() {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        // 文件夹选择框（SHBrowseForFolder）需要 COM 单元
        let _ = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();

        let args: Vec<String> = std::env::args().skip(1).collect();
        let files: Vec<PathBuf> = args
            .iter()
            .filter(|a| !a.starts_with('-'))
            .map(PathBuf::from)
            .filter(|p| p.exists())
            .collect();
        if !files.is_empty() && forward_to_existing(&files) {
            return;
        }

        register_context_menu();

        let hinst = GetModuleHandleW(std::ptr::null());
        let cls = wide("VdropMain");
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: std::ptr::null_mut(),
            lpszClassName: cls.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            0,
            cls.as_ptr(),
            wide("Vdrop 极简互传").as_ptr(),
            WS_OVERLAPPEDWINDOW & !WS_THICKFRAME & !WS_MAXIMIZEBOX,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            100,
            100,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return;
        }
        let app_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut App;
        if !app_ptr.is_null() {
            fit_window(hwnd, &*app_ptr);
        }
        ShowWindow(hwnd, SW_SHOW);
        UpdateWindow(hwnd);

        if !files.is_empty() {
            let joined = files.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("\n");
            let bytes = joined.as_bytes().to_vec();
            let cds = COPYDATASTRUCT {
                dwData: 0x56445250,
                cbData: bytes.len() as u32,
                lpData: bytes.as_ptr() as *mut core::ffi::c_void,
            };
            SendMessageW(hwnd, WM_COPYDATA, 0, &cds as *const _ as isize);
        }

        let mut msg = std::mem::zeroed::<MSG>();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

#[allow(dead_code)]
fn _unused(_: &Path) {}